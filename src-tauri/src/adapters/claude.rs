use super::*;
use crate::model::{LogLine, Session, Todo};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const RECENT: u64 = 6 * 3600;

pub fn scan() -> Vec<Session> {
    let Some(home) = dirs::home_dir() else { return vec![] };
    let projects = profile_subdirs(&home, ".claude", "projects");
    match status_files(&home) {
        Some(files) => {
            let started = process_starts(&files);
            files
                .iter()
                .filter(|v| is_running(v, &started))
                .filter_map(|v| live_session(v, &projects, now_epoch() * 1000))
                .collect()
        }
        // Claude versions without status files: all we have is recently written logs.
        None => projects
            .iter()
            .flat_map(|d| recent_files(d, "jsonl", RECENT))
            // A subagent's log carries its parent's session id.
            .filter(|f| !f.components().any(|c| c.as_os_str() == "subagents"))
            .filter_map(|f| parse_transcript(&f, "claude"))
            .filter(|s| now_epoch().saturating_sub(s.mtime) <= 120)
            .collect(),
    }
}

fn transcript(projects: &[PathBuf], sid: &str) -> Option<PathBuf> {
    let file = format!("{sid}.jsonl");
    projects
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .map(|d| d.path().join(&file))
        .find(|p| p.is_file())
}

/// Claude keeps `<profile>/sessions/<pid>.json` for each running session.
/// None if no profile has that folder.
fn status_files(home: &Path) -> Option<Vec<Value>> {
    let dirs: Vec<_> = std::fs::read_dir(home)
        .ok()?
        .flatten()
        .filter(|d| d.file_name().to_string_lossy().starts_with(".claude"))
        .filter_map(|d| std::fs::read_dir(d.path().join("sessions")).ok())
        .collect();
    if dirs.is_empty() {
        return None;
    }
    let mut seen = BTreeSet::new(); // profiles can share one folder through symlinks
    Some(
        dirs.into_iter()
            .flatten()
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
            .filter_map(|f| serde_json::from_slice::<Value>(&std::fs::read(f.path()).ok()?).ok())
            .filter(|v| v["pid"].as_u64().is_some_and(|p| seen.insert(p)))
            .collect(),
    )
}

/// pid -> start time, in the format Claude stores as `procStart`.
fn process_starts(files: &[Value]) -> HashMap<u64, String> {
    let pids: Vec<String> = files.iter().filter_map(|v| v["pid"].as_u64()).map(|p| p.to_string()).collect();
    if pids.is_empty() {
        return HashMap::new();
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "pid=,lstart=", "-p", &pids.join(",")])
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .output();
    parse_starts(&out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default())
}

fn parse_starts(ps: &str) -> HashMap<u64, String> {
    ps.lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            Some((words.next()?.parse().ok()?, words.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

/// A file can outlive its process, and the pid can be reused: compare the start time too.
fn is_running(v: &Value, started: &HashMap<u64, String>) -> bool {
    let Some(actual) = v["pid"].as_u64().and_then(|p| started.get(&p)) else { return false };
    match v["procStart"].as_str() {
        Some(s) => s.split_whitespace().eq(actual.split_whitespace()),
        None => true,
    }
}

fn live_session(v: &Value, projects: &[PathBuf], now_ms: u64) -> Option<Session> {
    let sid = v["sessionId"].as_str()?;
    let cwd = v["cwd"].as_str().unwrap_or_default();
    let updated = v["statusUpdatedAt"].as_u64().or(v["startedAt"].as_u64()).unwrap_or(now_ms);
    let mut s = transcript(projects, sid)
        .and_then(|p| parse_transcript(&p, "claude"))
        .unwrap_or_else(|| Session::new("claude", sid, cwd));
    s.id = format!("claude:{sid}");
    if !cwd.is_empty() {
        s.path = cwd.to_string();
        s.project = project_name(cwd);
    }
    s.pid = v["pid"].as_u64().map(|p| p as u32);
    // Before mtime becomes the time of the last status change.
    s.active_at = s.mtime.max(updated / 1000);
    s.mtime = updated / 1000;
    s.status = match v["status"].as_str() {
        Some("idle") => "idle",
        Some("waiting") => "waiting",
        Some(_) => "working",
        None => &s.status,
    }
    .to_string();
    // Length of the current turn, or of the last one when idle.
    if let Some(prompted) = v["promptedAt"].as_u64() {
        let end = if s.status == "idle" { updated } else { now_ms };
        s.elapsed = end.saturating_sub(prompted) / 1000;
    }
    // "derived" names are just the folder name plus a suffix.
    if let (Some(name), Some(source)) = (v["name"].as_str(), v["nameSource"].as_str()) {
        if source != "derived" && !name.trim().is_empty() {
            s.task = short(name, 140);
        }
    }
    Some(s)
}

fn message_text(m: &Value) -> Option<String> {
    match m.get("content") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(arr)) => {
            let texts: Vec<String> = arr
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()).map(String::from))
                .collect();
            if texts.is_empty() {
                None
            } else {
                Some(texts.join(" "))
            }
        }
        _ => None,
    }
}

