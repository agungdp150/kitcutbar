use super::*;
use crate::model::{LogLine, Session};
use serde_json::Value;
use std::path::Path;

const RECENT: u64 = 6 * 3600;

pub fn scan() -> Vec<Session> {
    let Some(home) = dirs::home_dir() else { return vec![] };
    profile_subdirs(&home, ".codex", "sessions")
        .iter()
        .flat_map(|d| recent_files(d, "jsonl", RECENT))
        .filter_map(|p| parse_rollout(&p))
        .collect()
}

fn push_log(log: &mut Vec<LogLine>, ts: &str, text: &str, kind: &str) {
    log.push(LogLine { t: clock(ts), text: text.to_string(), kind: kind.to_string() });
    if log.len() > 25 {
        log.drain(0..log.len() - 25);
    }
}

fn shell_command(args: &Value) -> String {
    match args.get("command") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn patch_edits(p: &Value, cwd: &str, ts: &str, edits: &mut Edits) -> bool {
    let name = p["name"].as_str().unwrap_or_default();
    let input = p["input"].as_str().or_else(|| p["arguments"].as_str()).unwrap_or_default();
    // Recent exec calls wrap one or more patches in JavaScript strings.
    if name != "apply_patch" && !(name == "exec" && input.contains("tools.apply_patch(")) {
        return false;
    }
    let args = serde_json::from_str::<Value>(input).unwrap_or_default();
    let text = args["patch"].as_str().or_else(|| args["input"].as_str()).unwrap_or(input);
    let text = text.replace("\\n", "\n");
    let mut found = false;
    for line in text.lines() {
        for header in ["*** Update File:", "*** Add File:", "*** Delete File:", "*** Move to:"] {
            if let Some(file) = line.strip_prefix(header) {
                record_edit(edits, cwd, file.trim(), epoch(ts));
                found = true;
            }
        }
    }
    found
}

fn parse_rollout(path: &Path) -> Option<Session> {
    use std::io::{BufRead, BufReader};
    let mut lines = tail_lines(path, 512 * 1024);
    // Large rollouts keep their session id and cwd only in the header.
    if std::fs::metadata(path).ok()?.len() > 512 * 1024 {
        let header = BufReader::new(std::fs::File::open(path).ok()?).lines().next()?.ok()?;
        lines.insert(0, header);
    }
    let mut edits = Edits::new();
    let mut id = String::new();
    let mut cwd = String::new();
    let mut model = String::new();
    let mut task = String::new();
    let mut tokens: u64 = 0;
    let mut files: u64 = 0;
    let mut step = String::from("Thinking");
    let mut log: Vec<LogLine> = vec![];
    let mut first_ts = String::new();
    let mut last_ts = String::new();
    let mut turn_ts = String::new();
    let mut last_was_approval = false;
    let mut pending: Option<String> = None;
    let mut completed = false;
    let mut errored = false;

    for line in &lines {
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ts = v.get("timestamp").and_then(|t| t.as_str()).unwrap_or("");
        if !ts.is_empty() {
            if first_ts.is_empty() {
                first_ts = ts.to_string();
            }
            last_ts = ts.to_string();
        }
        let empty = Value::Null;
        let p = v.get("payload").unwrap_or(&empty);
        let pt = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        last_was_approval = false;

        match pt {
            "session_meta" => {
                if let Some(i) = p.get("id").and_then(|i| i.as_str()) {
                    id = i.to_string();
                }
                if let Some(c) = p.get("cwd").and_then(|c| c.as_str()) {
                    cwd = c.to_string();
                }
            }
            "turn_context" => {
                if let Some(dir) = p["cwd"].as_str() {
                    cwd = dir.into();
                }
                if let Some(m) = p.get("model").and_then(|m| m.as_str()) {
                    model = m.to_string();
                }
            }
            "event_msg" => {
                let et = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match et {
                    "user_message" => {
                        if task.is_empty() {
                            if let Some(m) = p.get("message").and_then(|m| m.as_str()) {
                                task = short(m, 140);
                            }
                        }
                    }
                    "agent_message" => {
                        if let Some(m) = p.get("message").and_then(|m| m.as_str()) {
                            step = short(m, 90);
                            push_log(&mut log, ts, &short(m, 90), "read");
                        }
                    }
                    "task_started" => {
                        // a new turn: the previous one's outcome no longer applies
                        completed = false;
                        errored = false;
                        turn_ts = ts.to_string();
                        push_log(&mut log, ts, "▸ Task started", "run");
                    }
                    "task_complete" => {
                        completed = true;
                        push_log(&mut log, ts, "✓ Task complete", "ok");
                    }
                    "turn_aborted" => {
                        completed = true;
                        push_log(&mut log, ts, "■ Stopped", "run");
                    }
                    "error" => {
                        errored = true;
                        let m = p.get("message").and_then(|m| m.as_str()).unwrap_or("error");
                        push_log(&mut log, ts, &format!("✗ {}", short(m, 90)), "err");
                    }
                    "exec_approval_request" => {
                        last_was_approval = true;
                        let cmd = shell_command(p);
                        pending = Some(if cmd.is_empty() { "shell command".into() } else { short(&cmd, 120) });
                        step = "Waiting for your approval".into();
                        push_log(&mut log, ts, "⚠ Needs approval", "run");
                    }
                    "apply_patch_approval_request" => {
                        last_was_approval = true;
                        pending = Some("apply_patch".into());
                        step = "Waiting for your approval".into();
                        push_log(&mut log, ts, "⚠ Needs patch approval", "run");
                    }
                    "token_count" => {
                        if let Some(total) = p
                            .pointer("/info/total_token_usage/total_tokens")
                            .and_then(|t| t.as_u64())
                        {
                            tokens = total;
                        } else if let Some(u) = p.pointer("/info/total_token_usage") {
                            tokens = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0)
                                + u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        }
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let rt = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match rt {
                    "custom_tool_call" | "function_call" if patch_edits(p, &cwd, ts, &mut edits) => {
                        files += 1;
                        step = "Patching files".into();
                        push_log(&mut log, ts, "✎ Patching files", "edit");
                    }
                    "function_call" => {
                        let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        let args: Value = p
                            .get("arguments")
                            .and_then(|a| a.as_str())
                            .and_then(|s| serde_json::from_str(s).ok())
                            .unwrap_or(Value::Null);
                        if name == "shell" || name == "container.exec" || name == "local_shell" {
                            let cmd = shell_command(&args);
                            step = format!("Running {}", short(&cmd, 60));
                            push_log(&mut log, ts, &format!("⚙ Run {}", short(&cmd, 60)), "run");
                        } else if name.contains("apply_patch") || name.contains("edit") {
                            files += 1;
                            step = "Patching files".into();
                            push_log(&mut log, ts, "✎ Patching files", "edit");
                        } else {
                            step = format!("Using {}", name);
                            push_log(&mut log, ts, &format!("⚙ {}", name), "run");
                        }
                    }
                    "message" => {
                        let role = p.get("role").and_then(|r| r.as_str()).unwrap_or("");
                        let text = p
                            .get("content")
                            .and_then(|c| c.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .unwrap_or_default();
                        if role == "user" && task.is_empty() && !text.starts_with('<') {
                            task = short(&text, 140);
                        } else if role == "assistant" && !text.trim().is_empty() {
                            step = short(&text, 90);
                        }
                    }
                    _ => {}
                }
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
    let sid = if id.is_empty() { stem } else { id };
    let mt = mtime_epoch(path);
    let first_e = epoch(if turn_ts.is_empty() { &first_ts } else { &turn_ts });
    let last_e = epoch(&last_ts);
    let status = if errored {
        "error"
    } else if completed {
        "done"
    } else if last_was_approval {
        "waiting"
    } else {
        "working"
    };
    let elapsed = if status == "working" && mt > now_epoch().saturating_sub(120) {
        now_epoch().saturating_sub(first_e)
    } else {
        last_e.saturating_sub(first_e)
    };

    Some(Session {
        id: format!("codex:{}", sid),
        agent: "codex".into(),
        model: if model.is_empty() { "gpt-5.2-codex".into() } else { model },
        project: project_name(&cwd),
        path: cwd,
        task,
        status: status.into(),
        todos: vec![],
        step,
        elapsed,
        tokens,
        edits,
        files,
        started: clock(&first_ts),
        pending_cmd: if status == "waiting" { pending } else { None },
        log,
        mtime: mt,
        active_at: mt,
        ..Session::new("codex", "", "")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rollout_and_claude_match_relative_and_absolute_edits() {
        let ts = "2026-01-01T00:00:00Z";
        let path = std::env::temp_dir().join(format!("kcb-edits-{}.jsonl", std::process::id()));
        let header = json!({"type":"session_meta","payload":{"id":"one","cwd":"/work"}});
        let patch = "*** Begin Patch\n*** Update File: ./src/a\n*** Move to: src/b\n*** Add File: c\n*** Delete File: d\n*** End Patch";
        let call = json!({"timestamp":ts,"type":"response_item","payload":{
            "type":"custom_tool_call","name":"exec","input":format!("await tools.apply_patch(`{patch}`)")}});
        std::fs::write(&path, format!("{header}\n{call}\n")).unwrap();
        let codex = parse_rollout(&path).unwrap();
        let edit = json!({"timestamp":ts,"type":"assistant","cwd":"/work","message":{"content":[
            {"type":"tool_use","name":"Edit","input":{"file_path":"/work/src/a"}},
            {"type":"tool_use","name":"Write","input":{"file_path":"src/b"}},
            {"type":"tool_use","name":"MultiEdit","input":{"file_path":"c"}},
            {"type":"tool_use","name":"NotebookEdit","input":{"file_path":"d"}}
        ]}});
        std::fs::write(&path, edit.to_string()).unwrap();
        let claude = claude::parse_transcript(&path, "claude").unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(codex.edits.len(), 4);
        assert_eq!(codex.edits, claude.edits);
        assert_eq!(codex.edits[Path::new("/work/src/a")], epoch(ts));
        assert!(serde_json::to_value(codex).unwrap().get("edits").is_none());
    }
}
