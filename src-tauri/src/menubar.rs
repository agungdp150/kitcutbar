//! Groups other apps' menu bar icons behind a small button.
//!
//! Bar layout: `[hidden icons] [divider] [‹ button] [cat] [visible icons]`. Making the
//! divider very wide pushes everything left of it off screen. An icon is in the group when
//! it sits left of the divider, so macOS itself remembers the group, and all icons come
//! back if KitCutBar quits.

use crate::model::{Profile, Settings};
use crate::{ax, engine::Shared, panel};
use base64::Engine as _;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSStatusBar, NSStatusItem};
use objc2_foundation::{NSObject, NSPoint, NSString};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

const WIDE: f64 = 10_000.0;
const NARROW: f64 = 1.0;
const BUTTON: f64 = 20.0;
/// NSVariableStatusItemLength
const VARIABLE: f64 = -1.0;
const REHIDE_AFTER: Duration = Duration::from_secs(15);
/// Time macOS needs to lay out the bar again.
const SETTLE: Duration = Duration::from_millis(450);

#[derive(serde::Serialize)]
pub struct State {
    trusted: bool,
    enabled: bool,
    revealed: bool,
    items: Vec<Item>,
    profiles: Vec<ProfileInfo>,
}

#[derive(serde::Serialize)]
struct Item {
    id: String,
    name: String,
    icon: Option<String>,
    hidden: bool,
    /// Whether a change can be noticed at all.
    watchable: bool,
    watched: bool,
}

#[derive(serde::Serialize)]
struct ProfileInfo {
    name: String,
    active: bool,
}

struct Bar {
    divider: Retained<NSStatusItem>,
    button: Retained<NSStatusItem>,
    revealed: bool,
    _target: Retained<Target>,
}

thread_local! {
    // AppKit objects: main thread only.
    static BAR: RefCell<Option<Bar>> = const { RefCell::new(None) };
}

/// Icons in the group, as last seen while it was hidden. With everything shown the bar can
/// overflow, and macOS then reports wrong positions for the icons it leaves out.
static GROUP: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// One icon operation at a time.
static BUSY: Mutex<()> = Mutex::new(());
/// Bumped on every show/hide, so an outdated re-hide timer does nothing.
static CHANGES: AtomicU64 = AtomicU64::new(0);

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "KitCutBarGroupButton"]
    #[ivars = AppHandle]
    struct Target;

    impl Target {
        #[unsafe(method(toggle:))]
        fn toggle(&self, _sender: Option<&AnyObject>) {
            let app = objc2::DefinedClass::ivars(self).clone();
            let revealed = BAR.with_borrow(|b| b.as_ref().is_some_and(|b| b.revealed));
            // Off the main thread, because it may wait for a move in progress.
            std::thread::spawn(move || {
                let _busy = BUSY.lock();
                let _ = set_revealed(&app, !revealed);
            });
        }
    }
);

fn on_main<T: Send + 'static>(app: &AppHandle, f: impl FnOnce(MainThreadMarker) -> T + Send + 'static) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            let _ = tx.send(f(mtm));
        }
    })
    .map_err(|e| e.to_string())?;
    rx.recv().map_err(|_| "KitCutBar is closing".to_string())
}

fn create(app: AppHandle, mtm: MainThreadMarker) {
    BAR.with_borrow_mut(|bar| {
        if bar.is_some() {
            return;
        }
        let status = NSStatusBar::systemStatusBar();
        // New icons start at the far left: first the button, then the divider beside it.
        let button = status.statusItemWithLength(BUTTON);
        button.setAutosaveName(Some(&NSString::from_str("kitcutbar-group-button")));
        let divider = status.statusItemWithLength(NARROW);
        divider.setAutosaveName(Some(&NSString::from_str("kitcutbar-group-divider")));
        let target = Target::alloc(mtm).set_ivars(app);
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };
        if let Some(b) = button.button(mtm) {
            unsafe {
                b.setTarget(Some(&target));
                b.setAction(Some(sel!(toggle:)));
            }
        }
        let new = Bar { divider, button, revealed: true, _target: target };
        draw(&new, mtm);
        *bar = Some(new);
    });
}

fn draw(bar: &Bar, mtm: MainThreadMarker) {
    bar.divider.setLength(if bar.revealed { NARROW } else { WIDE });
    if let Some(b) = bar.button.button(mtm) {
        b.setTitle(&NSString::from_str(if bar.revealed { "›" } else { "‹" }));
        b.setToolTip(Some(&NSString::from_str(if bar.revealed { "Hide icons" } else { "Show hidden icons" })));
    }
}

