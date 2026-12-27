//! Global modifier+mouse listener built on a CGEventTap.
//!
//! An *active* tap (it can swallow events): while the configured modifier is
//! held, the chosen mouse buttons are consumed and turned into
//! [`MouseEvent`]s for the daemon instead of reaching the app under the cursor.
//! Needs the Accessibility permission, like the rest of mac-wdw.
//!
//! Raw FFI on purpose: the C signatures are stable, crate wrappers are not.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use core_graphics::geometry::CGPoint;

use crate::application::protocol::Inbound;
use crate::domain::mouse::{DragAction, Modifiers, MouseButton, MouseEvent, MousePhase, MouseSettings};

type CFTypeRef = *mut c_void;
type TapCallback = extern "C" fn(proxy: *mut c_void, ty: u32, event: CFTypeRef, user: *mut c_void) -> CFTypeRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> CFTypeRef;
    fn CGEventTapEnable(tap: CFTypeRef, enable: bool);
    fn CGEventGetFlags(event: CFTypeRef) -> u64;
    fn CGEventGetLocation(event: CFTypeRef) -> CGPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: CFTypeRef, order: isize) -> CFTypeRef;
    fn CFRunLoopGetCurrent() -> CFTypeRef;
    fn CFRunLoopAddSource(rl: CFTypeRef, source: CFTypeRef, mode: *const c_void);
    fn CFRunLoopRun();
}

// CGEventType
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const LEFT_DRAG: u32 = 6;
const RIGHT_DRAG: u32 = 7;
const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;

// CGEventFlags
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CTRL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_CMD: u64 = 0x0010_0000;

/// Drag events are forwarded at most this often (the release carries the final position).
const DRAG_INTERVAL: Duration = Duration::from_millis(12);

struct TapState {
    tx: Sender<Inbound>,
    settings: Arc<Mutex<MouseSettings>>,
    active: Cell<Option<DragAction>>,
    tap: Cell<CFTypeRef>,
    last_drag: Cell<Instant>,
}

fn modifiers_held(want: &Modifiers, flags: u64) -> bool {
    (!want.shift || flags & FLAG_SHIFT != 0)
        && (!want.ctrl || flags & FLAG_CTRL != 0)
        && (!want.alt || flags & FLAG_ALT != 0)
        && (!want.cmd || flags & FLAG_CMD != 0)
}

extern "C" fn callback(_proxy: *mut c_void, ty: u32, event: CFTypeRef, user: *mut c_void) -> CFTypeRef {
    // SAFETY: `user` is the leaked TapState created in `run`, only used on this thread.
    let st = unsafe { &*(user as *const TapState) };

    if ty == TAP_DISABLED_TIMEOUT || ty == TAP_DISABLED_USER {
        if let Some(action) = st.active.take() {
            // The release may be lost: don't leave the drag (and its preview) stuck.
            let cancel = MouseEvent { phase: MousePhase::Cancel, action, x: 0.0, y: 0.0 };
            let _ = st.tx.send(Inbound::Mouse(cancel));
        }
        unsafe { CGEventTapEnable(st.tap.get(), true) };
        return event;
    }

    let settings = match st.settings.lock() {
        Ok(s) => *s,
        Err(p) => *p.into_inner(),
    };
    let loc = unsafe { CGEventGetLocation(event) };
    let flags = unsafe { CGEventGetFlags(event) };
    let send = |phase, action| {
        let _ = st.tx.send(Inbound::Mouse(MouseEvent { phase, action, x: loc.x, y: loc.y }));
    };

    match ty {
        LEFT_DOWN | RIGHT_DOWN => {
            let button = if ty == LEFT_DOWN { MouseButton::Left } else { MouseButton::Right };
            if settings.enabled && st.active.get().is_none() && modifiers_held(&settings.modifiers, flags) {
                if let Some(action) = settings.action_for(button) {
                    st.active.set(Some(action));
                    st.last_drag.set(Instant::now());
                    send(MousePhase::Press, action);
                    return ptr::null_mut(); // swallow: the app under the cursor never sees it
                }
            }
        }
        LEFT_DRAG | RIGHT_DRAG => {
            if let Some(action) = st.active.get() {
                if st.last_drag.get().elapsed() >= DRAG_INTERVAL {
                    st.last_drag.set(Instant::now());
                    send(MousePhase::Drag, action);
                }
                return ptr::null_mut();
            }
        }
        LEFT_UP | RIGHT_UP => {
            if let Some(action) = st.active.take() {
                send(MousePhase::Release, action);
                return ptr::null_mut();
            }
        }
        _ => {}
    }
    event
}

pub fn spawn(settings: Arc<Mutex<MouseSettings>>, tx: Sender<Inbound>) -> Result<()> {
    thread::Builder::new().name("mouse-tap".into()).spawn(move || unsafe { run(settings, tx) })?;
    Ok(())
}

unsafe fn run(settings: Arc<Mutex<MouseSettings>>, tx: Sender<Inbound>) {
    let state = Box::into_raw(Box::new(TapState {
        tx,
        settings,
        active: Cell::new(None),
        tap: Cell::new(ptr::null_mut()),
        last_drag: Cell::new(Instant::now()),
    }));
    let mask: u64 = [LEFT_DOWN, LEFT_UP, RIGHT_DOWN, RIGHT_UP, LEFT_DRAG, RIGHT_DRAG]
        .iter()
        .fold(0, |m, t| m | (1u64 << t));
    // kCGSessionEventTap = 1, kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0 (active)
    let tap = CGEventTapCreate(1, 0, 0, mask, callback, state as *mut c_void);
    if tap.is_null() {
        log::error!(
            "cannot create the mouse event tap: grant Accessibility (and, if asked, Input Monitoring) \
             to your terminal / mac-wdw, then restart the daemon"
        );
        return;
    }
    (*state).tap.set(tap);
    let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
    CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
    CGEventTapEnable(tap, true);
    log::info!("modifier+mouse dragging active");
    CFRunLoopRun();
}
