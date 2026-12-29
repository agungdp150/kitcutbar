//! Native behaviour of the menu bar panel.
//!
//! All geometry here is in AppKit screen coordinates (points, origin bottom-left),
//! so mixed-scale and multi-monitor setups need no conversion.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, ClassType, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAnimatablePropertyContainer, NSAnimationContext, NSEvent, NSEventMask, NSPanel, NSResponder, NSScreen, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Manager};

const WIDTH: f64 = 384.0;
const HEIGHT: f64 = 596.0;
/// Gap between the menu bar and the panel, and between the panel and screen edges.
const GAP: f64 = 6.0;
/// NSStatusWindowLevel: above fullscreen content.
const STATUS_LEVEL: isize = 25;

define_class!(
    // No ivars: the instance is allocated by tao as a plain NSWindow subclass and
    // re-classed in `setup`, so this class must not need extra storage.
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "KitCutBarPanel"]
    struct KitPanel;

    impl KitPanel {
        // Borderless windows refuse key status by default; Esc and inputs need it.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

/// Set while KitCutBar itself drags an icon: that click must not close the panel.
static KEEP_OPEN: AtomicBool = AtomicBool::new(false);

pub fn keep_open(on: bool) {
    KEEP_OPEN.store(on, Ordering::SeqCst);
}

fn ns_window(app: &AppHandle) -> Option<Retained<NSWindow>> {
    MainThreadMarker::new()?;
    let ptr = app.get_webview_window("panel")?.ns_window().ok()?;
    unsafe { Retained::retain(ptr.cast::<NSWindow>()) }
}

/// Turn the Tauri window into a non-activating NSPanel. A regular window can only
/// take focus by activating the app, which pulls the user out of a fullscreen Space.
/// Must run on the main thread, before the panel is first shown.
pub fn setup(app: &AppHandle) {
    let Some(win) = ns_window(app) else { return };
    let cls = KitPanel::class();
    if win.class().instance_size() < cls.instance_size() {
        eprintln!("kitcutbar: cannot convert window to a panel (unexpected class layout)");
        return;
    }
    unsafe { AnyObject::set_class(&win, cls) };

    win.setStyleMask(win.styleMask() | NSWindowStyleMask::NonactivatingPanel);
    win.setHidesOnDeactivate(false);
    // macOS would add its own blur on open and close, on top of our fade.
    win.setAnimationBehavior(NSWindowAnimationBehavior::None);
    win.setLevel(STATUS_LEVEL);
    join_all_spaces(&win);
    install_outside_click_monitor(app);
}

fn join_all_spaces(win: &NSWindow) {
    win.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
}

/// Frame of the menu bar icon and of the screen it is on.
pub fn tray_frame(app: &AppHandle) -> Option<(NSRect, NSRect)> {
    app.tray_by_id("main")?
        .with_inner_tray_icon(|t| {
            let mtm = MainThreadMarker::new()?;
            let win = t.ns_status_item()?.button(mtm)?.window()?;
            let screen = win.screen().or_else(|| NSScreen::mainScreen(mtm))?;
            Some((win.frame(), screen.visibleFrame()))
        })
        .ok()?
}

/// Panel frame directly below the icon, kept entirely inside the visible screen area.
fn place(tray: NSRect, visible: NSRect) -> NSRect {
    let visible_top = visible.origin.y + visible.size.height;
    let top = tray.origin.y.min(visible_top) - GAP;
    let height = HEIGHT.min(top - visible.origin.y - GAP);
    let min_x = visible.origin.x + GAP;
    let max_x = visible.origin.x + visible.size.width - WIDTH - GAP;
    let x = (tray.origin.x + tray.size.width / 2.0 - WIDTH / 2.0)
        .min(max_x)
        .max(min_x);
    NSRect::new(NSPoint::new(x, top - height), NSSize::new(WIDTH, height))
}

fn contains(r: NSRect, p: NSPoint) -> bool {
    p.x >= r.origin.x
        && p.x <= r.origin.x + r.size.width
        && p.y >= r.origin.y
        && p.y <= r.origin.y + r.size.height
}

/// Hide the panel if it is open.
pub fn hide(app: &AppHandle) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = ns_window(&app2) {
            win.orderOut(None);
        }
    });
}

