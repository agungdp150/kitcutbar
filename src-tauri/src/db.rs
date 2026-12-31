use crate::model::HistoryEntry;
use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone};
use rusqlite::{params, Connection};
use std::path::Path;

/// The History tab is for what just happened. The Today view keeps its own, longer record.
const KEEP: u64 = 86400;

// When a row written before `at` existed ended, from its "Dec 31, 16:27". 0 if that can't be told.
fn dated(when: &str, now: DateTime<Local>) -> i64 {
    let parse = |year: i32| {
        let t = NaiveDateTime::parse_from_str(&format!("{year} {when}"), "%Y %b %d, %H:%M").ok()?;
        Local.from_local_datetime(&t).earliest()
    };
    // The text has no year: a date still to come this year was last year's.
    let this = parse(now.year()).filter(|t| *t <= now + chrono::Duration::days(1));
    this.or_else(|| parse(now.year() - 1)).map_or(0, |t| t.timestamp())
}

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
        // Fails when the column is already there.
        let _ = c.execute("ALTER TABLE history ADD COLUMN at INTEGER", []);
        let undated: Vec<(i64, String)> = c
            .prepare("SELECT rowid, when_ FROM history WHERE at IS NULL")
            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default();
        for (row, when) in undated {
            let at = dated(&when, Local::now());
            let _ = c.execute("UPDATE history SET at = ?1 WHERE rowid = ?2", params![at, row]);
        }
        crate::summary::init(&c);
        crate::inbox::init(&c);
        Db(c)
    }

    pub fn insert(&self, h: &HistoryEntry, at: u64) {
        let _ = self.0.execute(
            "INSERT OR REPLACE INTO history(id, agent, project, task, elapsed, tokens, files, status, when_, result, model, transcript, at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                h.id, h.agent, h.project, h.task, h.elapsed, h.tokens, h.files,
                h.status, h.when, h.result, h.model, h.transcript, at as i64
            ],
        );
    }

    /// Drops runs that ended more than a day ago.
    pub fn prune(&self, now: u64) {
        let oldest = now.saturating_sub(KEEP) as i64;
        let _ = self.0.execute("DELETE FROM history WHERE COALESCE(at, 0) < ?1", [oldest]);
    }

    pub fn latest(&self, n: usize) -> Vec<HistoryEntry> {
        let mut stmt = match self.0.prepare(
            "SELECT id, agent, project, task, elapsed, tokens, files, status, when_, result, model, transcript
             FROM history ORDER BY at DESC, rowid DESC LIMIT ?1",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> HistoryEntry {
        let s = |v: &str| v.to_string();
        HistoryEntry {
            id: s(id), agent: s("codex"), project: s("p"), task: s("t"), elapsed: 1, tokens: 0, files: 0,
            status: s("done"), when: s(""), result: s(""), model: s(""), transcript: s(""),
        }
    }

    #[test]
    fn runs_older_than_a_day_are_dropped() {
        let db = Db::init(Connection::open_in_memory().unwrap());
        let now = 10 * KEEP;
        db.insert(&entry("old"), now - KEEP - 1);
        db.insert(&entry("kept"), now - KEEP);
        db.insert(&entry("new"), now);
        db.prune(now);
        let ids: Vec<_> = db.latest(9).into_iter().map(|h| h.id).collect();
        assert_eq!((ids, db.count()), (vec!["new".to_string(), "kept".to_string()], 2));
        // Running again moves a session to the front of the day.
        db.insert(&entry("kept"), now + KEEP);
        db.prune(now + KEEP + 1);
        assert_eq!(db.latest(9)[0].id, "kept");
        assert_eq!(db.count(), 1);
    }

    #[test]
    fn rows_from_before_the_column_get_a_time() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE history(id TEXT PRIMARY KEY, agent TEXT, project TEXT, task TEXT,
                elapsed INTEGER, tokens INTEGER, files INTEGER, status TEXT,
                when_ TEXT, result TEXT, model TEXT, transcript TEXT)",
        )
        .unwrap();
        let now = Local::now();
        let text = |t: DateTime<Local>| t.format("%b %-d, %H:%M").to_string();
        let rows = [("recent", text(now - chrono::Duration::hours(2))), ("week", text(now - chrono::Duration::days(7))), ("odd", "Today 13:17".into())];
        for (id, when) in &rows {
            c.execute("INSERT INTO history(id, when_) VALUES (?1, ?2)", params![id, when]).unwrap();
        }
        let db = Db::init(Db::init(c).0); // opening twice changes nothing
        let at = |id: &str| db.0.query_row("SELECT at FROM history WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).unwrap();
        let hours = |id: &str| (now.timestamp() - at(id)) / 3600;
        assert_eq!((hours("recent"), hours("week") / 24, at("odd")), (2, 7, 0));
        db.prune(now.timestamp() as u64);
        assert_eq!(db.count(), 1);
        let ago = now - chrono::Duration::days(300);
        assert_eq!(dated(&text(ago), now) / 60, ago.timestamp() / 60, "last year's, when the date is still ahead");
    }
}
