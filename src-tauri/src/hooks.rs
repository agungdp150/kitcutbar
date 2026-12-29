//! Approvals through the `PermissionRequest` hook of Claude Code and Qwen Code.
//!
//! Claude runs `kitcutbar --permission-hook`, which forwards the request over a private
//! Unix socket and waits. The terminal prompt stays usable meanwhile. Claude leaves the
//! hook running when the prompt is answered there, so [`Watch`] looks for that and drops
//! the request.
//! Qwen runs the hook *before* it shows its own prompt, so there the terminal has nothing
//! to answer while we wait. Its requests are handed back as soon as the user looks at that
//! terminal, or after [`QWEN_WAIT`].
//! Every failure path prints nothing, which leaves the decision to the terminal prompt.

use crate::{jump, rules};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const HOOK_FLAG: &str = "--permission-hook";
const MAX_REQUEST: u64 = 4 * 1024 * 1024;
const MAX_DETAIL: usize = 20_000;
const CHECK_EVERY: Duration = Duration::from_millis(400);
/// Must stay below the timeout in Qwen's settings (120 s).
const QWEN_WAIT: Duration = Duration::from_secs(100);
/// Asking Terminal which tab is in front takes a moment.
const LOOK_EVERY: Duration = Duration::from_millis(1200);

/// What to do with a request before anyone is asked.
#[derive(Clone, Copy, PartialEq)]
pub enum Gate {
    /// Leave it to the terminal.
    Ignore,
    Ask,
    Allow,
}

/// One pending permission request, as shown in the panel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Approval {
    pub id: String,
    pub tool: String,
    pub detail: String,
    /// The detail was cut, so it must not be approved from the panel.
    pub truncated: bool,
    // Escaping hidden characters makes the text safe to display, but it still needs review.
    #[serde(skip)]
    pub escaped: bool,
    /// The command an "Always allow" rule would cover, if one is possible.
    #[serde(default)]
    pub rule: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub agent: String,
    pub session_id: String,
    pub pid: Option<u32>,
    pub cwd: String,
    pub approval: Approval,
}

struct Entry {
    request: Request,
    stream: UnixStream,
    watch: Arc<Mutex<Watch>>,
}

#[derive(Default)]
struct Pending {
    next: u64,
    // ordered, so the oldest request comes first
    entries: BTreeMap<u64, Entry>,
}

#[derive(Clone, Default)]
pub struct Broker {
    pending: Arc<Mutex<Pending>>,
}

fn socket_path() -> Option<PathBuf> {
    // Short on purpose: macOS limits socket paths to 104 bytes.
    Some(dirs::home_dir()?.join(".kitcutbar/approvals.sock"))
}

