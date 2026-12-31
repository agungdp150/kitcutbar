#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adapters;
mod db;
mod ax;
mod engine;
mod hook_install;
mod hooks;
mod inbox;
mod jump;
mod menubar;
mod model;
mod notify;
mod panel;
mod rules;
mod summary;
mod terminal;
mod tray;
mod usage;

use engine::Shared;
use hook_install::HookStatus;
use hooks::Broker;
use model::{HistoryEntry, Session, Settings};
use rules::{Rule, Rules};
use summary::Summary;
use usage::Usage;
use std::path::PathBuf;
use tauri::image::Image;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{ActivationPolicy, Manager};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

const JUMP_KEYS: &str = "ctrl+alt+KeyJ";
const OPEN_KEYS: &str = "ctrl+alt+KeyK";

#[tauri::command]
fn hide_panel(app: tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("panel") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn get_sessions(state: tauri::State<Shared>) -> Vec<Session> {
    state.lock().unwrap().sessions.clone()
}

#[tauri::command]
fn get_inbox(state: tauri::State<Shared>) -> Vec<inbox::Item> {
    state.lock().unwrap().inbox()
}

#[tauri::command]
fn inbox_dismiss(state: tauri::State<Shared>, id: i64) -> Vec<inbox::Item> {
    let eng = state.lock().unwrap();
    inbox::dismiss(&eng.db.0, id);
    eng.refresh();
    eng.inbox()
}

#[tauri::command]
fn inbox_clear(state: tauri::State<Shared>) -> Vec<inbox::Item> {
    let eng = state.lock().unwrap();
    inbox::clear(&eng.db.0);
    eng.refresh();
    eng.inbox()
}

#[tauri::command]
fn get_history(state: tauri::State<Shared>) -> Vec<HistoryEntry> {
    state.lock().unwrap().db.latest(100)
}

#[tauri::command]
fn get_settings(state: tauri::State<Shared>) -> Settings {
    state.lock().unwrap().settings.clone()
}

#[tauri::command]
fn set_setting(
    state: tauri::State<Shared>,
    broker: tauri::State<Broker>,
    app: tauri::AppHandle,
    key: String,
    value: serde_json::Value,
) -> Settings {
    let (out, launch) = {
        let mut eng = state.lock().unwrap();
        let s = &mut eng.settings;
        match key.as_str() {
            "launch" => s.launch = value.as_bool().unwrap_or(true),
            "menubar" => s.menubar = value.as_str().filter(|v| matches!(*v, "count" | "icon")).unwrap_or("status").into(),
            "poll" => s.poll = value.as_u64().unwrap_or(2).clamp(1, 10),
            "paused" => s.paused = value.as_bool().unwrap_or(false),
            "notifyDone" => s.notify_done = value.as_bool().unwrap_or(true),
            "notifyInput" => s.notify_input = value.as_bool().unwrap_or(true),
            "notifyConflict" | "notify_conflict" => s.notify_conflict = value.as_bool().unwrap_or(true),
            "notifyError" => s.notify_error = value.as_bool().unwrap_or(true),
            "sound" => s.sound = value.as_bool().unwrap_or(false),
            "approvals" => s.approvals = value.as_bool().unwrap_or(true),
            "notifyStuck" => s.notify_stuck = value.as_bool().unwrap_or(true),
            "stuckMinutes" => s.stuck_minutes = value.as_u64().unwrap_or(10).clamp(1, 120),
            "shortcuts" => s.shortcuts = value.as_bool().unwrap_or(true),
            "rules" => s.rules = value.as_bool().unwrap_or(true),
            k if k.starts_with("agents.") => {
                let en = value.as_bool().unwrap_or(true);
                match k.trim_start_matches("agents.") {
                    "claude" => s.agents.claude = en,
                    "codex" => s.agents.codex = en,
                    "gemini" => s.agents.gemini = en,
                    "qwen" => s.agents.qwen = en,
                    _ => {}
                }
            }
            _ => {}
        }
        let out = s.clone();
        engine::save_settings(&eng.settings_path, &out);
        (out.clone(), out.launch)
    };
    if !out.approvals || out.paused || !out.agents.claude || !out.agents.qwen {
        broker.release_all();
    }
    if key == "shortcuts" {
        set_shortcut(&app, out.shortcuts);
    }
    if key == "launch" {
        if launch {
            let _ = app.autolaunch().enable();
        } else {
            let _ = app.autolaunch().disable();
        }
    }
    out
}

#[tauri::command]
fn open_terminal(path: String) -> Result<(), String> {
    if path.is_empty() {
        return Err("This session has no known project path".into());
    }
    std::process::Command::new("open")
        .args(["-a", "Terminal", &path])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Bring the agent's own window or Terminal tab to the front.
#[tauri::command(async)]
fn jump_to_agent(app: tauri::AppHandle, state: tauri::State<Shared>, id: String) -> Result<(), String> {
    let s = state.lock().unwrap().sessions.iter().find(|s| s.id == id).cloned();
    let s = s.ok_or("This agent is no longer running")?;
    focus_agent(&app, &state, &s, &terminal::agent_procs())
}

fn focus_agent(app: &tauri::AppHandle, state: &Shared, s: &Session, procs: &[terminal::AgentProc]) -> Result<(), String> {
    let pid = jump::agent_pid(s, procs).ok_or("Can't tell which window this agent is in")?;
    jump::place(pid).ok_or("This agent has no window on this Mac")?.show()?;
    panel::hide(app);
    let eng = state.lock().unwrap();
    inbox::jumped(&eng.db.0, &s.id);
    eng.refresh();
    Ok(())
}

fn set_shortcut(app: &tauri::AppHandle, on: bool) {
    let keys = app.global_shortcut();
    let _ = keys.unregister_all();
    if on {
        if let Err(e) = keys.on_shortcut(JUMP_KEYS, |app, _, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }
            let app = app.clone();
            std::thread::spawn(move || {
                let state = app.state::<Shared>();
                let waiting = state.lock().unwrap().longest_waiting();
                if !waiting.is_empty() {
                    let procs = terminal::agent_procs();
                    if waiting.iter().any(|s| focus_agent(&app, &state, s, &procs).is_ok()) {
                        return;
                    }
                }
                panel::show(&app);
            });
        }) {
            eprintln!("kitcutbar: the jump shortcut is taken: {e}");
        }
        let open = |app: &tauri::AppHandle, _: &_, e: tauri_plugin_global_shortcut::ShortcutEvent| {
            if e.state() == ShortcutState::Pressed {
                panel::toggle(app);
            }
        };
        if let Err(e) = keys.on_shortcut(OPEN_KEYS, open) {
            eprintln!("kitcutbar: the keyboard shortcut is taken: {e}");
        }
    }
}

