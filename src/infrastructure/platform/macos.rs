//! macOS backend built on the Accessibility (AX) API.
//!
//! * Windows are discovered by asking CoreGraphics which processes own
//!   normal-layer windows, then querying each app's AX element tree.
//! * Window ids come from the (private but stable) `_AXUIElementGetWindow`,
//!   the same call AeroSpace/yabai-style tools rely on.
//! * macOS has no public "hide window" API, so inactive workspaces are parked
//!   in the bottom-right corner of the screen, just like AeroSpace does.
//!
//! The process needs the Accessibility permission
//! (System Settings → Privacy & Security → Accessibility).

use std::collections::HashMap;
use std::ffi::c_void;

use anyhow::{anyhow, bail, Result};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::url::CFURL;
use core_graphics::display::CGDisplay;
use core_graphics::geometry::{CGPoint, CGSize};
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll,
};

use crate::application::ports::WindowBackend;
use crate::domain::drop::{Preview, PreviewStyle};
use crate::domain::geometry::Rect;
use crate::domain::monitor::Monitor;
use crate::domain::mouse::Pointer;
use crate::domain::window::{is_system_dialog, WindowId, WindowInfo};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, attr: CFStringRef, value: *mut CFTypeRef) -> i32;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, attr: CFStringRef, value: CFTypeRef) -> i32;
    fn AXUIElementPerformAction(el: CFTypeRef, action: CFStringRef) -> i32;
    fn AXValueCreate(ty: u32, ptr: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, ty: u32, ptr: *mut c_void) -> bool;
    fn _AXUIElementGetWindow(el: CFTypeRef, id: *mut u32) -> i32;
}

// Polled mouse state (no event tap needed): where the pointer is and whether
// the primary button is down. Types match the declarations in mouse_macos.rs.
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFBundleCreate(allocator: *const c_void, url: *const c_void) -> *const c_void;
    fn CFBundleGetIdentifier(bundle: *const c_void) -> *const c_void;
}

extern "C" {
    /// libproc (part of libSystem): path of a process's executable.
    fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
}

const AX_OK: i32 = 0;
const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;

// ---- small AX helpers ------------------------------------------------------

fn copy_attr(el: &CFType, name: &str) -> Option<CFType> {
    let key = CFString::new(name);
    let mut out: CFTypeRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el.as_CFTypeRef(), key.as_concrete_TypeRef(), &mut out) };
    if err != AX_OK || out.is_null() {
        return None;
    }
    Some(unsafe { CFType::wrap_under_create_rule(out) })
}

fn get_string(el: &CFType, name: &str) -> Option<String> {
    copy_attr(el, name)?.downcast::<CFString>().map(|s| s.to_string())
}

fn get_bool(el: &CFType, name: &str) -> Option<bool> {
    copy_attr(el, name)?.downcast::<CFBoolean>().map(bool::from)
}

fn get_point(el: &CFType, name: &str) -> Option<CGPoint> {
    let v = copy_attr(el, name)?;
    let mut p = CGPoint::new(0.0, 0.0);
    let ok = unsafe { AXValueGetValue(v.as_CFTypeRef(), AX_VALUE_CGPOINT, &mut p as *mut _ as *mut c_void) };
    ok.then_some(p)
}

fn get_size(el: &CFType, name: &str) -> Option<CGSize> {
    let v = copy_attr(el, name)?;
    let mut s = CGSize::new(0.0, 0.0);
    let ok = unsafe { AXValueGetValue(v.as_CFTypeRef(), AX_VALUE_CGSIZE, &mut s as *mut _ as *mut c_void) };
    ok.then_some(s)
}

fn set_attr(el: &CFType, name: &str, value: CFTypeRef) -> Result<()> {
    let key = CFString::new(name);
    let err = unsafe { AXUIElementSetAttributeValue(el.as_CFTypeRef(), key.as_concrete_TypeRef(), value) };
    if err != AX_OK {
        bail!("AX set '{name}' failed (error {err})");
    }
    Ok(())
}

