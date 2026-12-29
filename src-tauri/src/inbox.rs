use crate::model::{agent_name, Session};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    #[serde(skip)]
    pub key: String,
    pub id: i64,
    pub kind: String,
    pub session: String,
    pub agent: String,
    pub project: String,
    pub task: String,
    pub detail: String,
    pub at: u64,
    pub jump: bool,
}

pub fn init(db: &Connection) {
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS inbox(
            id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT UNIQUE, kind TEXT,
            session TEXT, agent TEXT, project TEXT, task TEXT, detail TEXT, at INTEGER
        );",
    );
}

pub fn add(db: &Connection, key: &str, s: &Session, kind: &str, detail: &str, now: u64) {
    let _ = db.execute(
        "INSERT OR REPLACE INTO inbox(key,kind,session,agent,project,task,detail,at)
         VALUES(?,?,?,?,?,?,?,?)",
        params![key, kind, s.id, s.agent, s.project, s.task, detail, now],
    );
    prune(db, now);
}

fn prune(db: &Connection, now: u64) {
    let _ = db.execute(
        "DELETE FROM inbox WHERE at < ? OR id IN
         (SELECT id FROM inbox ORDER BY at DESC,id DESC LIMIT -1 OFFSET 50)",
        [now.saturating_sub(7 * 86400)],
    );
}

pub fn dismiss(db: &Connection, id: i64) {
    let _ = db.execute("DELETE FROM inbox WHERE id = ?", [id]);
}

pub fn clear(db: &Connection) {
    let _ = db.execute("DELETE FROM inbox", []);
}

pub fn resumed(db: &Connection, session: &str) {
    let _ = db.execute("DELETE FROM inbox WHERE key = ?", [session]);
}

pub fn jumped(db: &Connection, session: &str) {
    let _ = db.execute("DELETE FROM inbox WHERE session = ?", [session]);
}

pub fn list(db: &Connection, sessions: &[Session], now: u64) -> Vec<Item> {
    prune(db, now);
    let Ok(mut stmt) = db.prepare(
        "SELECT id,kind,session,agent,project,task,detail,at,key FROM inbox ORDER BY at DESC,id DESC"
    ) else { return vec![] };
    let rows = stmt.query_map([], |r| {
        let session: String = r.get(2)?;
        Ok(Item {
            key: r.get(8)?,
            jump: sessions.iter().any(|s| s.id == session && s.jump),
            id: r.get(0)?,
            kind: r.get(1)?,
            session,
            agent: r.get(3)?,
            project: r.get(4)?,
            task: r.get(5)?,
            detail: r.get(6)?,
            at: r.get(7)?,
        })
    });
    rows.into_iter().flatten().flatten().collect()
}

#[derive(Default)]
pub struct Conflicts(HashSet<String>);

impl Conflicts {
    pub fn update(&mut self, db: &Connection, sessions: &[Session], now: u64, first: bool) -> Vec<String> {
        let mut current = HashSet::new();
        let mut alerts = vec![];
        let mut seen: HashMap<&Path, Vec<(&Session, u64)>> = HashMap::new();
        for s in sessions {
            if !matches!(s.status.as_str(), "working" | "idle" | "waiting" | "unknown") {
                continue;
            }
            for (path, &at) in &s.edits {
                let others = seen.entry(path).or_default();
                for &(other, time) in others.iter() {
                    if s.id == other.id || (s.status != "working" && other.status != "working")
                        || at.abs_diff(time) > 1800 || now.saturating_sub(at.max(time)) >= 1800
                    {
                        continue;
                    }
                    let (a, b) = if s.id < other.id { (s, other) } else { (other, s) };
                    let key = serde_json::json!([path, a.id, b.id]).to_string();
                    if !current.insert(key.clone()) || self.0.contains(&key) {
                        continue;
                    }
                    let target = if b.jump && !a.jump { b } else { a };
                    let file = path.strip_prefix(&target.path).unwrap_or(path);
                    let detail = format!("{} and {} both edited {}", agent_name(&a.agent),
                        agent_name(&b.agent), file.display());
                    if first {
                        // Preserve the time and id of an unread warning across restarts.
                        if db.query_row("SELECT 1 FROM inbox WHERE key = ?", [&key], |_| Ok(())).is_ok() {
                            continue;
                        }
                    } else {
                        alerts.push(key.clone());
                    }
                    add(db, &key, target, "conflict", &detail, now);
                }
                others.push((s, at));
            }
        }
        self.0 = current;
        alerts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacements_jump_dismissal_and_retention() {
        let db = Connection::open_in_memory().unwrap();
        init(&db);
        let mut s = Session::new("claude", "a", "/work");
        s.jump = true;
        add(&db, &s.id, &s, "done", "", 10);
        add(&db, &s.id, &s, "error", "", 11);
        let items = list(&db, std::slice::from_ref(&s), 11);
        assert_eq!(items.len(), 1);
        assert!(items[0].jump);
        assert_eq!(items[0].kind, "error");
        assert!(!list(&db, &[], 11)[0].jump);
        dismiss(&db, items[0].id);
        init(&db);
        assert!(list(&db, &[], 12).is_empty());
        for i in 0..55 {
            let other = Session::new("codex", &i.to_string(), "/work");
            add(&db, &other.id, &other, "done", "", 20);
        }
        let items = list(&db, &[], 20);
        assert_eq!(items.len(), 50);
        assert_eq!(items[0].session, "codex:54");
        jumped(&db, "codex:54");
        assert_eq!(list(&db, &[], 20).len(), 49);
        assert!(list(&db, &[], 21 + 7 * 86400).is_empty());
    }

    #[test]
    fn overlap_is_silent_at_start_and_dismissal_lasts_until_it_stops() {
        let db = Connection::open_in_memory().unwrap();
        init(&db);
        let mut conflicts = Conflicts::default();
        let mut a = Session::new("claude", "a", "/work");
        let mut b = Session::new("codex", "b", "/work");
        a.status = "working".into();
        a.edits.insert("/work/src/a".into(), 100);
        a.edits.insert("/work/src/a".into(), 110);
        assert!(conflicts.update(&db, &[a.clone(), a.clone()], 120, false).is_empty());
        b.edits.insert("/work/src/a".into(), 120);
        let mut pair = [a, b];
        assert!(conflicts.update(&db, &pair, 130, true).is_empty());
        let items = list(&db, &pair, 130);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].detail, "Claude Code and Codex CLI both edited src/a");
        dismiss(&db, items[0].id);
        pair.reverse();
        assert!(conflicts.update(&db, &pair, 140, false).is_empty());
        assert!(list(&db, &pair, 140).is_empty());
        assert!(conflicts.update(&db, &pair, 1920, false).is_empty());
        pair[0].edits.insert("/work/src/a".into(), 2000);
        assert!(conflicts.update(&db, &pair, 2000, false).is_empty());
        pair[1].edits.insert("/work/src/a".into(), 2010);
        assert_eq!(conflicts.update(&db, &pair, 2010, false).len(), 1);
    }
}