fn push_log(log: &mut Vec<LogLine>, ts: &str, text: &str, kind: &str) {
    log.push(LogLine { t: clock(ts), text: text.to_string(), kind: kind.to_string() });
    if log.len() > 25 {
        log.drain(0..log.len() - 25);
    }
}

fn handle_tool(
    block: &Value,
    todos: &mut Vec<Todo>,
    files: &mut BTreeSet<String>,
    edits: &mut Edits,
    cwd: &str,
    step: &mut String,
    log: &mut Vec<LogLine>,
    ts: &str,
) {
    let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let empty = Value::Null;
    let input = block.get("input").unwrap_or(&empty);
    match name {
        "TodoWrite" => {
            if let Some(arr) = input.get("todos").and_then(|t| t.as_array()) {
                *todos = arr
                    .iter()
                    .map(|t| Todo {
                        label: t
                            .get("content")
                            .or_else(|| t.get("label"))
                            .and_then(|l| l.as_str())
                            .unwrap_or("task")
                            .to_string(),
                        done: t.get("status").and_then(|s| s.as_str()) == Some("completed"),
                    })
                    .collect();
                push_log(log, ts, "✓ Updated task list", "ok");
            }
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            if let Some(fp) = input.get("file_path").and_then(|f| f.as_str()) {
                files.insert(fp.to_string());
                record_edit(edits, cwd, fp, epoch(ts));
                *step = format!("Editing {}", short_path(fp));
                push_log(log, ts, &format!("✎ Edit {}", short_path(fp)), "edit");
            }
        }
        "Read" => {
            if let Some(fp) = input.get("file_path").and_then(|f| f.as_str()) {
                *step = format!("Reading {}", short_path(fp));
                push_log(log, ts, &format!("▸ Read {}", short_path(fp)), "read");
            }
        }
        "Bash" => {
            let cmd = input.get("command").and_then(|c| c.as_str()).unwrap_or("");
            *step = format!("Running {}", short(cmd, 60));
            push_log(log, ts, &format!("⚙ Run {}", short(cmd, 60)), "run");
        }
        "Task" | "Agent" => {
            *step = "Delegating to a subagent".into();
            push_log(log, ts, "▸ Delegating to a subagent", "run");
        }
        "WebSearch" | "WebFetch" => {
            *step = "Researching the web".into();
            push_log(log, ts, "▸ Researching the web", "read");
        }
        _ => {
            *step = format!("Using {}", name);
            push_log(log, ts, &format!("⚙ {}", name), "run");
        }
    }
}

/// What Qwen is asking, when a tool call waits for the user and not for a tool.
fn question(name: &str, args: &Value) -> Option<String> {
    let text = match name {
        "ask_user_question" => {
            let asked = args["questions"].as_array()?.iter().filter_map(|q| q["question"].as_str());
            asked.collect::<Vec<_>>().join("\n")
        }
        "exit_plan_mode" => format!("Plan ready for your approval\n{}", args["plan"].as_str().unwrap_or_default()),
        _ => return None,
    };
    Some(short(&text, 600))
}