#[tauri::command(async)]
fn get_usage() -> Result<Vec<Usage>, String> {
    let (home, exe) = hook_env()?;
    Ok(usage::collect(&home, &exe, adapters::now_epoch()))
}

#[tauri::command(async)]
fn usage_connect(enabled: bool) -> Result<Vec<Usage>, String> {
    let (home, exe) = hook_env()?;
    if enabled {
        usage::connect_claude(&home, &exe)?;
    } else {
        usage::disconnect_claude(&home)?;
    }
    get_usage()
}

#[tauri::command(async)]
fn daily_summary(state: tauri::State<Shared>, date: Option<String>) -> Result<Summary, String> {
    summary::day(&state.lock().unwrap().db.0, date.as_deref())
}

#[tauri::command]
fn get_rules(rules: tauri::State<Rules>) -> Vec<Rule> {
    rules.list()
}

#[tauri::command]
fn remove_rule(rules: tauri::State<Rules>, id: String) -> Result<Vec<Rule>, String> {
    rules.remove(&id)?;
    Ok(rules.list())
}

/// Approve this request, and the same command in the same folder from now on.
#[tauri::command(async)]
fn approve_always(broker: tauri::State<Broker>, rules: tauri::State<Rules>, id: String) -> Result<String, String> {
    let (path, command) = broker.answer_always(&id)?;
    Ok(match rules.add(&path, &command) {
        Ok(()) => "Approved, and allowed from now on ✓".into(),
        Err(e) => format!("Approved once. The rule wasn't saved: {e}"),
    })
}