fn remove() {
    BAR.with_borrow_mut(|bar| {
        if let Some(b) = bar.take() {
            let status = NSStatusBar::systemStatusBar();
            status.removeStatusItem(&b.divider);
            status.removeStatusItem(&b.button);
        }
    });
}

#[derive(Clone, Copy)]
struct Layout {
    divider_left: f64,
    divider_right: f64,
    button_left: f64,
    revealed: bool,
}

fn layout(app: &AppHandle) -> Result<Option<Layout>, String> {
    on_main(app, |mtm| {
        BAR.with_borrow(|bar| {
            let bar = bar.as_ref()?;
            let frame = |i: &NSStatusItem| Some(i.button(mtm)?.window()?.frame());
            let (d, b) = (frame(&bar.divider)?, frame(&bar.button)?);
            Some(Layout {
                divider_left: d.origin.x,
                divider_right: d.origin.x + d.size.width,
                button_left: b.origin.x,
                revealed: bar.revealed,
            })
        })
    })
}

fn apply(app: &AppHandle, revealed: bool) -> Result<(), String> {
    on_main(app, move |mtm| {
        BAR.with_borrow_mut(|bar| {
            if let Some(b) = bar {
                b.revealed = revealed;
                draw(b, mtm);
            }
        })
    })
}

/// Show or hide the group. Shown icons are hidden again after a while.
fn set_revealed(app: &AppHandle, revealed: bool) -> Result<(), String> {
    let Some(now) = layout(app)? else { return Err("The menu bar group is turned off".into()) };
    if now.revealed == revealed {
        return Ok(());
    }
    apply(app, revealed)?;
    if !revealed {
        std::thread::sleep(SETTLE);
        let l = layout(app)?.ok_or("The menu bar group is turned off")?;
        if l.button_left < l.divider_right - 1.0 {
            // The user can ⌘-drag our button too; hiding it would leave no way back.
            apply(app, true)?;
            return Err("The ‹ button is inside the hidden group. ⌘-drag it to the right, next to the cat.".into());
        }
        read_group(app)?;
    }
    let change = CHANGES.fetch_add(1, Ordering::SeqCst) + 1;
    if revealed {
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(REHIDE_AFTER);
            let _busy = BUSY.lock();
            if CHANGES.load(Ordering::SeqCst) == change {
                let _ = set_revealed(&app, false);
            }
        });
    }
    let _ = app.emit("menubar://changed", ());
    Ok(())
}

/// Update GROUP. Only valid while the group is hidden.
fn read_group(app: &AppHandle) -> Result<(), String> {
    if let (true, Some(l)) = (ax::trusted(), layout(app)?) {
        let ids = ax::icons().into_iter().filter(|i| i.frame.origin.x < l.divider_left).map(|i| i.id);
        *GROUP.lock().unwrap() = Some(ids.collect());
    }
    Ok(())
}

fn in_group(id: &str) -> bool {
    GROUP.lock().unwrap().as_ref().is_some_and(|g| g.contains(id))
}

fn state(app: &AppHandle) -> Result<State, String> {
    let layout = layout(app)?;
    let trusted = ax::trusted();
    let (watched, profiles) = {
        let shared = app.state::<Shared>();
        let s = &shared.lock().unwrap().settings;
        (s.watched.clone(), s.profiles.clone())
    };
    let mut items: Vec<Item> = Vec::new();
    if let (true, Some(l)) = (trusted, layout) {
        if !l.revealed {
            read_group(app)?;
        }
        for i in ax::icons() {
            let icon = i.png().map(|p| {
                format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(p))
            });
            items.push(Item {
                hidden: in_group(&i.id),
                watchable: !i.says().is_empty(),
                watched: watched.contains(&i.id),
                id: i.id,
                name: i.name,
                icon,
            });
        }
    }
    let fits = |p: &Profile| {
        !items.is_empty() && items.iter().all(|i| if i.hidden { !p.visible.contains(&i.id) } else { !p.hidden.contains(&i.id) })
    };
    let profiles = profiles.iter().map(|p| ProfileInfo { name: p.name.clone(), active: fits(p) }).collect();
    Ok(State { trusted, enabled: layout.is_some(), revealed: layout.is_some_and(|l| l.revealed), items, profiles })
}