/// Qwen keeps Claude's envelope but Gemini's message parts. Rewrite them as Claude blocks;
/// a reply that calls no tool is the end of the turn.
fn from_parts(m: &Value) -> Option<Value> {
    let parts = m.get("parts")?.as_array()?;
    let mut ask = None;
    let blocks: Vec<Value> = parts
        .iter()
        .filter(|p| p["thought"].as_bool() != Some(true))
        .filter_map(|p| {
            if let Some(call) = p.get("functionCall") {
                // Tools found by search are called through a wrapper.
                let inner = &call["args"];
                let call = if call["name"] == "tool_call" && inner["name"].is_string() {
                    json!({ "name": inner["name"], "args": inner["arguments"] })
                } else {
                    call.clone()
                };
                ask = ask.take().or_else(|| question(call["name"].as_str()?, &call["args"]));
                let name = match call["name"].as_str()? {
                    "edit" => "Edit",
                    "write_file" => "Write",
                    "read_file" => "Read",
                    "run_shell_command" => "Bash",
                    "todo_write" => "TodoWrite",
                    "task" | "agent" => "Agent",
                    "web_fetch" | "web_search" => "WebFetch",
                    other => other,
                };
                return Some(json!({ "type": "tool_use", "name": name, "input": call["args"] }));
            }
            p["text"].as_str().map(|t| json!({ "type": "text", "text": t }))
        })
        .collect();
    let calls = blocks.iter().any(|b| b["type"] == "tool_use");
    let says = blocks.iter().any(|b| b["text"].as_str().is_some_and(|t| !t.trim().is_empty()));
    let stop = if says && !calls { "end_turn" } else { "tool_use" };
    Some(json!({ "content": blocks, "stop_reason": stop, "ask": ask }))
}

/// Did the last turn of a session end normally? For one whose process is already gone.
pub fn turn_ended(id: &str) -> bool {
    let (Some(home), Some(sid)) = (dirs::home_dir(), id.strip_prefix("claude:")) else { return false };
    transcript(&profile_subdirs(&home, ".claude", "projects"), sid)
        .and_then(|p| parse_transcript(&p, "claude"))
        .is_some_and(|s| s.status == "idle")
}

