use crate::model::HistoryEntry;
use rusqlite::{params, Connection};
use std::path::Path;

pub struct Db(pub Connection);

impl Db {
    pub fn open(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let c = Connection::open(dir.join("history.db")).expect("open history db");
        Self::init(c)
    }

    pub fn init(c: Connection) -> Self {
        let _ = c.execute_batch(
            "CREATE TABLE IF NOT EXISTS history(
                id TEXT PRIMARY KEY, agent TEXT, project TEXT, task TEXT,
                elapsed INTEGER, tokens INTEGER, files INTEGER, status TEXT,
                when_ TEXT, result TEXT, model TEXT, transcript TEXT
            )",
        );
        crate::summary::init(&c);
        crate::inbox::init(&c);
        Db(c)
    }

    pub fn insert(&self, h: &HistoryEntry) {
        let _ = self.0.execute(
            "INSERT OR REPLACE INTO history VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                h.id, h.agent, h.project, h.task, h.elapsed, h.tokens, h.files,
                h.status, h.when, h.result, h.model, h.transcript
            ],
        );
    }

    pub fn latest(&self, n: usize) -> Vec<HistoryEntry> {
        let mut stmt = match self.0.prepare(
            "SELECT id, agent, project, task, elapsed, tokens, files, status, when_, result, model, transcript
             FROM history ORDER BY rowid DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map(params![n as i64], |r| {
            Ok(HistoryEntry {
                id: r.get(0)?,
                agent: r.get(1)?,
                project: r.get(2)?,
                task: r.get(3)?,
                elapsed: r.get::<_, i64>(4)? as u64,
                tokens: r.get::<_, i64>(5)? as u64,
                files: r.get::<_, i64>(6)? as u64,
                status: r.get(7)?,
                when: r.get(8)?,
                result: r.get(9)?,
                model: r.get(10)?,
                transcript: r.get(11)?,
            })
        });
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn count(&self) -> usize {
        self.0
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
            .unwrap_or(0)
    }
}