const WATCH_EVERY: Duration = Duration::from_secs(4);
/// An icon that changes all the time may not keep the group open.
const WATCH_PAUSE: Duration = Duration::from_secs(120);

/// Notice changes in watched icons for as long as the app runs.
pub fn start_watching(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || watch(app));
}

/// Bring the group out when a watched hidden icon says something new ("Disconnected").
fn watch(app: AppHandle) {
    let mut last: HashMap<String, String> = HashMap::new();
    let mut shown: HashMap<String, Instant> = HashMap::new();
    loop {
        std::thread::sleep(WATCH_EVERY);
        let watched = {
            let shared = app.state::<Shared>();
            let s = &shared.lock().unwrap().settings;
            if s.menubar_group { s.watched.clone() } else { vec![] }
        };
        last.retain(|id, _| watched.contains(id));
        if watched.is_empty() || !ax::trusted() {
            continue;
        }
        let mut news = false;
        for icon in ax::icons_of(|b| watched.iter().any(|w| w.rsplit_once('#').is_some_and(|(app, _)| app == b))) {
            if !watched.contains(&icon.id) {
                continue;
            }
            let says = icon.says();
            let before = last.insert(icon.id.clone(), says.clone());
            let changed = before.is_some_and(|b| b != says) && in_group(&icon.id);
            if changed && shown.get(&icon.id).is_none_or(|t| t.elapsed() > WATCH_PAUSE) {
                shown.insert(icon.id, Instant::now());
                news = true;
            }
        }
        if news {
            let _busy = BUSY.lock();
            let _ = set_revealed(&app, true);
        }
    }
}

fn change_settings(app: &AppHandle, f: impl FnOnce(&mut Settings)) {
    let shared = app.state::<Shared>();
    let mut eng = shared.lock().unwrap();
    f(&mut eng.settings);
    crate::engine::save_settings(&eng.settings_path, &eng.settings);
}

#[tauri::command(async)]
pub fn menubar_watch(app: AppHandle, id: String, watched: bool) -> Result<State, String> {
    change_settings(&app, |s| {
        s.watched.retain(|w| *w != id);
        if watched {
            s.watched.push(id);
        }
    });
    state(&app)
}

/// Remember which icons are hidden now.
#[tauri::command(async)]
pub fn menubar_profile_save(app: AppHandle, name: String) -> Result<State, String> {
    let name: String = name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err("Give the profile a name".into());
    }
    let _busy = BUSY.lock();
    let now = state(&app)?;
    if now.items.is_empty() {
        return Err("Turn on the menu bar group first".into());
    }
    let ids = |hidden| now.items.iter().filter(|i| i.hidden == hidden).map(|i| i.id.clone()).collect();
    let profile = Profile { name, hidden: ids(true), visible: ids(false) };
    change_settings(&app, |s| match s.profiles.iter_mut().find(|p| p.name == profile.name) {
        Some(p) => *p = profile,
        None => s.profiles.push(profile),
    });
    state(&app)
}

#[tauri::command(async)]
pub fn menubar_profile_delete(app: AppHandle, name: String) -> Result<State, String> {
    change_settings(&app, |s| s.profiles.retain(|p| p.name != name));
    state(&app)
}

/// Move only the icons that are on the wrong side. Icons the profile doesn't know stay put.
#[tauri::command(async)]
pub fn menubar_profile_apply(app: AppHandle, name: String) -> Result<State, String> {
    let _busy = BUSY.lock();
    let profile = {
        let shared = app.state::<Shared>();
        let eng = shared.lock().unwrap();
        eng.settings.profiles.iter().find(|p| p.name == name).cloned()
    }
    .ok_or("That profile no longer exists")?;
    set_revealed(&app, false)?;
    let mut failed = Vec::new();
    // Hiding first makes room for the icons that come out.
    for hide in [true, false] {
        let wanted = if hide { &profile.hidden } else { &profile.visible };
        for icon in ax::icons().iter().filter(|i| wanted.contains(&i.id) && in_group(&i.id) != hide) {
            if move_icon(&app, &icon.id, hide).is_err() {
                failed.push(icon.name.clone());
            }
        }
    }
    if failed.is_empty() { state(&app) } else { Err(format!("Couldn't move {}", failed.join(", "))) }
}

/// Restore the group when KitCutBar starts.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let handle = app.clone();
        if on_main(&app, move |mtm| create(handle, mtm)).is_ok() {
            std::thread::sleep(Duration::from_secs(2));
            let _busy = BUSY.lock();
            let _ = set_revealed(&app, false);
        }
    });
}

