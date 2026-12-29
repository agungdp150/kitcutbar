use crate::adapters;
use crate::db::Db;
use crate::hooks::{Broker, Gate, Request};
use crate::rules::Rules;
use crate::tray::{self, Dot};
use crate::{jump, summary};
use crate::model::*;
use crate::terminal::{self, AgentProc};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;

pub struct Engine {
    pub sessions: Vec<Session>,
    pub settings: Settings,
    pub db: Db,
    pub settings_path: PathBuf,
    prev: HashMap<String, String>,
    notified: HashSet<String>,
    prompts: HashMap<String, String>,
    done_at: HashMap<String, Instant>,
    bootstrapped: bool,
    /// An agent finished since the panel was last opened.
    pub news: bool,
    dot: Option<Dot>,
}

pub type Shared = Arc<Mutex<Engine>>;

pub fn load_settings(path: &PathBuf) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_settings(path: &PathBuf, s: &Settings) {
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(path, t);
    }
}

pub fn start(app: AppHandle, data_dir: PathBuf, rules: Rules) -> (Shared, Broker) {
    let settings = load_settings(&data_dir.join("settings.json"));
    let shared: Shared = Arc::new(Mutex::new(Engine {
        sessions: vec![],
        settings,
        db: Db::open(&data_dir),
        settings_path: data_dir.join("settings.json"),
        prev: HashMap::new(),
        notified: HashSet::new(),
        prompts: HashMap::new(),
        done_at: HashMap::new(),
        bootstrapped: false,
        news: false,
        dot: None,
    }));
    let broker = Broker::default();
    let (wake, woken) = std::sync::mpsc::channel();
    let e3 = shared.clone();
    let gate = move |agent: &str, request: &serde_json::Value| {
        let s = e3.lock().unwrap().settings.clone();
        let watched = if agent == "qwen" { s.agents.qwen } else { s.agents.claude };
        if !s.approvals || s.paused || !watched {
            return Gate::Ignore;
        }
        let text = |k: &str| request[k].as_str().unwrap_or_default();
        if s.rules && rules.allows(text("tool_name"), &request["tool_input"], text("cwd")) {
            return Gate::Allow;
        }
        Gate::Ask
    };
    if let Err(e) = broker.start(gate, move || {
        let _ = wake.send(());
    }) {
        eprintln!("kitcutbar: approvals from the panel are unavailable: {e}");
    }
    let e2 = shared.clone();
    let b2 = broker.clone();
    let mut refresh = false;
    std::thread::spawn(move || loop {
        let (poll, paused) = {
            let eng = e2.lock().unwrap();
            (eng.settings.poll.clamp(1, 10), eng.settings.paused)
        };
        if !paused || refresh {
            tick(&app, &e2, &b2);
        }
        let wait = Duration::from_secs(poll);
        let started = Instant::now();
        // Requests show up at once instead of on the next poll.
        refresh = woken.recv_timeout(wait).is_ok();
        while woken.try_recv().is_ok() {}
        if !refresh {
            // recv_timeout returns early if the listener never started
            std::thread::sleep(wait.saturating_sub(started.elapsed()));
        }
    });
    (shared, broker)
}

fn notify(app: &AppHandle, settings: &Settings, s: &Session, kind: &str) {
    let gate = match kind {
        "done" => settings.notify_done,
        "error" => settings.notify_error,
        "waiting" => settings.notify_input,
        "stuck" => settings.notify_stuck,
        _ => false,
    };
    if !gate {
        return;
    }
    let name = agent_name(&s.agent);
    let (title, body) = match kind {
        "done" => (
            format!("{} finished 🎉", name),
            format!("{} · {} · {}", s.project, s.task, fmt_dur(s.elapsed)),
        ),
        "error" => (
            format!("{} hit an error", name),
            format!("{} · check the session log", s.project),
        ),
        "stuck" => (
            format!("{} may be stuck", name),
            format!("{} · no progress for {} minutes", s.project, s.quiet_for / 60),
        ),
        _ => (
            format!("{} needs your input", name),
            format!(
                "{} · {}",
                s.project,
                match (s.approvals.last(), &s.pending_cmd) {
                    (Some(a), _) => adapters::short(&format!("{}: {}", a.tool, a.detail), 200),
                    (None, Some(p)) => adapters::short(p, 200),
                    _ => "answer it in the terminal".into(),
                }
            ),
        ),
    };
    let mut b = app.notification().builder().title(title).body(body);
    if settings.sound {
        b = b.sound("default");
    }
    let _ = b.show();
}

