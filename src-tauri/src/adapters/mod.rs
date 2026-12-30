pub mod claude;
pub mod codex;
pub mod gemini;
pub mod qwen;

use crate::model::{AgentsEnabled, Session};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn mtime_epoch(p: &Path) -> u64 {
    std::fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An agent's folder and its extra profiles: `~/.codex`, then every `~/.codex-<name>`.
/// Profiles that are links to one folder count once.
pub fn profile_dirs(home: &Path, base: &str) -> Vec<PathBuf> {
    let prefix = format!("{base}-");
    let mut names: Vec<_> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n == base || n.starts_with(&prefix))
        .collect();
    names.sort();
    let mut seen = std::collections::HashSet::new();
    names
        .into_iter()
        .map(|n| home.join(n))
        .filter(|p| p.is_dir() && p.canonicalize().is_ok_and(|c| seen.insert(c)))
        .collect()
}

/// One folder inside each profile, such as every `sessions`. Profiles often link theirs to one place.
pub fn profile_subdirs(home: &Path, base: &str, sub: &str) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let dirs = profile_dirs(home, base).into_iter().map(|d| d.join(sub));
    dirs.filter(|d| d.canonicalize().is_ok_and(|c| seen.insert(c))).collect()
}

fn walk(dir: &Path, ext: &str, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk(&p, ext, depth + 1, out);
        } else if p.extension().map(|e| e == ext).unwrap_or(false) {
            out.push(p);
        }
    }
}

/// Files with the given extension modified within `max_age` seconds, newest first, capped.
pub fn recent_files(root: &Path, ext: &str, max_age: u64) -> Vec<PathBuf> {
    let mut all = Vec::new();
    walk(root, ext, 0, &mut all);
    let cutoff = now_epoch().saturating_sub(max_age);
    all.retain(|p| mtime_epoch(p) >= cutoff);
    all.sort_by_key(|p| std::cmp::Reverse(mtime_epoch(p)));
    all.truncate(40);
    all
}

/// Read at most the last `max_bytes` of a file, dropping a leading partial line.
pub fn tail_lines(path: &Path, max_bytes: u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return vec![],
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return vec![];
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

pub fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

pub fn short_path(p: &str) -> String {
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        p.to_string()
    } else {
        parts[parts.len() - 2..].join("/")
    }
}

pub fn project_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.to_string())
}

pub fn clock(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

pub fn epoch(ts: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.timestamp().max(0) as u64)
        .unwrap_or(0)
}

pub fn scan_all(enabled: &AgentsEnabled) -> Vec<Session> {
    let mut v = Vec::new();
    if enabled.claude {
        v.extend(claude::scan());
    }
    if enabled.codex {
        v.extend(codex::scan());
    }
    if enabled.gemini {
        v.extend(gemini::scan());
    }
    if enabled.qwen {
        v.extend(qwen::scan());
    }
    v
}

pub type Edits = std::collections::HashMap<PathBuf, u64>;

fn record_edit(edits: &mut Edits, cwd: &str, file: &str, at: u64) {
    let path = Path::new(cwd).join(file);
    if file.is_empty() || !path.is_absolute() || at == 0 {
        return;
    }
    // Deleted files need to match too, so don't require canonicalize to succeed.
    let mut absolute = PathBuf::new();
    for part in path.components() {
        if part == std::path::Component::ParentDir {
            absolute.pop();
        } else {
            absolute.push(part);
        }
    }
    let last = edits.entry(absolute).or_default();
    *last = at.max(*last);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads this Mac's own logs: `cargo test real_logs -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_logs() {
        for s in scan_all(&AgentsEnabled::default()) {
            println!("{} {} files={} edits={} tokens={}", s.agent, s.status, s.files, s.edits.len(), s.tokens);
        }
    }
}
