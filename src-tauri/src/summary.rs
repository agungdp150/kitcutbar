use crate::model::HistoryEntry;
use chrono::{Local, NaiveDate, TimeZone};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct AgentTotal {
    pub agent: String,
    pub count: u64,
    pub seconds: u64,
}

#[derive(Serialize)]
pub struct Item {
    pub agent: String,
    pub project: String,
    pub task: String,
    pub elapsed: u64,
    pub status: String,
    pub time: String,
}

#[derive(Serialize)]
pub struct Summary {
    pub date: String,
    pub finished: u64,
    pub failed: u64,
    pub seconds: u64,
    pub by_agent: Vec<AgentTotal>,
    pub items: Vec<Item>,
}

pub fn init(c: &Connection) {
    let _ = c.execute_batch(
        "CREATE TABLE IF NOT EXISTS runs(
            agent TEXT, project TEXT, task TEXT, elapsed INTEGER, status TEXT, ended_at INTEGER
         );
         CREATE INDEX IF NOT EXISTS runs_ended ON runs(ended_at);
         DELETE FROM runs WHERE ended_at < unixepoch('now', '-90 days');",
    );
}

pub fn record(c: &Connection, h: &HistoryEntry, ended_at: u64) {
    let _ = c.execute(
        "INSERT INTO runs(agent,project,task,elapsed,status,ended_at) VALUES(?,?,?,?,?,?)",
        params![h.agent, h.project, h.task, h.elapsed, h.status, ended_at],
    );
}

// Midnight can repeat or be skipped when clocks change.
fn start(date: NaiveDate) -> Result<i64, String> {
    let midnight = date.and_hms_opt(0, 0, 0).unwrap();
    (0..=1440)
        .filter_map(|m| midnight.checked_add_signed(chrono::Duration::minutes(m)))
        .find_map(|t| Local.from_local_datetime(&t).earliest())
        .map(|t| t.timestamp())
        .ok_or_else(|| "Invalid local date".into())
}

pub fn day(c: &Connection, date: Option<&str>) -> Result<Summary, String> {
    let d = match date {
        Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .ok()
            .filter(|d| d.to_string() == s)
            .ok_or("Invalid date")?,
        None => Local::now().date_naive(),
    };
    let range = [start(d)?, start(d.succ_opt().ok_or("Invalid date")?)?];
    read_day(c, d.to_string(), range).map_err(|e| e.to_string())
}

fn read_day(c: &Connection, date: String, range: [i64; 2]) -> rusqlite::Result<Summary> {
    let mut out = Summary {
        date,
        finished: 0,
        failed: 0,
        seconds: 0,
        by_agent: vec![],
        items: vec![],
    };
    let mut totals = BTreeMap::new();
    let mut stmt = c.prepare(
        "SELECT agent,project,task,elapsed,status,ended_at FROM runs
         WHERE ended_at >= ? AND ended_at < ? ORDER BY ended_at DESC,rowid DESC",
    )?;
    let mut rows = stmt.query(range)?;
    while let Some(r) = rows.next()? {
        let agent: String = r.get(0)?;
        let elapsed: u64 = r.get(3)?;
        let status: String = r.get(4)?;
        if status == "error" {
            out.failed += 1
        } else if status != "ended" {
            out.finished += 1
        }
        out.seconds += elapsed;
        let total = totals
            .entry(agent.to_owned())
            .or_insert_with(|| AgentTotal {
                agent: agent.clone(),
                count: 0,
                seconds: 0,
            });
        total.count += 1;
        total.seconds += elapsed;
        if out.items.len() < 200 {
            let t = Local.timestamp_opt(r.get(5)?, 0).unwrap();
            out.items.push(Item {
                agent,
                project: r.get(1)?,
                task: r.get(2)?,
                elapsed,
                status,
                time: t.format("%H:%M").to_string(),
            });
        }
    }
    out.by_agent = totals.into_values().collect();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_changes() {
        let c = Connection::open_in_memory().unwrap();
        init(&c);
        for (month, day_of_month, hours) in [(3, 8, 23), (11, 1, 25)] {
            let date = NaiveDate::from_ymd_opt(2026, month, day_of_month).unwrap();
            let begin = start(date).unwrap();
            let end = start(date.succ_opt().unwrap()).unwrap();
            if std::env::var("TZ").as_deref() == Ok("America/New_York") {
                assert_eq!(end - begin, hours * 3600);
            }
            for t in [begin - 1, begin, end - 1, end] {
                c.execute("INSERT INTO runs VALUES ('a','','',1,'done',?)", [t])
                    .unwrap();
            }
            let s = day(&c, Some(&date.to_string())).unwrap();
            assert_eq!(s.finished, 2);
            assert_eq!(s.items[0].time, "23:59");
            assert_eq!(s.items[1].time, "00:00");
        }
    }

    #[test]
    fn repeated_turns_and_boundaries() {
        let c = Connection::open_in_memory().unwrap();
        init(&c);
        let d = Local::now().date_naive();
        let first = start(d).unwrap() as u64;
        let mut h = HistoryEntry {
            id: "same".into(),
            agent: "claude".into(),
            status: "error".into(),
            elapsed: 2,
            project: String::new(),
            task: String::new(),
            tokens: 0,
            files: 0,
            when: String::new(),
            result: String::new(),
            model: String::new(),
            transcript: String::new(),
        };
        for t in [
            0,
            first - 1,
            first,
            start(d.succ_opt().unwrap()).unwrap() as u64,
        ] {
            record(&c, &h, t);
        }
        h.agent = "codex".into();
        h.status = "done".into();
        for i in 1..=200 {
            h.task = i.to_string();
            record(&c, &h, first + i);
        }
        init(&c);
        assert_eq!(
            c.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            203
        );
        let s = day(&c, Some(&d.to_string())).unwrap();
        assert_eq!((s.finished, s.failed, s.seconds), (200, 1, 402));
        assert_eq!((s.by_agent[0].count, s.by_agent[1].seconds), (1, 400));
        assert_eq!(s.items.len(), 200);
        assert_eq!(s.items[0].task, "200");
        assert!(day(&c, Some("2026-02-29")).is_err());
    }
}