/// Codex, Gemini and Qwen don't record whether they are still running, so ask the process
/// list: a session whose agent is gone (or belongs to an older run there) is finished.
fn close_ended_sessions(candidates: &mut [Session], procs: &[AgentProc], now: u64) {
    let mut kept: HashMap<(String, String), usize> = HashMap::new();
    for i in newest_first(candidates) {
        let c = &mut candidates[i];
        if c.agent == "claude" || c.status == "done" || c.status == "error" {
            continue;
        }
        // As many sessions stay open in a folder as there are agents running in it.
        let running = procs.iter().filter(|p| runs_in(p, c)).count();
        let n = kept.entry((c.agent.clone(), c.path.clone())).or_default();
        let open = *n < running;
        *n += open as usize;
        // Runs without a terminal (scripts, desktop apps) show while they write their log.
        let active = c.status != "idle" && now.saturating_sub(c.mtime) <= 120;
        if !open && !active {
            c.status = "done".into();
        }
    }
}

fn runs_in(p: &AgentProc, c: &Session) -> bool {
    // Gemini doesn't expose its project folder.
    p.agent == c.agent && (p.cwd == c.path || c.agent == "gemini")
}

fn newest_first(candidates: &[Session]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(candidates[i].mtime));
    order
}

/// Codex, Gemini and Qwen prompts are only visible on screen. A session waiting on one
/// writes nothing to its log, so this must run before the inactivity timeout.
fn detect_terminal_prompts(candidates: &mut [Session], procs: &[AgentProc]) {
    let open = |c: &Session| c.agent != "claude" && (c.status == "working" || c.status == "waiting");
    if !candidates.iter().any(|c| open(c) && procs.iter().any(|p| runs_in(p, c))) {
        return;
    }
    let tabs = terminal::enumerate();
    // Newest first: the one matching process belongs to the most recent session there.
    let mut taken = HashSet::new();
    for i in newest_first(candidates) {
        let c = &mut candidates[i];
        if !open(c) || !taken.insert((c.agent.clone(), c.path.clone())) {
            continue;
        }
        let Some(tab) = terminal::find_agent_tab(&tabs, procs, &c.agent, &c.path) else { continue };
        if let Some(block) = terminal::approval_block(&tab.contents, &c.agent) {
            c.status = "waiting".into();
            // Without a terminal the panel shows the prompt but offers no buttons.
            c.terminal = terminal::complete(&block).then(|| tab.reference());
            c.pending_cmd = Some(block);
        }
    }
}

/// Put each hook request on its session, adding a card if the session has none yet.
fn attach_approvals(candidates: &mut Vec<Session>, requests: Vec<Request>) {
    for r in requests {
        let id = format!("{}:{}", r.agent, r.session_id);
        let i = candidates.iter().position(|c| c.id == id).unwrap_or_else(|| {
            candidates.insert(0, Session::new(&r.agent, &r.session_id, &r.cwd));
            0
        });
        candidates[i].status = "waiting".into();
        candidates[i].approvals.push(r.approval);
    }
}