/// Show the panel under the menu bar icon, or hide it if it is open.
pub fn toggle(app: &AppHandle) {
    display(app, true);
}

pub fn show(app: &AppHandle) {
    display(app, false);
}

fn display(app: &AppHandle, toggle: bool) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(win) = ns_window(&app2) else { return };
        if win.isVisible() {
            if !toggle && win.isOnActiveSpace() { return; }
            // "Visible" also covers a window on another Space.
            let here = win.isOnActiveSpace();
            win.orderOut(None);
            if here {
                return;
            }
        }
        if let Some((tray, visible)) = tray_frame(&app2) {
            win.setFrame_display(place(tray, visible), true);
        }
        win.setAlphaValue(0.0);
        // Not Tauri's show()/set_focus(): set_focus activates the app.
        win.orderFrontRegardless();
        win.makeKeyWindow();
        NSAnimationContext::beginGrouping();
        NSAnimationContext::currentContext().setDuration(0.14);
        win.animator().setAlphaValue(1.0);
        NSAnimationContext::endGrouping();
        bring_here(&app2);
    });
}

/// macOS can forget that the panel belongs to all Spaces and leave it on a single one, where
/// it opens out of sight. It only registers again when the setting really changes, and
/// changes made in one turn of the event loop are merged, so this takes two.
fn bring_here(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let step = |f: fn(&NSWindow)| {
            std::thread::sleep(Duration::from_millis(20));
            let app2 = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(win) = ns_window(&app2) {
                    f(&win);
                }
            });
        };
        step(|w| {
            if w.isVisible() && !w.isOnActiveSpace() {
                w.setCollectionBehavior(NSWindowCollectionBehavior::Default);
            }
        });
        step(|w| {
            if w.collectionBehavior() == NSWindowCollectionBehavior::Default {
                join_all_spaces(w);
                if w.isVisible() {
                    w.orderFrontRegardless();
                    w.makeKeyWindow();
                }
            }
        });
    });
}

/// Close the panel on a left click outside it. Focus-based hiding is unreliable in
/// fullscreen Spaces, where the fullscreen app takes key status back.
fn install_outside_click_monitor(app: &AppHandle) {
    let app2 = app.clone();
    let handler = block2::RcBlock::new(move |_: NonNull<NSEvent>| {
        let Some(win) = ns_window(&app2) else { return };
        if !win.isVisible() || KEEP_OPEN.load(Ordering::SeqCst) {
            return;
        }
        let p = NSEvent::mouseLocation();
        // The icon's own click handler toggles; hiding here too would reopen the panel.
        let on_tray = tray_frame(&app2).is_some_and(|(tray, _)| contains(tray, p));
        if !on_tray && !contains(win.frame(), p) {
            win.orderOut(None);
        }
    });
    let token = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
        NSEventMask::LeftMouseDown,
        &handler,
    );
    // The monitor lives as long as the app.
    std::mem::forget(token);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    #[test]
    fn opens_below_menu_bar_centered_on_icon() {
        let f = place(rect(700.0, 923.0, 40.0, 33.0), rect(0.0, 58.0, 1470.0, 865.0));
        assert_eq!(f.origin.y + f.size.height, 923.0 - GAP);
        assert_eq!(f.origin.x + WIDTH / 2.0, 720.0);
        assert_eq!(f.size.height, HEIGHT);
    }

    #[test]
    fn stays_on_screen_near_the_right_edge() {
        let f = place(rect(1440.0, 923.0, 30.0, 33.0), rect(0.0, 58.0, 1470.0, 865.0));
        assert_eq!(f.origin.x + f.size.width, 1470.0 - GAP);
    }

    #[test]
    fn stays_on_a_secondary_monitor_with_negative_origin() {
        let visible = rect(-1920.0, 200.0, 1920.0, 1055.0);
        let f = place(rect(-1915.0, 1255.0, 30.0, 25.0), visible);
        assert_eq!(f.origin.x, -1920.0 + GAP);
        assert_eq!(f.origin.y + f.size.height, 1255.0 - GAP);
    }

    #[test]
    fn shrinks_on_short_screens() {
        let f = place(rect(300.0, 500.0, 30.0, 25.0), rect(0.0, 50.0, 800.0, 450.0));
        assert_eq!(f.origin.y, 50.0 + GAP);
        assert!(f.size.height < HEIGHT);
    }
}