#[tauri::command]
fn open_finder(path: String) -> Result<(), String> {
    if path.is_empty() {
        return Err("This session has no known project path".into());
    }
    std::process::Command::new("open")
        .arg(&path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(serde::Serialize)]
struct ApprovalInfo {
    id: String,
    agent: String,
    project: String,
    prompt: String,
    terminal: Option<model::TerminalRef>,
    supported: bool,
}

/// Terminal-scraped prompt (Codex, Gemini, Qwen), re-read from the screen.
#[tauri::command(async)]
fn get_approval(state: tauri::State<Shared>, id: String) -> Result<ApprovalInfo, String> {
    let s = {
        let eng = state.lock().unwrap();
        eng.sessions
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or("Session not found")?
    };
    let tabs = terminal::enumerate();
    let tab = terminal::find_agent_tab(&tabs, &terminal::agent_procs(), &s.agent, &s.path);
    let prompt = tab.and_then(|t| terminal::approval_block(&t.contents, &s.agent));
    Ok(ApprovalInfo {
        id: s.id,
        agent: s.agent,
        project: s.project,
        supported: prompt.as_deref().is_some_and(terminal::complete),
        terminal: tab.map(|t| t.reference()),
        prompt: prompt.or(s.pending_cmd).unwrap_or(s.step),
    })
}

/// `prompt` and `tty` are what the user saw; the answer is only sent if that prompt is still
/// on screen in that tab.
#[tauri::command(async)]
fn respond_approval(
    state: tauri::State<Shared>,
    id: String,
    approve: bool,
    prompt: String,
    tty: String,
) -> Result<String, String> {
    respond_screen(&state, &id, approve, &prompt, &tty)
}

/// The same, for the panel and for a notification's buttons.
fn respond_screen(state: &Shared, id: &str, approve: bool, prompt: &str, tty: &str) -> Result<String, String> {
    let (agent, path) = {
        let eng = state.lock().unwrap();
        if !eng.settings.approvals {
            return Err("Approvals are turned off in Settings".into());
        }
        let s = eng.sessions.iter().find(|s| s.id == id).ok_or("Session not found")?;
        if s.status != "waiting" {
            return Err("This session is not waiting for approval anymore".into());
        }
        (s.agent.clone(), s.path.clone())
    };
    let tabs = terminal::enumerate();
    let tab = terminal::find_agent_tab(&tabs, &terminal::agent_procs(), &agent, &path)
        .ok_or("Can't tell which Terminal tab this agent is in — answer it there.")?;
    if tab.tty != tty {
        return Err("This agent moved to another tab — answer it there.".into());
    }
    terminal::send_response(tab, &agent, approve, prompt)?;
    Ok(sent(approve))
}

fn sent(approve: bool) -> String {
    if approve { "Approved ✓" } else { "Denied ✕" }.to_string()
}

/// Claude request received through the hook.
#[tauri::command(async)]
fn answer_approval(broker: tauri::State<Broker>, id: String, approve: bool) -> Result<String, String> {
    broker.answer(&id, approve)?;
    Ok(sent(approve))
}

fn hook_env() -> Result<(PathBuf, PathBuf), String> {
    let home = dirs::home_dir().ok_or("No home folder")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok((home, exe))
}

#[tauri::command(async)]
fn hook_status() -> Result<HookStatus, String> {
    let (home, exe) = hook_env()?;
    Ok(hook_install::status(&home, &exe))
}

#[tauri::command(async)]
fn set_hook(enabled: bool) -> Result<HookStatus, String> {
    let (home, exe) = hook_env()?;
    if enabled {
        hook_install::install(&home, &exe)?;
    } else {
        hook_install::uninstall(&home)?;
    }
    Ok(hook_install::status(&home, &exe))
}

#[tauri::command(async)]
fn qwen_hook_status() -> Result<HookStatus, String> {
    let (home, exe) = hook_env()?;
    Ok(hook_install::qwen_status(&home, &exe))
}

#[tauri::command(async)]
fn set_qwen_hook(enabled: bool) -> Result<HookStatus, String> {
    let (home, exe) = hook_env()?;
    if enabled {
        hook_install::qwen_install(&home, &exe)?;
    } else {
        hook_install::qwen_uninstall(&home)?;
    }
    qwen_hook_status()
}

/// Command-line modes that run without the UI. Returns false to start the app.
fn run_cli() -> bool {
    let result = match std::env::args().nth(1).as_deref() {
        Some(hooks::HOOK_FLAG) => {
            hooks::run_hook();
            return true;
        }
        Some("--statusline") => {
            usage::run_statusline();
            return true;
        }
        Some("--install-qwen-hook") => set_qwen_hook(true),
        Some("--remove-qwen-hook") => set_qwen_hook(false),
        Some("--install-hook") => set_hook(true),
        Some("--remove-hook") => set_hook(false),
        _ => return false,
    };
    match result {
        Ok(s) => println!("Approvals hook installed: {} ({})", s.installed, s.files.join(", ")),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    true
}

fn main() {
    if run_cli() {
        return;
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            panel::toggle(app);
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(ActivationPolicy::Accessory);

            let data_dir = app.path().app_data_dir()?;
            let rules = Rules::load(data_dir.join("rules.json"));
            let (shared, broker) = engine::start(app.handle().clone(), data_dir, rules.clone());
            app.manage(rules);
            app.manage(broker);
            app.manage(shared);

            let (launch, grouped, shortcuts) = {
                let state = app.state::<Shared>();
                let eng = state.lock().unwrap();
                (eng.settings.launch, eng.settings.menubar_group, eng.settings.shortcuts)
            };
            // Only on a change: macOS shows a notice each time a login item is registered.
            let login = app.autolaunch();
            if login.is_enabled().is_ok_and(|on| on != launch) {
                let _ = if launch { login.enable() } else { login.disable() };
            }

            let tray_icon = Image::from_bytes(include_bytes!("../icons/tray.png"))?;
            let _tray = TrayIconBuilder::with_id("main")
                .icon(tray_icon)
                .tooltip("KitCutBar")
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        panel::toggle(tray.app_handle());
                    }
                })
                .build(app)?;

            app.state::<Shared>().lock().unwrap().tray_ready();
            panel::setup(app.handle());
            set_shortcut(app.handle(), shortcuts);
            ax::reconnect_mouse();
            menubar::start_watching(app.handle());
            if grouped {
                menubar::start(app.handle());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_sessions,
            get_history,
            get_inbox,
            inbox_dismiss,
            inbox_clear,
            get_settings,
            set_setting,
            open_terminal,
            open_finder,
            get_approval,
            respond_approval,
            answer_approval,
            hook_status,
            set_hook,
            qwen_hook_status,
            set_qwen_hook,
            jump_to_agent,
            get_usage,
            usage_connect,
            daily_summary,
            get_rules,
            remove_rule,
            approve_always,
            menubar::menubar_watch,
            menubar::menubar_profile_save,
            menubar::menubar_profile_apply,
            menubar::menubar_profile_delete,
            menubar::menubar_state,
            menubar::menubar_allow,
            menubar::menubar_enable,
            menubar::menubar_reveal,
            menubar::menubar_move,
            menubar::menubar_open,
            hide_panel
        ])
        .run(tauri::generate_context!())
        .expect("error while running KitCutBar");
}
