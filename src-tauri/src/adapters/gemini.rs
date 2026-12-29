use super::*;
use crate::model::{LogLine, Session};
use serde_json::Value;

const RECENT: u64 = 6 * 3600;

pub fn scan() -> Vec<Session> {
    let root = match dirs::home_dir() {
        Some(h) => h.join(".gemini/tmp"),
        None => return vec![],
    };
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(_) => return vec![],
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let logs = dir.join("logs.json");
        let mt = mtime_epoch(&logs);
        if mt == 0 || mt < now_epoch().saturating_sub(RECENT) {
            continue;
        }
        if let Some(s) = parse_logs(&logs, &dir, mt) {
            out.push(s);
        }
    }
    out
}

fn entry_text(e: &Value) -> String {
    for key in ["message", "content", "text"] {
        if let Some(s) = e.get(key).and_then(|v| v.as_str()) {
            return s.to_string();
        }
    }
    if let Some(parts) = e.get("parts").and_then(|p| p.as_array()) {
        return parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

fn parse_logs(path: &std::path::Path, dir: &std::path::Path, mt: u64) -> Option<Session> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let arr = v.as_array()?;
    let mut task = String::new();
    let mut step = String::from("Thinking");
    let mut log: Vec<LogLine> = vec![];
    let mut first_ts = String::new();
    let mut last_ts = String::new();
    let mut last_role = String::from("other");

    for e in arr {
        let ty = e
            .get("type")
            .or_else(|| e.get("role"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let ts = e.get("timestamp").and_then(|t| t.as_str()).unwrap_or("");
        if !ts.is_empty() {
            if first_ts.is_empty() {
                first_ts = ts.to_string();
            }
            last_ts = ts.to_string();
        }
        let text = entry_text(e);
        if text.trim().is_empty() {
            continue;
        }
        if ty == "user" {
            last_role = "user".into();
            if task.is_empty() {
                task = short(&text, 140);
            }
            log.push(LogLine { t: clock(ts), text: format!("▸ {}", short(&text, 80)), kind: "read".into() });
        } else {
            last_role = "gemini".into();
            step = short(&text, 90);
            log.push(LogLine { t: clock(ts), text: short(&text, 90), kind: "ok".into() });
        }
        if log.len() > 25 {
            log.drain(0..log.len() - 25);
        }
    }

    let hash = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "session".into());
    let first_e = epoch(&first_ts);
    let elapsed = if mt > now_epoch().saturating_sub(120) {
        now_epoch().saturating_sub(first_e)
    } else {
        epoch(&last_ts).saturating_sub(first_e)
    };

    Some(Session {
        id: format!("gemini:{}", hash),
        agent: "gemini".into(),
        model: "gemini".into(),
        project: "Gemini session".into(),
        path: String::new(),
        task: if task.is_empty() { "(no prompt yet)".into() } else { task },
        status: if last_role == "gemini" { "idle".into() } else { "working".into() },
        todos: vec![],
        step,
        elapsed,
        tokens: 0,
        files: 0,
        started: clock(&first_ts),
        log,
        mtime: mt,
        active_at: mt,
        ..Session::new("gemini", "", "")
    })
}
