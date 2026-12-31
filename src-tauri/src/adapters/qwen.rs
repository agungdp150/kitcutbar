use super::*;
use crate::model::Session;
use serde_json::Value;

const RECENT: u64 = 6 * 3600;

pub fn scan() -> Vec<Session> {
    let root = match dirs::home_dir() {
        Some(h) => h.join(".qwen/projects"),
        None => return vec![],
    };
    recent_files(&root, "jsonl", RECENT)
        .iter()
        // A subagent's log sits beside `chats` and carries its parent's session id.
        .filter(|f| f.parent().is_some_and(|d| d.ends_with("chats")))
        .filter_map(|f| {
            let mut s = claude::parse_transcript(f, "qwen")?;
            let stem = f.file_stem()?.to_string_lossy().to_string();
            let title_path = f.with_file_name(format!("{}.title.json", stem));
            if let Ok(text) = std::fs::read_to_string(&title_path) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    if let Some(name) = v.get("displayName").and_then(|n| n.as_str()) {
                        if !name.trim().is_empty() {
                            s.task = short(name, 140);
                        }
                    }
                }
            }
            Some(s)
        })
        .collect()
}