fn tick(app: &AppHandle, shared: &Shared, broker: &Broker) {
    // Slow work (files, ps, osascript) happens before taking the engine lock.
    let (enabled, stuck_after) = {
        let s = &shared.lock().unwrap().settings;
        (s.agents.clone(), s.stuck_minutes.clamp(1, 120) * 60)
    };
    let mut candidates = adapters::scan_all(&enabled);
    let now = adapters::now_epoch();
    let others = candidates.iter().any(|c| c.agent != "claude");
    let procs = if others { terminal::agent_procs() } else { vec![] };
    detect_terminal_prompts(&mut candidates, &procs);
    close_ended_sessions(&mut candidates, &procs, now);
    for c in &mut candidates {
        c.quiet_for = now.saturating_sub(c.active_at);
        let pid = jump::agent_pid(c, &procs);
        c.jump = pid.is_some();
        // Claude and Codex record how a turn ended, so silence means a long step or a
        // stuck agent. The others can only be judged by silence.
        let reports = c.agent == "claude" || c.agent == "codex" && pid.is_some();
        if !reports && c.status == "working" && c.quiet_for > 120 {
            c.status = "done".into();
        }
        c.stuck = c.status == "working" && c.quiet_for >= stuck_after;
    }
    attach_approvals(&mut candidates, broker.list());
    // Needs you, then busy, then idle; most recent first within each.
    candidates.sort_by_key(|c| {
        let rank = match c.status.as_str() {
            "waiting" => 0,
            "working" => 1,
            "idle" => 3,
            _ => 2,
        };
        (rank, std::cmp::Reverse(c.mtime))
    });

    let mut to_notify: Vec<(Session, String)> = Vec::new();
    let (payload, title, tip, settings, dot) = {
    let mut eng = shared.lock().unwrap();

    let first_tick = !eng.bootstrapped;
    for c in &candidates {
        let prev = eng.prev.get(&c.id).cloned().unwrap_or_default();
        if c.status == "working" {
            // re-arm notifications for the next completion of this session
            eng.notified.remove(&format!("{}:done", c.id));
            eng.notified.remove(&format!("{}:error", c.id));
            eng.notified.remove(&format!("{}:waiting", c.id));
            eng.notified.remove(&format!("{}:idle", c.id));
            eng.done_at.remove(&c.id);
        }
        // One notification per request: a session can go from one approval to the next.
        let stuck = format!("{}:stuck", c.id);
        if !c.stuck {
            eng.notified.remove(&stuck);
        } else if eng.notified.insert(stuck) && !first_tick {
            to_notify.push((c.clone(), "stuck".into()));
        }
        for a in &c.approvals {
            if eng.notified.insert(format!("approval:{}", a.id)) {
                to_notify.push((c.clone(), "waiting".into()));
            }
        }
        if let (true, Some(prompt)) = (c.approvals.is_empty(), &c.pending_cmd) {
            // Likewise when one on-screen prompt directly follows another.
            let last = eng.prompts.insert(c.id.clone(), prompt.clone());
            if last.is_some_and(|l| l != *prompt) {
                eng.notified.remove(&format!("{}:waiting", c.id));
            }
        } else {
            eng.prompts.remove(&c.id);
        }
        let new_prompt = c.status == "waiting"
            && c.approvals.is_empty()
            && !eng.notified.contains(&format!("{}:waiting", c.id));
        if prev == c.status && !new_prompt {
            continue;
        }
        let key = format!("{}:{}", c.id, c.status);
        if (c.status == "done" || c.status == "error" || c.status == "idle")
            && !eng.notified.contains(&key)
        {
            eng.notified.insert(key.clone());
            let h = HistoryEntry {
                id: c.id.clone(),
                agent: c.agent.clone(),
                project: c.project.clone(),
                task: c.task.clone(),
                elapsed: c.elapsed,
                tokens: c.tokens,
                files: c.files,
                status: c.status.clone(),
                when: chrono::Local::now().format("%b %-d, %H:%M").to_string(),
                result: if c.status == "done" {
                    "Finished".into()
                } else if c.status == "idle" {
                    "Turn finished — idle".into()
                } else {
                    "Stopped with errors".into()
                },
                model: c.model.clone(),
                transcript: c.log.iter().map(|l| l.text.clone()).collect::<Vec<_>>().join("\n"),
            };
            eng.db.insert(&h);
            // first tick after launch: archive pre-existing runs silently, no notification burst
            // Closing an idle agent, or opening a new one, finishes nothing.
            if eng.bootstrapped && (prev == "working" || prev == "waiting") {
                summary::record(&eng.db.0, &h, now);
                eng.news = true;
                let kind = if c.status == "idle" { "done" } else { c.status.as_str() };
                to_notify.push((c.clone(), kind.to_string()));
                eng.done_at.insert(c.id.clone(), Instant::now());
            }
        }
        if c.status == "waiting" && c.approvals.is_empty() && !eng.notified.contains(&key) {
            eng.notified.insert(key);
            if eng.bootstrapped {
                to_notify.push((c.clone(), "waiting".into()));
            }
        }
    }
    eng.bootstrapped = true;

    candidates.retain(|c| {
        if c.status == "done" || c.status == "error" {
            if first_tick {
                false
            } else {
                eng.done_at
                    .get(&c.id)
                    .map(|t| t.elapsed().as_secs() < 45)
                    .unwrap_or(false) // ended before KitCutBar started
            }
        } else {
            true
        }
    });

    eng.prev = candidates
        .iter()
        .map(|c| (c.id.clone(), c.status.clone()))
        .collect();
    eng.sessions = candidates;

    let waiting = eng.sessions.iter().filter(|s| s.status == "waiting").count();
    let payload = StatePayload {
        sessions: eng.sessions.clone(),
        history_count: eng.db.count(),
        waiting,
    };
    let live = payload
        .sessions
        .iter()
        .filter(|s| s.status == "working" || s.status == "waiting")
        .count();
    let title = match eng.settings.menubar.as_str() {
        "status" if waiting > 0 => waiting.to_string(),
        "count" => {
            if live > 0 {
                format!("{}", live)
            } else {
                String::new()
            }
        }
        "percent" => {
            let pcts: Vec<u64> = payload
                .sessions
                .iter()
                .filter(|s| s.status == "working" || s.status == "waiting")
                .map(|s| {
                    if s.todos.is_empty() {
                        0
                    } else {
                        (s.todos.iter().filter(|t| t.done).count() as u64 * 100)
                            / s.todos.len() as u64
                    }
                })
                .collect();
            if pcts.is_empty() {
                String::new()
            } else {
                format!("{}%", pcts.iter().sum::<u64>() / pcts.len() as u64)
            }
        }
        _ => String::new(),
    };
    let tip = if waiting > 0 {
        "KitCutBar — an agent needs your input".to_string()
    } else {
        format!("KitCutBar — {} agent(s) live", live)
    };
    let dot = if eng.settings.menubar == "icon" {
        Dot::None
    } else if waiting > 0 {
        Dot::Waiting
    } else if eng.news {
        Dot::Finished
    } else if live > 0 {
        Dot::Working
    } else {
        Dot::None
    };
    // Redrawing the menu bar on every tick would be wasteful.
    let dot = (eng.dot.replace(dot) != Some(dot)).then_some(dot);
    (payload, title, tip, eng.settings.clone(), dot)
    }; // engine lock released before any main-thread dispatch (notify/emit/tray)

    for (s, kind) in &to_notify {
        notify(app, &settings, s, kind);
    }
    let _ = app.emit("state://updated", &payload);

    #[cfg(debug_assertions)]
    eprintln!(
        "[kitcutbar] tick: {} sessions ({} working, {} idle, {} waiting), history {}",
        payload.sessions.len(),
        payload.sessions.iter().filter(|s| s.status == "working").count(),
        payload.sessions.iter().filter(|s| s.status == "idle").count(),
        payload.waiting,
        payload.history_count
    );

    if let Some(tray) = app.tray_by_id("main") {
        if let Some(Ok(icon)) = dot.map(tray::icon) {
            let _ = tray.set_icon(Some(icon));
        }
        let _ = tray.set_title(Some(title));
        let _ = tray.set_tooltip(Some(tip));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(agent: &str, id: &str, status: &str, mtime: u64) -> Session {
        Session { status: status.into(), mtime, ..Session::new(agent, id, "/w") }
    }

    #[test]
    fn sessions_without_a_process_are_closed() {
        let procs = vec![AgentProc { pid: 1, agent: "qwen".into(), tty: "ttys001".into(), cwd: "/w".into() }];
        let mut two = vec![session("qwen", "a", "idle", 1), session("qwen", "b", "idle", 2)];
        let both = [procs.clone(), procs.clone()].concat();
        close_ended_sessions(&mut two, &both, 1000);
        assert!(two.iter().all(|c| c.status == "idle"));

        let mut c = vec![
            session("qwen", "older", "idle", 100),
            session("qwen", "open", "idle", 900),
            session("qwen", "script", "working", 950),
            session("codex", "ended", "idle", 990),
            session("codex", "silent", "working", 800),
            session("claude", "x", "idle", 1),
        ];
        c[2].path = "/elsewhere".into();
        close_ended_sessions(&mut c, &procs, 1000);
        let st: Vec<_> = c.iter().map(|c| c.status.as_str()).collect();
        assert_eq!(st, ["done", "idle", "working", "done", "done", "idle"]);
    }
}