fn set_position(el: &CFType, x: f64, y: f64) -> Result<()> {
    let p = CGPoint::new(x, y);
    let v = unsafe { AXValueCreate(AX_VALUE_CGPOINT, &p as *const _ as *const c_void) };
    if v.is_null() {
        bail!("AXValueCreate(point) failed");
    }
    let v = unsafe { CFType::wrap_under_create_rule(v) };
    set_attr(el, "AXPosition", v.as_CFTypeRef())
}

fn set_size(el: &CFType, w: f64, h: f64) -> Result<()> {
    let s = CGSize::new(w, h);
    let v = unsafe { AXValueCreate(AX_VALUE_CGSIZE, &s as *const _ as *const c_void) };
    if v.is_null() {
        bail!("AXValueCreate(size) failed");
    }
    let v = unsafe { CFType::wrap_under_create_rule(v) };
    set_attr(el, "AXSize", v.as_CFTypeRef())
}

fn perform(el: &CFType, action: &str) -> Result<()> {
    let a = CFString::new(action);
    let err = unsafe { AXUIElementPerformAction(el.as_CFTypeRef(), a.as_concrete_TypeRef()) };
    if err != AX_OK {
        bail!("AX action '{action}' failed (error {err})");
    }
    Ok(())
}

fn window_id(el: &CFType) -> Option<WindowId> {
    let mut id: u32 = 0;
    let err = unsafe { _AXUIElementGetWindow(el.as_CFTypeRef(), &mut id) };
    (err == AX_OK && id != 0).then_some(id)
}

// ---- backend ---------------------------------------------------------------

/// Bundle identifier of the app that owns `pid`, e.g. `com.apple.Safari`.
/// Found via the executable's enclosing `.app` bundle (outermost one, so helper
/// processes resolve to their main app).
fn bundle_id_for_pid(pid: i32) -> Option<String> {
    let mut buf = [0u8; 4096];
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let path = std::str::from_utf8(&buf[..n as usize]).ok()?;
    let end = path.find(".app/").map(|i| i + 4).or_else(|| path.ends_with(".app").then_some(path.len()))?;
    let url = CFURL::from_path(&path[..end], true)?;
    let bundle = unsafe { CFBundleCreate(std::ptr::null(), url.as_concrete_TypeRef() as *const c_void) };
    if bundle.is_null() {
        return None;
    }
    let bundle = unsafe { CFType::wrap_under_create_rule(bundle) }; // released on drop
    let id = unsafe { CFBundleGetIdentifier(bundle.as_CFTypeRef()) };
    if id.is_null() {
        return None;
    }
    Some(unsafe { CFString::wrap_under_get_rule(id as CFStringRef) }.to_string())
}

struct Handle {
    pid: i32,
    element: CFType,
}

pub struct MacBackend {
    system: CFType,
    apps: HashMap<i32, CFType>,
    handles: HashMap<WindowId, Handle>,
    bundle_ids: HashMap<i32, String>,
    self_pid: i32,
    park: Option<(f64, f64)>,
    /// Set by the manager before the first preview.
    style: Option<PreviewStyle>,
}

impl MacBackend {
    pub fn new() -> Result<Self> {
        if !unsafe { AXIsProcessTrusted() } {
            bail!(
                "Accessibility permission missing: enable your terminal / mac-wdw in \
                 System Settings → Privacy & Security → Accessibility, then restart the daemon"
            );
        }
        Ok(Self {
            system: unsafe { CFType::wrap_under_create_rule(AXUIElementCreateSystemWide()) },
            apps: HashMap::new(),
            handles: HashMap::new(),
            bundle_ids: HashMap::new(),
            self_pid: std::process::id() as i32,
            park: None,
            style: None,
        })
    }

    fn app_element(&mut self, pid: i32) -> CFType {
        self.apps
            .entry(pid)
            .or_insert_with(|| unsafe { CFType::wrap_under_create_rule(AXUIElementCreateApplication(pid)) })
            .clone()
    }

