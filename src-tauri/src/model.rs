use crate::hooks::Approval;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Todo {
    pub label: String,
    pub done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogLine {
    pub t: String,
    pub text: String,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalRef {
    pub app: String,
    pub window_id: String,
    pub tab_index: usize,
    pub tty: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub agent: String,
    pub model: String,
    pub project: String,
    pub path: String,
    pub task: String,
    pub status: String,
    pub todos: Vec<Todo>,
    pub step: String,
    pub elapsed: u64,
    pub tokens: u64,
    pub files: u64,
    pub started: String,
    pub pending_cmd: Option<String>,
    pub log: Vec<LogLine>,
    pub mtime: u64,
    #[serde(default)]
    pub terminal: Option<TerminalRef>,
    /// Claude permission requests waiting for an answer, oldest first.
    #[serde(default)]
    pub approvals: Vec<Approval>,
    /// Process id, when the agent reports it.
    #[serde(default)]
    pub pid: Option<u32>,
    /// Last sign of activity (epoch seconds).
    #[serde(default)]
    pub active_at: u64,
    /// Its window can be brought to the front.
    #[serde(default)]
    pub jump: bool,
    /// Working, but silent for longer than the limit in Settings.
    #[serde(default)]
    pub stuck: bool,
    #[serde(default)]
    pub quiet_for: u64,
    #[serde(skip)]
    pub edits: std::collections::HashMap<std::path::PathBuf, u64>,
    #[serde(skip)]
    pub process_open: bool,
    /// Some process of this agent runs in the folder, perhaps for another session.
    #[serde(skip)]
    pub process_near: bool,
    #[serde(skip)]
    pub hook_only: bool,
}

impl Session {
    /// A session known only by its id and folder, before any log is readable.
    pub fn new(agent: &str, sid: &str, cwd: &str) -> Self {
        Self {
            id: format!("{agent}:{sid}"),
            agent: agent.into(),
            model: agent.into(),
            project: crate::adapters::project_name(cwd),
            path: cwd.into(),
            task: "(no prompt yet)".into(),
            status: "idle".into(),
            todos: vec![],
            step: "Thinking".into(),
            elapsed: 0,
            tokens: 0,
            files: 0,
            started: String::new(),
            pending_cmd: None,
            log: vec![],
            mtime: crate::adapters::now_epoch(),
            terminal: None,
            approvals: vec![],
            pid: None,
            active_at: crate::adapters::now_epoch(),
            jump: false,
            stuck: false,
            quiet_for: 0,
            edits: Default::default(),
            process_open: false,
            process_near: false,
            hook_only: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub agent: String,
    pub project: String,
    pub task: String,
    pub elapsed: u64,
    pub tokens: u64,
    pub files: u64,
    pub status: String,
    pub when: String,
    pub result: String,
    pub model: String,
    pub transcript: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentsEnabled {
    pub claude: bool,
    pub codex: bool,
    pub gemini: bool,
    pub qwen: bool,
}

impl Default for AgentsEnabled {
    fn default() -> Self {
        Self { claude: true, codex: true, gemini: true, qwen: true }
    }
}

/// Which menu bar icons are hidden and shown together.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub name: String,
    pub hidden: Vec<String>,
    pub visible: Vec<String>,
}

// Missing fields take their default, so settings survive an update.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub launch: bool,
    pub menubar: String,
    pub poll: u64,
    pub paused: bool,
    pub notify_done: bool,
    pub notify_input: bool,
    pub notify_error: bool,
    pub notify_conflict: bool,
    pub sound: bool,
    pub approvals: bool,
    /// Other apps' icons are grouped behind the ‹ button.
    pub menubar_group: bool,
    /// Icons that bring the group out when their text changes.
    pub watched: Vec<String>,
    pub profiles: Vec<Profile>,
    pub notify_stuck: bool,
    pub stuck_minutes: u64,
    pub shortcuts: bool,
    /// Use the "Always allow" rules.
    pub rules: bool,
    pub agents: AgentsEnabled,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            launch: true,
            menubar: "status".into(),
            poll: 2,
            paused: false,
            notify_done: true,
            notify_input: true,
            notify_error: true,
            notify_conflict: true,
            sound: false,
            approvals: true,
            menubar_group: false,
            watched: vec![],
            profiles: vec![],
            notify_stuck: true,
            stuck_minutes: 10,
            shortcuts: true,
            rules: true,
            agents: AgentsEnabled::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatePayload {
    pub inbox: Vec<crate::inbox::Item>,
    pub sessions: Vec<Session>,
    pub history_count: usize,
    pub waiting: usize,
}

pub fn agent_name(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex CLI",
        "gemini" => "Gemini CLI",
        "qwen" => "Qwen Code",
        _ => "Agent",
    }
}

pub fn fmt_dur(sec: u64) -> String {
    if sec < 60 {
        return format!("{}s", sec);
    }
    let m = sec / 60;
    let s = sec % 60;
    if m < 60 {
        format!("{}m {:02}s", m, s)
    } else {
        format!("{}h {:02}m", m / 60, m % 60)
    }
}
