//! Thin layer over the Accessibility and CoreGraphics C APIs: list other apps' menu bar
//! icons, press one, and ⌘-drag one (macOS offers no direct way to move them).

use objc2::rc::Retained;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString};
use std::ffi::c_void;
use std::time::Duration;

type Ref = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: Ref) -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> Ref;
    fn AXUIElementSetMessagingTimeout(el: Ref, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(el: Ref, name: Ref, out: *mut Ref) -> i32;
    fn AXUIElementPerformAction(el: Ref, name: Ref) -> i32;
    fn AXValueGetValue(value: Ref, kind: u32, out: *mut c_void) -> u8;
    fn CGEventCreate(source: Ref) -> Ref;
    fn CGEventGetLocation(event: Ref) -> NSPoint;
    fn CGEventCreateMouseEvent(source: Ref, kind: u32, at: NSPoint, button: u32) -> Ref;
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventPost(tap: u32, event: Ref);
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(r: Ref);
    fn CFRetain(r: Ref) -> Ref;
    fn CFGetTypeID(r: Ref) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(a: Ref) -> isize;
    fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
}

/// Owned CoreFoundation object.
struct Cf(Ref);

impl Cf {
    fn new(r: Ref) -> Option<Self> {
        (!r.is_null()).then_some(Self(r))
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

fn cf_str(s: &NSString) -> Ref {
    (s as *const NSString).cast() // toll-free bridged
}

fn attr(el: &Cf, name: &str) -> Option<Cf> {
    let mut out = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el.0, cf_str(&NSString::from_str(name)), &mut out) };
    if err == 0 { Cf::new(out) } else { None }
}

fn text(el: &Cf, name: &str) -> Option<String> {
    let v = attr(el, name)?;
    if unsafe { CFGetTypeID(v.0) != CFStringGetTypeID() } {
        return None;
    }
    let s = unsafe { &*v.0.cast::<NSString>() }.to_string();
    (!s.trim().is_empty()).then(|| s.trim().to_string())
}

fn children(el: &Cf) -> Vec<Cf> {
    let Some(v) = attr(el, "AXChildren") else { return vec![] };
    unsafe {
        if CFGetTypeID(v.0) != CFArrayGetTypeID() {
            return vec![];
        }
        (0..CFArrayGetCount(v.0)).filter_map(|i| Cf::new(CFRetain(CFArrayGetValueAtIndex(v.0, i)))).collect()
    }
}

fn frame(el: &Cf) -> Option<NSRect> {
    const POINT: u32 = 1;
    const SIZE: u32 = 2;
    let (pos, size) = (attr(el, "AXPosition")?, attr(el, "AXSize")?);
    let mut r = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
    let ok = unsafe {
        AXValueGetValue(pos.0, POINT, (&mut r.origin as *mut NSPoint).cast()) != 0
            && AXValueGetValue(size.0, SIZE, (&mut r.size as *mut NSSize).cast()) != 0
    };
    ok.then_some(r)
}

pub fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Show the system dialog that leads to the Accessibility settings.
pub fn request_trust() {
    let key = NSString::from_str("AXTrustedCheckOptionPrompt");
    let options = NSDictionary::from_slices(&[&*key], &[&*NSNumber::new_bool(true)]);
    unsafe { AXIsProcessTrustedWithOptions((&*options as *const NSDictionary<_, _>).cast()) };
}

pub struct Icon {
    /// App plus position among that app's icons; apps like Raycast have several.
    pub id: String,
    pub name: String,
    /// Top-left origin, as used for mouse events.
    pub frame: NSRect,
    app: Retained<NSRunningApplication>,
    el: Cf,
}

/// Other apps' menu bar icons, left to right.
pub fn icons() -> Vec<Icon> {
    icons_of(|_| true)
}