impl Broker {
    /// Listen for hook processes. `gate` judges each request (agent, raw JSON); `changed`
    /// runs whenever a request arrives or goes away.
    pub fn start(
        &self,
        gate: impl Fn(&str, &Value) -> Gate + Send + Sync + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<()> {
        let path = socket_path().ok_or(std::io::ErrorKind::NotFound)?;
        self.listen(&path, gate, changed)
    }

    fn listen(
        &self,
        path: &Path,
        gate: impl Fn(&str, &Value) -> Gate + Send + Sync + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<()> {
        let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(dir)?;
        // Only this user may reach the socket.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        // Single-instance is enforced by the app, so a leftover socket is stale.
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;

        let broker = self.clone();
        let gate = Arc::new(gate);
        let changed = Arc::new(changed);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (broker, gate, changed) = (broker.clone(), gate.clone(), changed.clone());
                std::thread::spawn(move || {
                    let _ = broker.serve(stream, &*gate, &*changed);
                });
            }
        });
        Ok(())
    }

    fn serve(&self, mut stream: UnixStream, gate: &dyn Fn(&str, &Value) -> Gate, changed: &dyn Fn()) -> std::io::Result<()> {
        let since = Instant::now();
        let mut reader = BufReader::new(stream.try_clone()?.take(MAX_REQUEST));
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Ok(raw) = serde_json::from_str::<Value>(&line) else { return Ok(()) };
        let Some(mut request) = parse(&raw) else { return Ok(()) };
        match gate(&request.agent, &raw) {
            Gate::Ignore => return Ok(()),
            Gate::Allow => return stream.write_all(b"allow\n"),
            Gate::Ask => {}
        }
        let qwen = request.agent == "qwen";
        // Where Qwen would show its own prompt; none for scripts.
        let place = raw["agent_pid"].as_u64().filter(|_| qwen).and_then(|p| jump::place(p as u32));
        let looking = || place.as_ref().is_some_and(|p| p.in_front());
        // Nothing to show or announce: the user is about to see Qwen's own prompt.
        if looking() {
            return Ok(());
        }
        let mut looked = Instant::now();
        let watch = Watch::new(raw, dirs::home_dir().unwrap_or_default());
        let watch = Arc::new(Mutex::new(watch));
        let key = {
            let mut p = self.pending.lock().unwrap();
            p.next += 1;
            let key = p.next;
            // Unique across restarts, so an old panel click can never match a new request.
            request.approval.id = format!("{}-{}", std::process::id(), key);
            p.entries.insert(key, Entry {
                request,
                stream: stream.try_clone()?,
                watch: watch.clone(),
            });
            key
        };
        changed();
        // The hook sends nothing more, so a completed read means it exited or was killed.
        let mut rest = stream;
        let watching = rest.set_read_timeout(Some(CHECK_EVERY)).is_ok();
        while watching && rest.read(&mut [0u8; 1]).is_err_and(|e| {
            matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
        }) {
            let over = if qwen {
                since.elapsed() > QWEN_WAIT
                    || looked.elapsed() > LOOK_EVERY && {
                        let here = looking();
                        looked = Instant::now();
                        here
                    }
            } else {
                watch.lock().unwrap().answered()
            };
            if over {
                let _ = rest.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
        self.pending.lock().unwrap().entries.remove(&key);
        changed();
        Ok(())
    }

    pub fn list(&self) -> Vec<Request> {
        let p = self.pending.lock().unwrap();
        p.entries.values().map(|e| e.request.clone()).collect()
    }

    pub fn answer(&self, id: &str, approve: bool) -> Result<(), String> {
        const GONE: &str = "This request was already answered in the terminal.";
        let mut entry = {
            let mut p = self.pending.lock().unwrap();
            let (&key, entry) = p
                .entries
                .iter()
                .find(|(_, e)| e.request.approval.id == id)
                .ok_or(GONE)?;
            if approve && entry.request.approval.truncated {
                return Err("Too long to show in full — review it in the terminal.".into());
            }
            p.entries.remove(&key).ok_or(GONE)?
        };
        // Don't report a decision the terminal has already made.
        if entry.request.agent != "qwen" && entry.watch.lock().unwrap().answered() {
            let _ = entry.stream.shutdown(std::net::Shutdown::Both);
            return Err(GONE.into());
        }
        let word = if approve { "allow\n" } else { "deny\n" };
        entry.stream.write_all(word.as_bytes()).map_err(|_| GONE.to_string())
    }

    /// Approve a request; returns the folder and command for a rule that covers it next time.
    pub fn answer_always(&self, id: &str) -> Result<(String, String), String> {
        let request = self.list().into_iter().find(|r| r.approval.id == id);
        let rule = request.and_then(|r| Some((r.cwd, r.approval.rule?)));
        let rule = rule.ok_or("This request can only be approved once")?;
        self.answer(id, true)?;
        Ok(rule)
    }

    /// Hand every pending request back to its terminal prompt.
    pub fn release_all(&self) {
        // Each connection's own thread then sees EOF and removes its entry.
        for e in self.pending.lock().unwrap().entries.values() {
            let _ = e.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Tells whether a request was answered in the terminal, from what Claude records:
/// a `call-started` line for the same call, or the session no longer being "waiting".
/// Neither is a documented format; if they change, a card merely stays until its hook ends.
struct Watch {
    request: Value,
    home: PathBuf,
    since_ms: u64,
    read_to: u64,
}

impl Watch {
    fn new(request: Value, home: PathBuf) -> Self {
        let mut w = Self { request, home, since_ms: 0, read_to: 0 };
        w.read_to = std::fs::metadata(w.text("transcript_path")).map_or(0, |m| m.len());
        w.since_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        w
    }

    fn text(&self, key: &str) -> &str {
        self.request.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn answered(&mut self) -> bool {
        self.call_started() || self.stopped_waiting()
    }

    fn call_started(&mut self) -> bool {
        let Ok(mut f) = std::fs::File::open(self.text("transcript_path")) else { return false };
        let mut new = Vec::new();
        if f.seek(SeekFrom::Start(self.read_to)).is_err() || f.read_to_end(&mut new).is_err() {
            return false;
        }
        // Leave a half-written last line for the next check.
        let whole = new.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        self.read_to += whole as u64;
        String::from_utf8_lossy(&new[..whole])
            .lines()
            .filter(|l| l.contains("call-started"))
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|v| {
                v["type"] == "call-started"
                    && v["name"] == self.request["tool_name"]
                    && v["input"] == self.request["tool_input"]
            })
    }

    fn stopped_waiting(&self) -> bool {
        let dirs = std::fs::read_dir(&self.home).into_iter().flatten().flatten();
        dirs.filter(|d| d.file_name().to_string_lossy().starts_with(".claude"))
            .filter_map(|d| std::fs::read_dir(d.path().join("sessions")).ok())
            .flatten()
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
            .filter_map(|f| serde_json::from_slice::<Value>(&std::fs::read(f.path()).ok()?).ok())
            .any(|v| {
                v["sessionId"] == self.request["session_id"]
                    && v["status"].as_str().is_some_and(|s| s != "waiting")
                    // An older timestamp is the state from before this prompt opened.
                    && v["statusUpdatedAt"].as_u64().is_some_and(|t| t > self.since_ms)
            })
    }
}

fn parse(v: &Value) -> Option<Request> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    if text("hook_event_name")? != "PermissionRequest" {
        return None;
    }
    let tool = text("tool_name")?;
    // These ask the user something; a plain "allow" is not an answer.
    if matches!(tool.as_str(), "AskUserQuestion" | "ExitPlanMode" | "ask_user_question" | "exit_plan_mode") {
        return None;
    }
    let input = v.get("tool_input").unwrap_or(&Value::Null);
    let escaped = input_has_hidden_chars(input) || tool.chars().any(hidden);
    let (detail, truncated) = describe(&tool, input);
    let cwd = text("cwd").unwrap_or_default();
    let rule = rules::eligible(&tool, input, &cwd);
    let agent = if v["agent"] == "qwen" { "qwen" } else { "claude" };
    Some(Request {
        agent: agent.into(),
        session_id: text("session_id")?,
        pid: v["agent_pid"].as_u64().and_then(|p| p.try_into().ok()),
        cwd,
        approval: Approval { id: String::new(), tool: visible(tool_label(&tool)), detail, truncated, escaped, rule },
    })
}

/// Qwen's tool ids under the names people know from Claude.
fn tool_label(tool: &str) -> &str {
    match tool {
        "run_shell_command" => "Bash",
        "edit" => "Edit",
        "write_file" => "Write",
        "web_fetch" => "WebFetch",
        t => t,
    }
}

/// What the user is approving. Known tools read naturally; any extra input fields are
/// always listed, so nothing that changes the action is hidden.
fn describe(tool: &str, input: &Value) -> (String, bool) {
    let mut rest = input.as_object().cloned().unwrap_or_default();
    let mut take = |k: &str| match rest.get(k) {
        Some(Value::String(_)) => rest.remove(k).and_then(|v| v.as_str().map(str::to_string)),
        _ => None,
    };
    let mut parts = Vec::new();
    match tool_label(tool) {
        "Bash" => {
            parts.extend(take("command"));
            parts.extend(take("description").map(|d| format!("# {d}")));
        }
        "Edit" | "Write" => {
            parts.extend(take("file_path"));
            parts.extend(take("old_string").map(|s| prefix_lines("- ", &s)));
            parts.extend(take("new_string").map(|s| prefix_lines("+ ", &s)));
            parts.extend(take("content").map(|s| prefix_lines("+ ", &s)));
        }
        _ => {}
    }
    if !rest.is_empty() {
        parts.push(serde_json::to_string_pretty(&rest).unwrap_or_default());
    } else if parts.is_empty() && !input.is_null() {
        parts.push(input.to_string());
    }
    let full = visible(&parts.join("\n"));
    match full.char_indices().nth(MAX_DETAIL) {
        Some((cut, _)) => (full[..cut].to_string(), true),
        None => (full, false),
    }
}

fn prefix_lines(prefix: &str, s: &str) -> String {
    s.split('\n').map(|l| format!("{prefix}{l}")).collect::<Vec<_>>().join("\n")
}

fn input_has_hidden_chars(input: &Value) -> bool {
    match input {
        Value::String(s) => s.chars().any(hidden),
        Value::Array(a) => a.iter().any(input_has_hidden_chars),
        Value::Object(o) => o.iter().any(|(k, v)| k.chars().any(hidden) || input_has_hidden_chars(v)),
        _ => false,
    }
}

pub fn hidden(c: char) -> bool {
    (c.is_control() && c != '\n')
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}')
}

/// Escape characters that could make a command look different from what will run.
fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if hidden(c) && c != '\t' {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Entry point of `kitcutbar --permission-hook`.
pub fn run_hook() {
    let mut input = String::new();
    if std::io::stdin().take(MAX_REQUEST).read_to_string(&mut input).is_err() {
        return;
    }
    if let Ok(mut v @ Value::Object(_)) = serde_json::from_str(&input) {
        if std::env::args().nth(2).as_deref() == Some("qwen") {
            v["agent"] = "qwen".into();
        }
        v["agent_pid"] = std::os::unix::process::parent_id().into();
        input = v.to_string();
    }
    if let Some(out) = socket_path().and_then(|p| ask(&p, &input)) {
        println!("{out}");
    }
}

fn ask(socket: &Path, input: &str) -> Option<String> {
    // Re-serialised so the request is exactly one line.
    let request: Value = serde_json::from_str(input).ok()?;
    let mut stream = UnixStream::connect(socket).ok()?;
    writeln!(stream, "{request}").ok()?;
    // If Claude is killed outright nobody stops this process, so watch the parent too.
    let parent = std::os::unix::process::parent_id();
    stream.set_read_timeout(Some(CHECK_EVERY)).ok()?;
    let mut reader = BufReader::new(stream);
    let mut answer = String::new();
    while let Err(e) = reader.read_line(&mut answer) {
        let waiting = matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
        if !waiting || std::os::unix::process::parent_id() != parent {
            return None;
        }
    }
    let decision = match answer.trim_end() {
        "allow" => json!({ "behavior": "allow" }),
        "deny" => json!({ "behavior": "deny", "message": "The user denied this from KitCutBar." }),
        _ => return None,
    };
    let out = json!({
        "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision }
    });
    Some(out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tool: &str, input: Value) -> Value {
        json!({ "hook_event_name": "PermissionRequest", "session_id": "s1", "cwd": "/w",
                "tool_name": tool, "tool_input": input })
    }

    fn serve(name: &str, accepting: bool) -> (Broker, PathBuf) {
        let path = std::env::temp_dir().join(format!("kcb-{}-{name}/a.sock", std::process::id()));
        let broker = Broker::default();
        broker.listen(&path, move |_, _| if accepting { Gate::Ask } else { Gate::Ignore }, || {}).unwrap();
        (broker, path)
    }

    fn wait_for(broker: &Broker, n: usize) -> Vec<Request> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            let l = broker.list();
            if l.len() == n {
                return l;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("expected {n} pending, got {}", broker.list().len());
    }

    fn ask_in_thread(path: &Path, cmd: &str) -> std::thread::JoinHandle<Option<String>> {
        let (path, input) = (path.to_path_buf(), request("Bash", json!({ "command": cmd })).to_string());
        std::thread::spawn(move || ask(&path, &input))
    }

    #[test]
    fn a_rule_answers_without_asking() {
        let path = std::env::temp_dir().join(format!("kcb-{}-rule/a.sock", std::process::id()));
        let broker = Broker::default();
        broker.listen(&path, |_, r| if r["tool_input"]["command"] == "cargo test" { Gate::Allow } else { Gate::Ask }, || {}).unwrap();
        assert!(ask_in_thread(&path, "cargo test").join().unwrap().unwrap().contains("allow"));
        assert!(broker.list().is_empty());
        let other = ask_in_thread(&path, "rm -rf x");
        let l = wait_for(&broker, 1);
        assert_eq!(l[0].approval.rule, None);
        assert!(broker.answer_always(&l[0].approval.id).is_err(), "risky commands are only approved once");
        assert_eq!(broker.list().len(), 1, "and stay unanswered");
        broker.answer(&l[0].approval.id, false).unwrap();
        assert!(other.join().unwrap().unwrap().contains("deny"));
    }

    #[test]
    fn qwen_requests_read_like_claude_ones() {
        let mut v = request("run_shell_command", json!({ "command": "ls", "is_background": true }));
        v["agent"] = "qwen".into();
        let r = parse(&v).unwrap();
        assert_eq!((r.agent.as_str(), r.approval.tool.as_str()), ("qwen", "Bash"));
        assert!(r.approval.detail.starts_with("ls") && r.approval.detail.contains("is_background"));
        assert_eq!(parse(&request("Bash", json!({ "command": "ls" }))).unwrap().agent, "claude");
    }

    #[test]
    fn answers_reach_the_right_request() {
        let (broker, path) = serve("right", true);
        let a = ask_in_thread(&path, "one");
        wait_for(&broker, 1);
        let b = ask_in_thread(&path, "two");
        let l = wait_for(&broker, 2);
        assert_eq!(l[0].approval.detail, "one");
        broker.answer(&l[1].approval.id, true).unwrap();
        assert!(b.join().unwrap().unwrap().contains(r#""behavior":"allow""#));
        broker.answer(&l[0].approval.id, false).unwrap();
        assert!(a.join().unwrap().unwrap().contains(r#""behavior":"deny""#));
        assert!(broker.answer(&l[0].approval.id, true).is_err());
    }

    #[test]
    fn stale_answer_leaves_the_new_request_pending() {
        let (broker, path) = serve("stale", true);
        let a = ask_in_thread(&path, "one");
        let old = wait_for(&broker, 1)[0].approval.id.clone();
        broker.answer(&old, false).unwrap();
        assert!(a.join().unwrap().unwrap().contains("deny"));
        let b = ask_in_thread(&path, "two");
        let new = wait_for(&broker, 1)[0].approval.id.clone();
        assert!(broker.answer(&old, true).is_err());
        assert_eq!(broker.list()[0].approval.id, new);
        broker.answer(&new, false).unwrap();
        assert!(b.join().unwrap().unwrap().contains("deny"));
    }

    #[test]
    fn request_disappears_when_the_hook_dies() {
        let (broker, path) = serve("dies", true);
        let mut s = UnixStream::connect(&path).unwrap();
        writeln!(s, "{}", request("Bash", json!({ "command": "ls" }))).unwrap();
        let id = wait_for(&broker, 1)[0].approval.id.clone();
        drop(s);
        wait_for(&broker, 0);
        assert!(broker.answer(&id, true).is_err());
    }

    #[test]
    fn undecided_requests_fall_back_to_the_terminal() {
        let (broker, path) = serve("release", true);
        let a = ask_in_thread(&path, "ls");
        wait_for(&broker, 1);
        broker.release_all();
        assert_eq!(a.join().unwrap(), None);

        let (_off, path) = serve("off", false);
        assert_eq!(ask_in_thread(&path, "ls").join().unwrap(), None);
        assert_eq!(ask(Path::new("/nonexistent/kcb.sock"), "{}"), None);
    }

    #[test]
    fn answers_in_the_terminal_are_noticed() {
        let home = std::env::temp_dir().join(format!("kcb-{}-watch", std::process::id()));
        let sessions = home.join(".claude-x/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let log = home.join("t.jsonl");
        let started = |cmd: &str| {
            json!({ "type": "call-started", "name": "Bash", "input": { "command": cmd } }).to_string()
        };
        std::fs::write(&log, started("ls") + "\n").unwrap();
        let status = |s: &str, at: u64| {
            let v = json!({ "sessionId": "s1", "status": s, "statusUpdatedAt": at });
            std::fs::write(sessions.join("1.json"), v.to_string()).unwrap();
        };
        let append = |s: &str| {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            f.write_all(s.as_bytes()).unwrap();
        };
        let mut req = request("Bash", json!({ "command": "ls" }));
        req["transcript_path"] = json!(log);
        status("busy", 1);
        let mut w = Watch::new(req, home.clone());
        assert!(!w.answered(), "an earlier identical call and an old status don't count");
        status("waiting", w.since_ms + 5);
        append(&(started("other") + "\n"));
        assert!(!w.answered(), "another call doesn't count");
        let line = started("ls");
        append(&line[..20]);
        assert!(!w.answered());
        append(&(line[20..].to_string() + "\n"));
        assert!(w.answered());
        assert!(!w.answered());
        status("busy", w.since_ms + 10);
        assert!(w.answered());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn socket_is_private() {
        let (_b, path) = serve("private", true);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(path.parent().unwrap()), mode(&path)), (0o700, 0o600));
    }

    #[test]
    fn questions_are_left_to_the_terminal() {
        assert!(parse(&request("AskUserQuestion", json!({}))).is_none());
        assert!(parse(&request("ExitPlanMode", json!({}))).is_none());
    }

    #[test]
    fn detail_hides_nothing() {
        let (d, cut) = describe("Bash", &json!({ "command": "ls", "description": "List",
            "dangerouslyDisableSandbox": true }));
        assert!(d.starts_with("ls\n# List\n") && d.contains("dangerouslyDisableSandbox") && !cut);
        let (d, _) = describe("Edit", &json!({ "file_path": "/a", "old_string": "x", "new_string": "y\nz" }));
        assert_eq!(d, "/a\n- x\n+ y\n+ z");
        let (d, _) = describe("Bash", &json!({ "command": "echo \u{202e}hi\r\u{1b}[2K" }));
        assert_eq!(d, "echo \\u{202e}hi\\u{d}\\u{1b}[2K");
    }

    #[test]
    fn long_detail_cannot_be_approved() {
        let (broker, path) = serve("long", true);
        let a = ask_in_thread(&path, &"é".repeat(MAX_DETAIL + 1));
        let r = wait_for(&broker, 1).remove(0).approval;
        assert!(r.truncated);
        assert!(broker.answer(&r.id, true).is_err());
        broker.answer(&r.id, false).unwrap();
        assert!(a.join().unwrap().is_some());
    }

    /// Manual end-to-end check: answers one real Claude request on the real socket.
    /// KCB_ANSWER=allow|deny cargo test live_answer -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_answer() {
        let approve = std::env::var("KCB_ANSWER").unwrap() == "allow";
        let broker = Broker::default();
        broker.start(|_, _| Gate::Ask, || {}).unwrap();
        for _ in 0..600 {
            if let Some(r) = broker.list().first() {
                println!("{r:?}");
                broker.answer(&r.approval.id, approve).unwrap();
                std::thread::sleep(Duration::from_millis(500));
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no request");
    }
}