    /// Processes that own at least one normal (layer 0) window, with app names.
    fn candidate_apps(&self) -> Vec<(i32, String)> {
        let Some(list) = copy_window_info(kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements, kCGNullWindowID)
        else {
            return vec![];
        };
        let mut seen: HashMap<i32, String> = HashMap::new();
        for item in list.iter() {
            let dict: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };
            let num = |key: &'static str| {
                dict.find(CFString::from_static_string(key))
                    .and_then(|v| v.downcast::<CFNumber>())
                    .and_then(|n| n.to_i64())
            };
            let layer = num("kCGWindowLayer");
            let Some(pid) = num("kCGWindowOwnerPID").map(|p| p as i32) else { continue };
            if pid == self.self_pid {
                continue;
            }
            let name = dict
                .find(CFString::from_static_string("kCGWindowOwnerName"))
                .and_then(|v| v.downcast::<CFString>())
                .map(|s| s.to_string())
                .unwrap_or_default();
            // System prompts live far above the normal layer.
            if layer != Some(0) && !is_system_dialog(&name) {
                continue;
            }
            seen.entry(pid).or_insert(name);
        }
        seen.into_iter().collect()
    }

    fn handle(&self, id: WindowId) -> Result<&Handle> {
        self.handles.get(&id).ok_or_else(|| anyhow!("unknown window {id}"))
    }
}

impl WindowBackend for MacBackend {
    fn windows(&mut self) -> Result<Vec<WindowInfo>> {
        let mut out = vec![];
        let mut handles = HashMap::new();
        for (pid, app) in self.candidate_apps() {
            let app_el = self.app_element(pid);
            let app_id = self
                .bundle_ids
                .entry(pid)
                .or_insert_with(|| bundle_id_for_pid(pid).unwrap_or_default())
                .clone();
            let Some(list) = copy_attr(&app_el, "AXWindows") else { continue };
            let arr = unsafe { CFArray::<*const c_void>::wrap_under_get_rule(list.as_CFTypeRef() as CFArrayRef) };
            for item in arr.iter() {
                let el = unsafe { CFType::wrap_under_get_rule(*item as CFTypeRef) };
                if get_string(&el, "AXRole").as_deref() != Some("AXWindow")
                    || get_string(&el, "AXSubrole").as_deref() != Some("AXStandardWindow")
                    || get_bool(&el, "AXMinimized") == Some(true)
                    || get_bool(&el, "AXFullScreen") == Some(true)
                {
                    continue;
                }
                let (Some(id), Some(pos), Some(size)) =
                    (window_id(&el), get_point(&el, "AXPosition"), get_size(&el, "AXSize"))
                else {
                    continue;
                };
                out.push(WindowInfo {
                    id,
                    pid,
                    app: app.clone(),
                    app_id: app_id.clone(),
                    title: get_string(&el, "AXTitle").unwrap_or_default(),
                    frame: Rect::new(pos.x, pos.y, size.width, size.height),
                });
                handles.insert(id, Handle { pid, element: el });
            }
        }
        self.handles = handles;
        // Forget AX app elements of processes that no longer own windows.
        let live: std::collections::HashSet<i32> = self.handles.values().map(|h| h.pid).collect();
        self.apps.retain(|pid, _| live.contains(pid));
        self.bundle_ids.retain(|pid, _| live.contains(pid));
        Ok(out)
    }

    fn focused_window(&mut self) -> Option<WindowId> {
        let app = copy_attr(&self.system, "AXFocusedApplication")?;
        let win = copy_attr(&app, "AXFocusedWindow")?;
        window_id(&win)
    }

    fn pointer(&mut self) -> Option<Pointer> {
        // kCGEventSourceStateCombinedSessionState = 0, kCGMouseButtonLeft = 0
        unsafe {
            let event = CGEventCreate(std::ptr::null());
            if event.is_null() {
                return None;
            }
            let p = CGEventGetLocation(event);
            CFRelease(event as *const c_void);
            Some(Pointer { x: p.x, y: p.y, left_down: CGEventSourceButtonState(0, 0) })
        }
    }

