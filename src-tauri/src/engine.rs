use crate::adapters;
use crate::db::Db;
use crate::hooks::{Broker, Gate, Request};
use crate::rules::Rules;
use crate::tray::{self, Dot};
use crate::{inbox, jump, summary};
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
    closed: HashMap<String, u64>,
    conflicts: inbox::Conflicts,
    waiting_since: HashMap<String, u64>,
    updates: std::sync::mpsc::Sender<Option<Vec<Session>>>,
    dot: Option<Dot>,
}

pub type Shared = Arc<Mutex<Engine>>;

pub fn load_settings(path: &PathBuf) -> Settings {
    let mut settings: Settings = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if settings.menubar == "percent" {
        settings.menubar = "status".into();
        save_settings(path, &settings);
    }
    settings
}

pub fn save_settings(path: &PathBuf, s: &Settings) {
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(path, t);
    }
}

fn new_engine(db: Db, settings: Settings, settings_path: PathBuf,
    updates: std::sync::mpsc::Sender<Option<Vec<Session>>>) -> Engine {
    Engine {
        sessions: vec![],
        settings,
        db,
        settings_path,
        prev: HashMap::new(),
        notified: HashSet::new(),
        prompts: HashMap::new(),
        done_at: HashMap::new(),
        bootstrapped: false,
        closed: HashMap::new(),
        conflicts: Default::default(),
        waiting_since: HashMap::new(),
        updates,
        dot: None,
    }
}

pub fn start(app: AppHandle, data_dir: PathBuf, rules: Rules) -> (Shared, Broker) {
    let settings = load_settings(&data_dir.join("settings.json"));
    let (wake, woken) = std::sync::mpsc::channel();
    let shared = Arc::new(Mutex::new(new_engine(
        Db::open(&data_dir), settings, data_dir.join("settings.json"), wake.clone(),
    )));
    let broker = Broker::default();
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
        let _ = wake.send(None);
    }) {
        eprintln!("kitcutbar: approvals from the panel are unavailable: {e}");
    }
    let e2 = shared.clone();
    let b2 = broker.clone();
    // A single publisher keeps tray and panel updates in order while scans block.
    std::thread::spawn(move || {
        for scan in woken {
            publish(&app, &e2, &b2, scan);
        }
    });
    let scanner = shared.clone();
    std::thread::spawn(move || loop {
        let settings = scanner.lock().unwrap().settings.clone();
        if !settings.paused {
            let candidates = scan(&settings);
            let _ = scanner.lock().unwrap().updates.send(Some(candidates));
        }
        std::thread::sleep(Duration::from_secs(settings.poll.clamp(1, 10)));
    });
    (shared, broker)
}

