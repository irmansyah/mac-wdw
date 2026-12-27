//! The drop preview: a borderless, click-through panel that never takes focus,
//! and the AppKit run loop that draws it.
//!
//! AppKit belongs to the main thread, so [`run`] keeps that thread for itself
//! and runs the daemon on another one. [`show`] may be called from any thread.
//! mac-wdw never manages the panel: its window scan skips its own process.

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::thread;

use anyhow::{anyhow, Result};
use core_graphics::display::CGDisplay;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBox, NSBoxType, NSColor, NSFont, NSPanel,
    NSStatusWindowLevel, NSTextAlignment, NSTextField, NSTitlePosition, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use crate::domain::drop::{Color, Preview, PreviewStyle};

/// Runs `daemon` on its own thread and AppKit on this (the main) one. The
/// process exits when the daemon returns or panics, so launchd can restart it.
pub fn run(daemon: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow!("not on the main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon, no menu bar, never the active application.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    thread::Builder::new().name("daemon".into()).spawn(move || {
        let code = match catch_unwind(AssertUnwindSafe(daemon)) {
            Ok(Ok(())) => 0,
            Ok(Err(e)) => {
                eprintln!("mac-wdw: {e:#}");
                1
            }
            Err(_) => 101, // the panic message is already printed
        };
        std::process::exit(code);
    })?;
    app.run();
    Ok(())
}

/// Shows, moves or (with `None`) hides the preview.
pub fn show(preview: Option<Preview>, style: PreviewStyle) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        OVERLAY.with_borrow_mut(|overlay| match preview {
            Some(p) => overlay.get_or_insert_with(|| Overlay::new(mtm)).show(&p, style),
            None => {
                if let Some(o) = overlay {
                    o.panel.orderOut(None);
                }
            }
        });
    });
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

struct Overlay {
    panel: Retained<NSPanel>,
    outline: Retained<NSBox>,
    label: Retained<NSTextField>,
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn color(c: Color) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(c.r, c.g, c.b, c.a)
}

impl Overlay {
    fn new(mtm: MainThreadMarker) -> Self {
        let zero = rect(0.0, 0.0, 1.0, 1.0);
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            zero,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: we own the panel through `Retained` and never close it.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(true);
        panel.setHidesOnDeactivate(false);
        panel.setLevel(NSStatusWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let outline = NSBox::initWithFrame(NSBox::alloc(mtm), zero);
        outline.setBoxType(NSBoxType::Custom);
        outline.setTitlePosition(NSTitlePosition::NoTitle);
        outline.setBorderWidth(3.0);
        outline.setCornerRadius(10.0);

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::boldSystemFontOfSize(18.0)));
        label.setDrawsBackground(true);
        label.setAlignment(NSTextAlignment::Center);

        if let Some(content) = panel.contentView() {
            content.addSubview(&outline);
            content.addSubview(&label);
        }
        Self { panel, outline, label }
    }

    fn show(&mut self, p: &Preview, style: PreviewStyle) {
        self.outline.setFillColor(&color(style.fill));
        self.outline.setBorderColor(&color(style.border));
        self.label.setTextColor(Some(&color(style.text)));
        self.label.setBackgroundColor(Some(&color(style.label)));
        // Cocoa counts from the bottom of the primary display, which is the main CG display.
        let r = p.rect.to_cocoa(CGDisplay::main().bounds().size.height);
        self.label.setStringValue(&NSString::from_str(&p.label));
        self.label.sizeToFit();
        let text = self.label.frame().size;
        let (w, h) = ((text.width + 24.0).min(r.w), text.height + 6.0);

        self.panel.setFrame_display(rect(r.x, r.y, r.w, r.h), true);
        self.outline.setFrame(rect(0.0, 0.0, r.w, r.h));
        self.label.setFrame(rect((r.w - w) / 2.0, (r.h - h) / 2.0, w, h));
        self.panel.orderFrontRegardless(); // visible without activating
    }
}