    fn monitors(&mut self) -> Vec<Monitor> {
        let main = CGDisplay::main().id;
        CGDisplay::active_displays()
            .unwrap_or_default()
            .into_iter()
            .map(|id| {
                let b = CGDisplay::new(id).bounds();
                Monitor {
                    id,
                    name: format!("display-{id}"),
                    frame: Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height),
                    main: id == main,
                }
            })
            .collect()
    }

    fn set_frame(&mut self, id: WindowId, f: Rect) -> Result<()> {
        let (pid, el) = {
            let h = self.handle(id)?;
            (h.pid, h.element.clone())
        };
        let app = self.app_element(pid);
        let enhanced = get_bool(&app, "AXEnhancedUserInterface") == Some(true);
        if enhanced {
            let _ = set_attr(&app, "AXEnhancedUserInterface", CFBoolean::false_value().as_CFTypeRef());
        }

        let same_size = get_size(&el, "AXSize")
            .is_some_and(|s| (s.width - f.w).abs() <= 1.5 && (s.height - f.h).abs() <= 1.5);
        let result = if same_size {
            set_position(&el, f.x, f.y) // move only
        } else {
            let _ = set_size(&el, f.w, f.h);
            let moved = set_position(&el, f.x, f.y);
            moved.and(set_size(&el, f.w, f.h))
        };

        if enhanced {
            let _ = set_attr(&app, "AXEnhancedUserInterface", CFBoolean::true_value().as_CFTypeRef());
        }
        result
    }

    fn move_to(&mut self, id: WindowId, x: f64, y: f64) -> Result<()> {
        set_position(&self.handle(id)?.element, x, y)
    }

    fn frame(&mut self, id: WindowId) -> Option<Rect> {
        let el = &self.handles.get(&id)?.element;
        let (p, s) = (get_point(el, "AXPosition")?, get_size(el, "AXSize")?);
        Some(Rect::new(p.x, p.y, s.width, s.height))
    }

    fn hide(&mut self, id: WindowId) -> Result<()> {
        let (x, y) = self.park.unwrap_or_else(|| {
            let b = CGDisplay::main().bounds();
            (b.origin.x + b.size.width - 1.0, b.origin.y + b.size.height - 1.0)
        });
        let size = get_size(&self.handle(id)?.element, "AXSize").ok_or_else(|| anyhow!("window {id} has no size"))?;
        self.set_frame(id, Rect::new(x, y, size.width, size.height)) // same size: move only
    }

    fn set_park_position(&mut self, point: Option<(f64, f64)>) {
        self.park = point;
    }

    fn set_preview_style(&mut self, style: PreviewStyle) {
        self.style = Some(style);
    }

    fn show_preview(&mut self, preview: Option<&Preview>) {
        let Some(style) = self.style else { return };
        super::overlay_macos::show(preview.cloned(), style);
    }

    fn focus(&mut self, id: WindowId) -> Result<()> {
        let (pid, el) = {
            let h = self.handle(id)?;
            (h.pid, h.element.clone())
        };
        let app = self.app_element(pid);
        let _ = set_attr(&app, "AXFrontmost", CFBoolean::true_value().as_CFTypeRef());
        let _ = set_attr(&el, "AXMain", CFBoolean::true_value().as_CFTypeRef());
        perform(&el, "AXRaise")
    }

    fn close(&mut self, id: WindowId) -> Result<()> {
        let el = &self.handle(id)?.element;
        let button = copy_attr(el, "AXCloseButton").ok_or_else(|| anyhow!("window {id} has no close button"))?;
        perform(&button, "AXPress")
    }

    fn quit(&mut self, app_id: &str) -> Result<()> {
        let mut child = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", "on run argv", "-e", "tell application id (item 1 of argv) to quit", "-e", "end run"])
            .arg(app_id)
            .spawn()?;
        // Don't block the daemon while the app asks about unsaved changes.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}