/// Only those of apps whose bundle id passes, so a frequent check can skip the rest.
pub fn icons_of(wanted: impl Fn(&str) -> bool) -> Vec<Icon> {
    let mut out = Vec::new();
    for app in NSWorkspace::sharedWorkspace().runningApplications() {
        let pid = app.processIdentifier();
        // Our own process would have to answer from the main thread.
        if pid <= 0 || pid == std::process::id() as i32 {
            continue;
        }
        let bundle = app.bundleIdentifier().map(|b| b.to_string()).unwrap_or_default();
        if !wanted(&bundle) {
            continue;
        }
        let Some(el) = Cf::new(unsafe { AXUIElementCreateApplication(pid) }) else { continue };
        unsafe { AXUIElementSetMessagingTimeout(el.0, 0.3) };
        let Some(bar) = attr(&el, "AXExtrasMenuBar") else { continue };
        let app_name = app.localizedName().map(|n| n.to_string()).unwrap_or_else(|| bundle.clone());
        let system = bundle == "com.apple.controlcenter";
        let first = out.len();
        for (i, el) in children(&bar).into_iter().enumerate() {
            let Some(frame) = frame(&el).filter(|f| f.size.width > 0.0) else { continue };
            let name = if system {
                let kind = text(&el, "AXIdentifier").unwrap_or_default();
                // macOS keeps these two in place.
                if kind.is_empty() || kind.ends_with(".clock") || kind.ends_with(".controlcenter") {
                    continue;
                }
                // "Wi-Fi, connected, 3 bars"
                let d = text(&el, "AXDescription").unwrap_or(kind);
                d.split(',').next().unwrap_or_default().to_string()
            } else {
                app_name.clone()
            };
            out.push(Icon { id: format!("{bundle}#{i}"), name, frame, app: app.clone(), el });
        }
        if !system && out.len() - first > 1 {
            for (n, icon) in out[first..].iter_mut().enumerate() {
                icon.name = format!("{} ({})", icon.name, n + 1);
            }
        }
    }
    out.sort_by(|a, b| a.frame.origin.x.total_cmp(&b.frame.origin.x));
    out
}

impl Icon {
    /// What the icon says about itself in text. Empty for apps that only draw a picture.
    pub fn says(&self) -> String {
        ["AXTitle", "AXDescription", "AXValue", "AXHelp"].iter().filter_map(|a| text(&self.el, a)).collect::<Vec<_>>().join(" · ")
    }

    pub fn press(&self) {
        // Reports a timeout while the menu it opened stays open, so the result says nothing.
        unsafe { AXUIElementPerformAction(self.el.0, cf_str(&NSString::from_str("AXPress"))) };
    }

    /// The app's icon as a small PNG.
    pub fn png(&self) -> Option<Vec<u8>> {
        let image = self.app.icon()?;
        image.setSize(NSSize::new(20.0, 20.0));
        let cg = unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }?;
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc_any(), &cg);
        let data = unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
        }?;
        Some(data.to_vec())
    }
}

trait AllocAny {
    fn alloc_any() -> objc2::rc::Allocated<NSBitmapImageRep>;
}
impl AllocAny for NSBitmapImageRep {
    fn alloc_any() -> objc2::rc::Allocated<NSBitmapImageRep> {
        <NSBitmapImageRep as objc2::AnyThread>::alloc()
    }
}

/// In case an earlier run was killed in the middle of a drag.
pub fn reconnect_mouse() {
    unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
}

/// Reconnects the physical mouse even if the drag panics.
struct MouseHeld;
impl MouseHeld {
    fn new() -> Self {
        unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        Self
    }
}
impl Drop for MouseHeld {
    fn drop(&mut self) {
        unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
    }
}

/// ⌘-drag along the menu bar, then put the pointer back where it was.
/// Returns false without doing anything if the user is holding the mouse button.
pub fn command_drag(from: NSPoint, to_x: f64) -> bool {
    const DOWN: u32 = 1;
    const UP: u32 = 2;
    const MOVED: u32 = 5;
    const DRAGGED: u32 = 6;
    const COMMAND: u64 = 1 << 20;
    let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
    let post = |kind, x, y, flags| {
        if let Some(e) = Cf::new(unsafe {
            CGEventCreateMouseEvent(std::ptr::null(), kind, NSPoint::new(x, y), 0)
        }) {
            unsafe {
                CGEventSetFlags(e.0, flags);
                CGEventPost(0, e.0);
            }
        }
    };
    if unsafe { CGEventSourceButtonState(0, 0) } {
        return false;
    }
    let Some(back) = Cf::new(unsafe { CGEventCreate(std::ptr::null()) }) else { return false };
    let back = unsafe { CGEventGetLocation(back.0) };
    let _held = MouseHeld::new();
    // Touching the top edge brings out the menu bar over a fullscreen app.
    post(MOVED, from.x, 0.0, 0);
    sleep(500);
    post(MOVED, from.x, from.y, COMMAND);
    sleep(50);
    post(DOWN, from.x, from.y, COMMAND);
    sleep(60);
    const STEPS: u32 = 30;
    for i in 1..=STEPS {
        let t = i as f64 / STEPS as f64;
        let eased = t * t * (3.0 - 2.0 * t);
        post(DRAGGED, from.x + (to_x - from.x) * eased, from.y, COMMAND);
        sleep(8);
    }
    sleep(60);
    post(UP, to_x, from.y, COMMAND);
    sleep(50);
    post(MOVED, back.x, back.y, 0);
    true
}