/// Shared parser for Claude-style JSONL transcripts (Claude Code and Qwen Code).
pub fn parse_transcript(path: &Path, agent: &str) -> Option<Session> {
    let lines = tail_lines(path, 512 * 1024);
    let mut first_ts = String::new();
    let mut last_ts = String::new();
    let mut turn_ts = String::new();
    let mut cwd = String::new();
    let mut model = String::new();
    let mut task = String::new();
    let mut tokens: u64 = 0;
    let mut edits = Edits::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut todos: Vec<Todo> = vec![];
    let mut step = String::from("Thinking");
    let mut log: Vec<LogLine> = vec![];
    let mut session_id = String::new();
    let mut last_kind = String::from("other");
    let mut asking = None;

    for line in &lines {
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let mut v = v;
        if let Some(m) = from_parts(&v["message"]) {
            let old = &v["message"];
            let mut m = m;
            m["model"] = if v["model"].is_string() { v["model"].clone() } else { old["model"].clone() };
            let used = &v["usageMetadata"];
            // Like Claude's count, without what was read from the cache.
            let fresh = used["promptTokenCount"].as_u64().unwrap_or(0)
                .saturating_sub(used["cachedContentTokenCount"].as_u64().unwrap_or(0));
            m["usage"] = json!({ "input_tokens": fresh, "output_tokens": used["candidatesTokenCount"] });
            v["message"] = m;
        }
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let ts = v.get("timestamp").and_then(|t| t.as_str()).unwrap_or("");
        if !ts.is_empty() {
            if first_ts.is_empty() {
                first_ts = ts.to_string();
            }
            last_ts = ts.to_string();
        }
        if cwd.is_empty() {
            if let Some(c) = v.get("cwd").and_then(|c| c.as_str()) {
                cwd = c.to_string();
            }
        }
        if session_id.is_empty() {
            if let Some(s) = v.get("sessionId").and_then(|s| s.as_str()) {
                session_id = s.to_string();
            }
        }
        match ty {
            "user" => {
                if let Some(text) = message_text(&v["message"]) {
                    if task.is_empty() && !text.starts_with('<') && !text.starts_with("[Request") {
                        task = short(&text, 140);
                    }
                    last_kind = "user".into();
                    // A finished background task wakes the agent up, but it is still the same turn.
                    if v["subtype"] != "notification" {
                        turn_ts = ts.to_string();
                    }
                }
            }
            "assistant" => {
                if let Some(m) = v.get("message") {
                    if let Some(mm) = m.get("model").and_then(|x| x.as_str()) {
                        model = mm.to_string();
                    }
                    let stop = m.get("stop_reason").and_then(|s| s.as_str()).unwrap_or("");
                    last_kind = if stop == "end_turn" { "assistant_end".into() } else { "assistant_tool".into() };
                    asking = m["ask"].as_str().map(String::from);
                    if asking.is_some() {
                        last_kind = "assistant_ask".into();
                    }
                    if let Some(u) = m.get("usage") {
                        tokens += u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0)
                            + u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    }
                    if let Some(content) = m.get("content").and_then(|c| c.as_array()) {
                        for block in content {
                            match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                                        if !t.trim().is_empty() {
                                            step = short(t, 90);
                                            push_log(&mut log, ts, &short(t, 90), "read");
                                        }
                                    }
                                }
                                "tool_use" => {
                                    let dir = v["cwd"].as_str().unwrap_or(&cwd);
                                    handle_tool(block, &mut todos, &mut files, &mut edits, dir,
                                        &mut step, &mut log, ts);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "tool_result" => last_kind = "tool".into(),
            "last-prompt" | "mode" => {
                // written when the TUI returns to the input prompt => idle
                last_kind = "prompt".into();
            }
            _ => {}
        }
    }

    if cwd.is_empty() {
        return None;
    }
    if task.is_empty() {
        task = "(no prompt yet)".into();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let id = format!("{}:{}", agent, if session_id.is_empty() { stem } else { session_id });
    let mt = mtime_epoch(path);
    // Time spent on the current turn, not since the session was opened.
    let first_e = epoch(if turn_ts.is_empty() { &first_ts } else { &turn_ts });
    let last_e = epoch(&last_ts);
    // turn finished (assistant end_turn or TUI back at input prompt) => idle
    // A question with no answer after it means the agent is waiting for the user.
    let asking = asking.filter(|_| last_kind == "assistant_ask");
    let status = if last_kind == "assistant_end" || last_kind == "prompt" {
        "idle"
    } else if asking.is_some() {
        "waiting"
    } else {
        "working"
    };
    let elapsed = if status == "working" && mt > now_epoch().saturating_sub(120) {
        now_epoch().saturating_sub(first_e)
    } else {
        last_e.saturating_sub(first_e)
    };
    let default_model = if agent == "qwen" { "qwen" } else { "claude" };

    Some(Session {
        id,
        agent: agent.to_string(),
        model: if model.is_empty() { default_model.to_string() } else { model },
        project: project_name(&cwd),
        path: cwd,
        task,
        status: status.into(),
        todos,
        step,
        elapsed,
        tokens,
        edits,
        pending_cmd: asking,
        files: files.len() as u64,
        started: clock(&first_ts),
        log,
        mtime: mt,
        active_at: mt,
        ..Session::new(agent, "", "")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(status: &str) -> Value {
        json!({ "pid": 7, "procStart": "Tue Dec  1 05:42:05 2026", "sessionId": "abc", "cwd": "/w/app",
                "status": status, "statusUpdatedAt": 90_000, "promptedAt": 30_000,
                "name": "Fix login", "nameSource": "auto" })
    }

    #[test]
    fn qwen_parts_show_edits_and_the_end_of_a_turn() {
        let path = std::env::temp_dir().join(format!("kcb-qwen-{}.jsonl", std::process::id()));
        let line = |ty: &str, parts: Value| {
            json!({ "type": ty, "sessionId": "q", "cwd": "/w", "timestamp": "2026-01-01T00:00:00Z",
                    "message": { "role": "x", "parts": parts } }).to_string() + "\n"
        };
        let mut log = line("user", json!([{ "text": "Fix the total" }]))
            + &line("assistant", json!([{ "text": "hmm", "thought": true },
                { "functionCall": { "name": "edit", "args": { "file_path": "/w/a.rs" } } }]))
            + &line("tool_result", json!([{ "functionResponse": {} }]));
        std::fs::write(&path, &log).unwrap();
        let busy = parse_transcript(&path, "qwen").unwrap();
        assert_eq!((busy.status.as_str(), busy.task.as_str(), busy.files), ("working", "Fix the total", 1));
        assert!(busy.edits.contains_key(Path::new("/w/a.rs")));
        log += &line("assistant", json!([{ "text": "hmm", "thought": true }, { "text": "Fixed." }]));
        std::fs::write(&path, &log).unwrap();
        let done = parse_transcript(&path, "qwen").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((done.status.as_str(), done.step.as_str()), ("idle", "Fixed."));
    }

    #[test]
    fn qwen_questions_wrapped_tools_and_tokens() {
        let path = std::env::temp_dir().join(format!("kcb-qwen-ask-{}.jsonl", std::process::id()));
        let line = |ty: &str, at: u32, more: Value, parts: Value| {
            let mut v = json!({ "type": ty, "sessionId": "q", "cwd": "/w", "timestamp": format!("2026-01-01T00:00:{at:02}Z"),
                                "message": { "role": "x", "parts": parts } });
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            v.to_string() + "\n"
        };
        let used = json!({ "usageMetadata": { "promptTokenCount": 1000, "cachedContentTokenCount": 900, "candidatesTokenCount": 5 } });
        let wrapped = json!({ "functionCall": { "name": "tool_call", "args": { "name": "write_file", "arguments": { "file_path": "b.rs" } } } });
        let mut log = line("user", 0, json!({}), json!([{ "text": "Build it" }]))
            + &line("assistant", 10, used.clone(), json!([wrapped]))
            + &line("tool_result", 20, json!({}), json!([{ "functionResponse": {} }]))
            + &line("user", 30, json!({ "subtype": "notification" }), json!([{ "text": "<task-notification>done" }]))
            + &line("assistant", 40, used, json!([{ "functionCall": { "name": "ask_user_question", "args": {
                "questions": [{ "question": "Which one?", "options": [] }, { "question": "And when?" }] } } }]))
            + &line("system", 41, json!({ "subtype": "ui_telemetry" }), json!([]));
        std::fs::write(&path, &log).unwrap();
        let s = parse_transcript(&path, "qwen").unwrap();
        assert_eq!((s.status.as_str(), s.pending_cmd.as_deref()), ("waiting", Some("Which one?\nAnd when?")));
        assert_eq!((s.tokens, s.files, s.elapsed), (210, 1, 41), "fresh tokens, the wrapped edit, one turn");
        assert!(s.edits.contains_key(Path::new("/w/b.rs")));
        log += &line("tool_result", 50, json!({}), json!([{ "functionResponse": {} }]));
        std::fs::write(&path, &log).unwrap();
        let s = parse_transcript(&path, "qwen").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((s.status.as_str(), s.pending_cmd), ("working", None), "answered");
        let plan = question("exit_plan_mode", &json!({ "plan": "1. Do it" })).unwrap();
        assert_eq!(plan, "Plan ready for your approval\n1. Do it");
    }

    #[test]
    fn only_running_processes_count() {
        let v = file("idle");
        assert!(is_running(&v, &parse_starts("    7 Tue Dec  1 05:42:05 2026    \n")));
        assert!(!is_running(&v, &parse_starts("    7 Tue Dec  1 09:00:00 2026\n")), "reused pid");
        assert!(!is_running(&v, &parse_starts("")), "closed");
    }

    #[test]
    fn status_and_turn_time_come_from_claude() {
        let s = |st| live_session(&file(st), &[], 200_000).unwrap();
        let idle = s("idle");
        assert_eq!((idle.status.as_str(), idle.elapsed, idle.task.as_str()), ("idle", 60, "Fix login"));
        assert_eq!((idle.id.as_str(), idle.project.as_str()), ("claude:abc", "app"));
        assert_eq!((s("busy").status.as_str(), s("busy").elapsed), ("working", 170));
        assert_eq!(s("shell").status, "working");
        assert_eq!(s("waiting").status, "waiting");
    }
}