/// Make our own two icons tiny, so a move has at least as much room as before the group
/// existed. Returns the cat's normal length.
fn squeeze(app: &AppHandle) -> Result<f64, String> {
    set_lengths(app, NARROW, NARROW)
}

fn set_lengths(app: &AppHandle, cat: f64, button: f64) -> Result<f64, String> {
    on_main(app, move |_| {
        BAR.with_borrow(|b| b.as_ref().map(|b| b.button.setLength(button)));
    })?;
    let tray = app.tray_by_id("main").ok_or("KitCutBar's icon is missing")?;
    tray.with_inner_tray_icon(move |t| {
        t.ns_status_item().map_or(cat, |i| {
            let old = i.length();
            i.setLength(cat);
            old
        })
    })
    .map_err(|e| e.to_string())
}

/// Starts and ends with the group hidden.
fn move_icon(app: &AppHandle, id: &str, hide: bool) -> Result<(), String> {
    // Try slightly different drop points: where macOS makes room depends on icon widths.
    for past in [3.0, 12.0, 24.0] {
        if in_group(id) == hide {
            return Ok(());
        }
        set_revealed(app, true)?;
        let cat_length = match squeeze(app) {
            Ok(length) => length,
            Err(e) => {
                let _ = set_lengths(app, VARIABLE, BUTTON);
                let _ = set_revealed(app, false);
                return Err(e);
            }
        };
        std::thread::sleep(SETTLE);
        panel::keep_open(true);
        let dragged = drag(app, id, hide, past);
        std::thread::sleep(SETTLE);
        panel::keep_open(false);
        // Always undo everything first, then report.
        let restored = set_lengths(app, cat_length, BUTTON);
        let hidden = set_revealed(app, false);
        dragged.and(restored.map(drop)).and(hidden)?;
    }
    if in_group(id) == hide {
        return Ok(());
    }
    Err("macOS didn't move that icon. The menu bar may be too full to show it.".into())
}

fn drag(app: &AppHandle, id: &str, hide: bool, past: f64) -> Result<(), String> {
    let l = layout(app)?.ok_or("The menu bar group is turned off")?;
    let icon = ax::icons().into_iter().find(|i| i.id == id).ok_or("That icon is no longer in the menu bar")?;
    let handle = app.clone();
    let cat = on_main(app, move |_| panel::tray_frame(&handle).map(|(t, _)| t.origin.x + t.size.width))?;
    let to = if hide { l.divider_left - past } else { cat.unwrap_or(l.divider_right) + past };
    let f = icon.frame;
    let from = NSPoint::new(f.origin.x + f.size.width / 2.0, f.origin.y + f.size.height / 2.0);
    if ax::command_drag(from, to) { Ok(()) } else { Err("Release the mouse button and try again".into()) }
}

#[tauri::command(async)]
pub fn menubar_state(app: AppHandle) -> Result<State, String> {
    state(&app)
}

#[tauri::command(async)]
pub fn menubar_allow() {
    ax::request_trust();
}

#[tauri::command(async)]
pub fn menubar_enable(app: AppHandle, enabled: bool) -> Result<State, String> {
    let _busy = BUSY.lock();
    let handle = app.clone();
    on_main(&app, move |mtm| if enabled { create(handle, mtm) } else { remove() })?;
    change_settings(&app, |s| s.menubar_group = enabled);
    std::thread::sleep(SETTLE);
    if enabled {
        set_revealed(&app, false)?;
    }
    state(&app)
}

#[tauri::command(async)]
pub fn menubar_reveal(app: AppHandle, revealed: bool) -> Result<State, String> {
    let _busy = BUSY.lock();
    set_revealed(&app, revealed)?;
    state(&app)
}

#[tauri::command(async)]
pub fn menubar_move(app: AppHandle, id: String, hide: bool) -> Result<State, String> {
    let _busy = BUSY.lock();
    set_revealed(&app, false)?;
    move_icon(&app, &id, hide)?;
    state(&app)
}

#[tauri::command(async)]
pub fn menubar_open(app: AppHandle, id: String) -> Result<(), String> {
    let _busy = BUSY.lock();
    if in_group(&id) {
        set_revealed(&app, true)?;
        std::thread::sleep(SETTLE);
    }
    ax::icons().iter().find(|i| i.id == id).ok_or("That icon is no longer in the menu bar")?.press();
    Ok(())
}