fn notify(app: &AppHandle, settings: &Settings, s: &Session, kind: &str) {
    let gate = match kind {
        "done" => settings.notify_done,
        "error" | "ended" => settings.notify_error,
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
        "ended" => (
            format!("{} closed before reporting a result", name),
            format!("{} · {}", s.project, s.task),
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
    send_notification(app, settings, title, body);
}

fn send_notification(app: &AppHandle, settings: &Settings, title: String, body: String) {
    let mut b = app.notification().builder().title(title).body(body);
    if settings.sound {
        b = b.sound("default");
    }
    let _ = b.show();
}

/// How long an agent without a terminal may be silent before it counts as gone.
const SCRIPT_SILENCE: u64 = 600;

// Give scripts without a terminal time to write their next log entry.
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
        c.process_open = open;
        c.process_near = running > 0;
        // Runs without a terminal (scripts, desktop apps) show while they write their log.
        // They record how they end, so a long silence is more likely a long step.
        let active = c.status != "idle" && now.saturating_sub(c.mtime) <= SCRIPT_SILENCE;
        if !open && !active {
            c.status = if c.status == "idle" { "done" } else { "ended" }.into();
        } else if open && c.status == "working" && c.agent != "codex"
            && now.saturating_sub(c.active_at) > 120
        {
            c.status = "unknown".into();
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
    // Drop cards backed only by a hook before rebuilding the pending list.
    candidates.retain(|c| !c.hook_only);
    for c in candidates.iter_mut() {
        if !c.approvals.is_empty() {
            // Keep an independent terminal prompt until the next screen read.
            c.status = if c.pending_cmd.is_some() { "waiting" } else { "working" }.into();
            c.approvals.clear();
        }
    }
    for r in requests {
        let id = format!("{}:{}", r.agent, r.session_id);
        let i = candidates.iter().position(|c| c.id == id).unwrap_or_else(|| {
            let mut card = Session::new(&r.agent, &r.session_id, &r.cwd);
            card.hook_only = true;
            candidates.insert(0, card);
            0
        });
        let c = &mut candidates[i];
        c.status = "waiting".into();
        c.stuck = false;
        c.approvals.push(r.approval);
    }
}

fn scan(settings: &Settings) -> Vec<Session> {
    let stuck_after = settings.stuck_minutes.clamp(1, 120) * 60;
    let mut candidates = adapters::scan_all(&settings.agents);
    let now = adapters::now_epoch();
    let others = candidates.iter().any(|c| c.agent != "claude");
    let procs = if others { terminal::agent_procs() } else { vec![] };
    detect_terminal_prompts(&mut candidates, &procs);
    close_ended_sessions(&mut candidates, &procs, now);
    for c in &mut candidates {
        c.quiet_for = now.saturating_sub(c.active_at);
        let pid = jump::agent_pid(c, &procs);
        c.jump = pid.is_some() && c.status != "ended";
        c.stuck = c.status == "working" && c.quiet_for >= stuck_after;
    }
    candidates
}

fn sort_sessions(candidates: &mut [Session]) {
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
}

type Notices = Vec<(Session, String)>;

impl Engine {
    pub fn inbox(&self) -> Vec<inbox::Item> {
        inbox::list(&self.db.0, &self.sessions, adapters::now_epoch())
    }

    pub fn tray_ready(&mut self) {
        // The first scan may have published before the tray existed.
        self.dot = None;
        self.refresh();
    }

    pub fn refresh(&self) {
        let _ = self.updates.send(None);
    }

    pub fn longest_waiting(&self) -> Vec<Session> {
        let mut waiting: Vec<_> = self.sessions.iter().filter(|s| s.status == "waiting").cloned().collect();
        waiting.sort_by_key(|s| self.waiting_since.get(&s.id).copied().unwrap_or(s.mtime));
        waiting
    }
}

fn enabled(s: &Session, agents: &AgentsEnabled) -> bool {
    match s.agent.as_str() {
        "claude" => agents.claude,
        "codex" => agents.codex,
        "gemini" => agents.gemini,
        "qwen" => agents.qwen,
        _ => false,
    }
}

fn reconcile_processes(eng: &mut Engine, candidates: &mut Vec<Session>, now: u64) {
    eng.closed.retain(|id, mt| candidates.iter().any(|s| s.id == *id && s.mtime == *mt && !s.process_near));
    for old in &eng.sessions {
        if !enabled(old, &eng.settings.agents) {
            continue;
        }
        if let Some(c) = candidates.iter_mut().find(|c| c.id == old.id) {
            // An edit can scroll out of the log tail before its overlap window closes.
            for (path, &at) in &old.edits {
                if now.saturating_sub(at) < 3600 {
                    let last = c.edits.entry(path.clone()).or_default();
                    *last = at.max(*last);
                }
            }
            // A vanished process isn't a script. Remember until the log changes. While another
            // one runs there, the two may only have swapped places.
            if old.process_open && !c.process_near {
                eng.closed.insert(c.id.clone(), c.mtime);
            }
        } else if old.agent == "claude" && !old.hook_only && matches!(old.status.as_str(), "working" | "waiting" | "idle") {
            // Claude drops the whole status file when its process exits.
            let mut gone = old.clone();
            let finished = old.status == "idle" || crate::adapters::claude::turn_ended(&old.id);
            gone.status = if finished { "done" } else { "ended" }.into();
            gone.jump = false;
            gone.stuck = false;
            gone.pid = None;
            candidates.push(gone);
        } else if eng.done_at.get(&old.id).is_some_and(|t| t.elapsed().as_secs() < 45)
            && matches!(old.status.as_str(), "done" | "ended" | "error")
        {
            candidates.push(old.clone());
        }
    }
    for c in candidates {
        if eng.closed.contains_key(&c.id) && matches!(c.status.as_str(), "working" | "waiting") {
            c.status = "ended".into();
            c.jump = false;
            c.stuck = false;
        }
    }
}

fn reconcile(eng: &mut Engine, scan: Option<Vec<Session>>, requests: Vec<Request>, now: u64) -> (Notices, Vec<String>) {
    let mut notices = vec![];
    let mut conflicts = vec![];
    if let Some(mut candidates) = scan {
        reconcile_processes(eng, &mut candidates, now);
        attach_approvals(&mut candidates, requests);
        conflicts = eng.conflicts.update(&eng.db.0, &candidates, now, !eng.bootstrapped);
        record_scan(eng, candidates, now, &mut notices);
    } else {
        let pending: Vec<_> = eng.sessions.iter().filter(|c| !c.approvals.is_empty())
            .map(|c| c.id.clone()).collect();
        attach_approvals(&mut eng.sessions, requests);
        for c in &eng.sessions {
            if c.status == "working" && pending.contains(&c.id) {
                inbox::resumed(&eng.db.0, &c.id);
            }
        }
    }
    sort_sessions(&mut eng.sessions);
    eng.waiting_since.retain(|id, _| eng.sessions.iter().any(|s| s.id == *id && s.status == "waiting"));
    for c in &eng.sessions {
        if c.status == "waiting" {
            let since = if c.approvals.is_empty() { c.mtime } else { now };
            eng.waiting_since.entry(c.id.clone()).or_insert(since);
        }
        for a in &c.approvals {
            if eng.notified.insert(format!("approval:{}", a.id)) {
                // A slow status file may still say waiting after the hook exits.
                eng.notified.insert(format!("{}:waiting", c.id));
                let mut card = c.clone();
                card.approvals = vec![a.clone()];
                notices.push((card, "waiting".into()));
            }
        }
    }
    (notices, conflicts)
}

fn record_scan(eng: &mut Engine, mut candidates: Vec<Session>, now: u64, to_notify: &mut Notices) {
    let first_tick = !eng.bootstrapped;
    for c in &candidates {
        let prev = eng.prev.get(&c.id).cloned().unwrap_or_default();
        if matches!(c.status.as_str(), "working" | "unknown" | "waiting") {
            if c.status != "waiting" {
                eng.notified.remove(&format!("{}:waiting", c.id));
            }
            if prev != c.status && c.status == "working" {
                inbox::resumed(&eng.db.0, &c.id);
            }
            for kind in ["done", "error", "ended", "idle"] {
                eng.notified.remove(&format!("{}:{kind}", c.id));
            }
            eng.done_at.remove(&c.id);
        }
        let stuck = format!("{}:stuck", c.id);
        if !c.stuck {
            eng.notified.remove(&stuck);
        } else if eng.notified.insert(stuck) && !first_tick {
            to_notify.push((c.clone(), "stuck".into()));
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
        if matches!(c.status.as_str(), "done" | "error" | "idle" | "ended")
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
                result: if c.status == "ended" {
                    "Ended, result not confirmed".into()
                } else if c.status == "done" {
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
            if eng.bootstrapped && matches!(prev.as_str(), "working" | "waiting" | "unknown") {
                summary::record(&eng.db.0, &h, now);
                let kind = if c.status == "idle" { "done" } else { c.status.as_str() };
                inbox::add(&eng.db.0, &c.id, c, kind, &h.result, now);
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
        if matches!(c.status.as_str(), "done" | "error" | "ended") {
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
}

fn publish(app: &AppHandle, shared: &Shared, broker: &Broker, scan: Option<Vec<Session>>) {
    let mut eng = shared.lock().unwrap();
    // Read the broker at commit time, even for a scan started before this request.
    let (to_notify, conflicts) = reconcile(&mut eng, scan, broker.list(), adapters::now_epoch());
    let waiting = eng.sessions.iter().filter(|s| s.status == "waiting").count();
    let payload = StatePayload {
        inbox: eng.inbox(),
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
    } else if !payload.inbox.is_empty() {
        Dot::Finished
    } else if live > 0 {
        Dot::Working
    } else {
        Dot::None
    };
    // Redrawing the menu bar on every tick would be wasteful.
    let dot = (eng.dot.replace(dot) != Some(dot)).then_some(dot);
    let settings = eng.settings.clone();
    drop(eng);

    let _ = app.emit("state://updated", &payload);
    if settings.notify_conflict {
        for detail in conflicts {
            send_notification(app, &settings, "Same file edited".into(), detail);
        }
    }
    for (s, kind) in &to_notify {
        notify(app, &settings, s, kind);
    }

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

    fn engine() -> Engine {
        let db = Db::init(rusqlite::Connection::open_in_memory().unwrap());
        new_engine(db, Settings::default(), PathBuf::new(), std::sync::mpsc::channel().0)
    }

    fn feed(eng: &mut Engine, sessions: Vec<Session>) -> Notices {
        reconcile(eng, Some(sessions), vec![], adapters::now_epoch()).0
    }

    #[test]
    fn silence_is_not_a_result() {
        let mut eng = engine();
        let mut s = session("qwen", "a", "working", 100);
        s.active_at = 100;
        let proc = AgentProc { pid: 7, agent: "qwen".into(), tty: "tty1".into(), cwd: "/w".into() };
        feed(&mut eng, vec![s.clone()]);
        close_ended_sessions(std::slice::from_mut(&mut s), &[proc], 221);
        assert_eq!(s.status, "unknown");
        assert!(feed(&mut eng, vec![s.clone()]).is_empty());
        assert!(eng.inbox().is_empty());
        assert_eq!(eng.sessions.len(), 1);
        assert_eq!(eng.db.count(), 0);
        s.status = "working".into();
        assert!(feed(&mut eng, vec![s.clone()]).is_empty());
        s.status = "unknown".into();
        feed(&mut eng, vec![s.clone()]);
        s.status = "idle".into();
        assert_eq!(feed(&mut eng, vec![s.clone()])[0].1, "done");
        assert_eq!(eng.inbox()[0].kind, "done");
        close_ended_sessions(std::slice::from_mut(&mut s), &[], 300);
        assert_eq!(s.status, "done");
        assert!(feed(&mut eng, vec![s]).is_empty());
        assert_eq!(summary::day(&eng.db.0, None).unwrap().finished, 1);
    }

    #[test]
    fn closed_process_stays_ended_and_is_counted_once() {
        let mut eng = engine();
        let mut s = session("codex", "one", "working", 20);
        s.process_open = true;
        feed(&mut eng, vec![s.clone()]);
        s.process_open = false;
        assert_eq!(feed(&mut eng, vec![s.clone()])[0].1, "ended");
        assert!(feed(&mut eng, vec![s.clone()]).is_empty());
        assert_eq!(eng.sessions[0].status, "ended");
        assert_eq!(eng.db.latest(1)[0].status, "ended");
        assert_eq!(eng.inbox()[0].detail, "Ended, result not confirmed");
        let day = summary::day(&eng.db.0, None).unwrap();
        assert_eq!((day.finished, day.failed, day.items.len()), (0, 0, 1));
        assert_eq!(day.items[0].status, "ended");
        s.mtime += 1;
        feed(&mut eng, vec![s]);
        assert!(eng.inbox().is_empty());
    }

    #[test]
    fn two_runs_in_one_folder_do_not_end_each_other() {
        let mut eng = engine();
        let proc = [AgentProc { pid: 7, agent: "codex".into(), tty: "tty1".into(), cwd: "/w".into() }];
        for (a, b) in [(100, 90), (100, 110), (120, 110)] {
            let mut two = vec![session("codex", "a", "working", a), session("codex", "b", "working", b)];
            close_ended_sessions(&mut two, &proc, 130);
            assert!(feed(&mut eng, two).is_empty());
        }
        assert!(eng.sessions.iter().all(|s| s.status == "working") && eng.inbox().is_empty());
    }

    #[test]
    fn dismissed_result_does_not_return_on_later_scans() {
        let mut eng = engine();
        let mut s = session("claude", "one", "working", 1);
        feed(&mut eng, vec![s.clone()]);
        s.status = "idle".into();
        feed(&mut eng, vec![s.clone()]);
        inbox::dismiss(&eng.db.0, eng.inbox()[0].id);
        assert!(feed(&mut eng, vec![s]).is_empty());
        assert!(feed(&mut eng, vec![]).is_empty());
        assert!(eng.inbox().is_empty());
        assert_eq!(eng.db.latest(1)[0].status, "done");
    }

    #[test]
    fn longest_wait_survives_new_log_entries() {
        let mut eng = engine();
        let mut first = session("codex", "a", "waiting", 5);
        let second = session("qwen", "b", "waiting", 10);
        feed(&mut eng, vec![first.clone(), second.clone()]);
        first.mtime = 20;
        feed(&mut eng, vec![first, second]);
        assert_eq!(eng.longest_waiting()[0].id, "codex:a");
        assert!(eng.inbox().is_empty());
    }

    #[test]
    fn request_arriving_mid_scan_survives_commit() {
        let mut eng = engine();
        let scan = vec![session("claude", "a", "working", 1)];
        let r = Request {
            agent: "claude".into(), session_id: "a".into(), cwd: "/w".into(),
            approval: crate::hooks::Approval {
                id: "one".into(), tool: "Read".into(), detail: "notes".into(),
                truncated: false, rule: None,
            },
        };
        assert_eq!(reconcile(&mut eng, None, vec![r.clone()], 10).0.len(), 1);
        assert_eq!(eng.sessions[0].status, "waiting");
        assert!(reconcile(&mut eng, Some(scan), vec![r], 11).0.is_empty());
        assert_eq!(eng.sessions[0].approvals[0].id, "one");
        reconcile(&mut eng, None, vec![], 12);
        assert!(eng.sessions[0].approvals.is_empty());
        assert_eq!(eng.sessions[0].status, "working");
        assert!(eng.inbox().is_empty());
    }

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
            session("codex", "silent", "working", 300),
            session("claude", "x", "idle", 1),
        ];
        c[2].path = "/elsewhere".into();
        close_ended_sessions(&mut c, &procs, 1000);
        let st: Vec<_> = c.iter().map(|c| c.status.as_str()).collect();
        assert_eq!(st, ["done", "idle", "working", "done", "ended", "idle"]);
    }
}
