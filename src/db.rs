//! The history: one row per quota window per sample.

use crate::model::{Provider, Window};
use crate::providers::FetchError;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA: &str = "
CREATE TABLE samples (
    provider TEXT NOT NULL,
    window TEXT NOT NULL,
    at INTEGER NOT NULL,
    label TEXT NOT NULL,
    used_percent REAL NOT NULL,
    duration_mins INTEGER,
    resets_at INTEGER,
    -- Keeps the provider's own order of windows
    position INTEGER NOT NULL,
    PRIMARY KEY (provider, window, at)
) WITHOUT ROWID;
CREATE INDEX samples_by_time ON samples (provider, at);
CREATE TABLE fetches (
    provider TEXT PRIMARY KEY,
    attempted_at INTEGER NOT NULL,
    succeeded_at INTEGER,
    error TEXT
) WITHOUT ROWID;
-- Output that could not be parsed, to fix the parser from
CREATE TABLE unparsed (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    at INTEGER NOT NULL,
    error TEXT NOT NULL,
    raw TEXT NOT NULL
);
PRAGMA user_version = 1;
";

/// Tells a fetch that is still running from one that ended.
const ADD_FINISHED_AT: &str = "
ALTER TABLE fetches ADD COLUMN finished_at INTEGER;
UPDATE fetches SET finished_at = attempted_at;
PRAGMA user_version = 2;
";

/// How many unparsed outputs to keep per provider.
const KEEP_UNPARSED: i64 = 10;

pub struct Db(Connection);

/// A provider's latest known state.
#[derive(Clone, Debug)]
pub struct Current {
    pub provider: Provider,
    pub attempted_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub succeeded_at: Option<i64>,
    /// Why the latest attempt failed.
    pub error: Option<String>,
    /// From the latest successful attempt.
    pub windows: Vec<Window>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub at: i64,
    pub used: f64,
    pub resets_at: Option<i64>,
}

pub fn default_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("QUOTA_DB") {
        return Ok(path.into());
    }
    let data = match std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(dir) => dir,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local/share"),
    };
    Ok(data.join("quota/quota.db"))
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Db::init(conn).with_context(|| format!("cannot use {}", path.display()))
    }

    fn init(mut conn: Connection) -> Result<Db> {
        // The timer and an open TUI write at the same time
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch(ADD_FINISHED_AT)?;
            }
            1 => tx.execute_batch(ADD_FINISHED_AT)?,
            2 => {}
            v => anyhow::bail!("the database has version {v}, from a newer quota"),
        }
        tx.commit()?;
        Ok(Db(conn))
    }

    /// Reserves the next fetch, unless one was attempted less than `min_interval` seconds ago.
    /// Atomic, so two processes never fetch the same provider together.
    pub fn claim_fetch(&self, provider: Provider, now: i64, min_interval: i64) -> Result<bool> {
        let changed = self.0.execute(
            "INSERT INTO fetches (provider, attempted_at) VALUES (?1, ?2)
             ON CONFLICT (provider) DO UPDATE SET attempted_at = ?2, finished_at = NULL
             -- A time ahead of now comes from a clock that was set back
             WHERE attempted_at <= ?2 - ?3 OR attempted_at > ?2",
            params![provider.id(), now, min_interval],
        )?;
        Ok(changed == 1)
    }

    /// Ends a cancelled fetch. It still counts as an attempt: the provider may have been asked.
    pub fn end_cancelled_fetch(&self, provider: Provider) -> Result<()> {
        self.0.execute("UPDATE fetches SET finished_at = attempted_at WHERE provider = ?1", [provider.id()])?;
        Ok(())
    }

    pub fn save(&mut self, provider: Provider, at: i64, result: &Result<Vec<Window>, FetchError>) -> Result<()> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        match result {
            Ok(windows) => {
                for (position, w) in windows.iter().enumerate() {
                    tx.execute(
                        "INSERT OR REPLACE INTO samples
                         (provider, window, at, label, used_percent, duration_mins, resets_at, position)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            provider.id(),
                            w.id,
                            at,
                            w.label,
                            w.used,
                            w.duration_mins,
                            w.resets_at,
                            position as i64
                        ],
                    )?;
                }
                tx.execute(
                    "UPDATE fetches SET succeeded_at = ?2, finished_at = ?2, error = NULL WHERE provider = ?1",
                    params![provider.id(), at],
                )?;
            }
            Err(e) => {
                tx.execute(
                    "UPDATE fetches SET finished_at = ?2, error = ?3 WHERE provider = ?1",
                    params![provider.id(), at, e.message],
                )?;
                if let Some(raw) = &e.raw {
                    tx.execute(
                        "INSERT INTO unparsed (provider, at, error, raw) VALUES (?1, ?2, ?3, ?4)",
                        params![provider.id(), at, e.message, raw],
                    )?;
                    tx.execute(
                        "DELETE FROM unparsed WHERE provider = ?1 AND id NOT IN
                         (SELECT id FROM unparsed WHERE provider = ?1 ORDER BY id DESC LIMIT ?2)",
                        params![provider.id(), KEEP_UNPARSED],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn current(&self, provider: Provider) -> Result<Current> {
        let state = self
            .0
            .query_row(
                "SELECT attempted_at, finished_at, succeeded_at, error FROM fetches WHERE provider = ?1",
                [provider.id()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let (attempted_at, finished_at, succeeded_at, error) = state.unwrap_or_default();
        let windows = self
            .0
            .prepare(&format!("SELECT {WINDOW} FROM samples WHERE provider = ?1 AND at = ?2 ORDER BY position"))?
            .query_map(params![provider.id(), succeeded_at], window)?
            .collect::<Result<_, _>>()?;
        Ok(Current { provider, attempted_at, finished_at, succeeded_at, error, windows })
    }

    /// Every window sampled since `since`, with its latest values, including ones the
    /// provider no longer reports.
    pub fn windows_since(&self, provider: Provider, since: i64) -> Result<Vec<Window>> {
        let windows = self
            .0
            .prepare(&format!(
                "SELECT {WINDOW} FROM samples s WHERE provider = ?1 AND at >= ?2 AND at =
                 (SELECT max(at) FROM samples WHERE provider = s.provider AND window = s.window)
                 ORDER BY position, window"
            ))?
            .query_map(params![provider.id(), since], window)?
            .collect::<Result<_, _>>()?;
        Ok(windows)
    }

    pub fn points(&self, provider: Provider, window: &str, since: i64) -> Result<Vec<Point>> {
        let points = self
            .0
            .prepare(&format!(
                "SELECT {POINT} FROM samples WHERE provider = ?1 AND window = ?2 AND at >= ?3 ORDER BY at"
            ))?
            .query_map(params![provider.id(), window, since], point)?
            .collect::<Result<_, _>>()?;
        Ok(points)
    }

    pub fn last_point_before(&self, provider: Provider, window: &str, before: i64) -> Result<Option<Point>> {
        let sql = format!(
            "SELECT {POINT} FROM samples WHERE provider = ?1 AND window = ?2 AND at < ?3 ORDER BY at DESC LIMIT 1"
        );
        Ok(self.0.query_row(&sql, params![provider.id(), window, before], point).optional()?)
    }
}

const POINT: &str = "at, used_percent, resets_at";

fn point(r: &Row) -> rusqlite::Result<Point> {
    Ok(Point { at: r.get(0)?, used: r.get(1)?, resets_at: r.get(2)? })
}

const WINDOW: &str = "window, label, used_percent, duration_mins, resets_at";

fn window(r: &Row) -> rusqlite::Result<Window> {
    Ok(Window { id: r.get(0)?, label: r.get(1)?, used: r.get(2)?, duration_mins: r.get(3)?, resets_at: r.get(4)? })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn memory() -> Db {
        Db::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    pub fn week(used: f64) -> Window {
        Window { id: "week".into(), label: "Week".into(), used, duration_mins: Some(10080), resets_at: Some(900_000) }
    }

    #[test]
    fn a_failure_keeps_the_last_good_sample() {
        let mut db = memory();
        let p = Provider::Claude;
        assert!(db.claim_fetch(p, 1000, 60).unwrap());
        db.save(p, 1000, &Ok(vec![week(10.0)])).unwrap();
        assert!(db.claim_fetch(p, 2000, 60).unwrap());
        db.save(p, 2000, &Err(FetchError { message: "changed".into(), raw: Some("text".into()) })).unwrap();

        let c = db.current(p).unwrap();
        assert_eq!((c.attempted_at, c.succeeded_at, c.error.as_deref()), (Some(2000), Some(1000), Some("changed")));
        assert_eq!(c.windows, [week(10.0)]);
        let raw: String = db.0.query_row("SELECT raw FROM unparsed", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "text");

        db.save(p, 3000, &Ok(vec![week(12.0)])).unwrap();
        assert_eq!(db.current(p).unwrap().error, None);
        assert_eq!(db.points(p, "week", 0).unwrap().len(), 2);
    }

    #[test]
    fn a_version_1_database_keeps_its_samples() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO samples VALUES ('claude', 'week', 1000, 'Week', 10, 10080, 900000, 0);
             INSERT INTO fetches VALUES ('claude', 1000, 1000, NULL);",
        )
        .unwrap();
        let c = Db::init(conn).unwrap().current(Provider::Claude).unwrap();
        assert_eq!((c.finished_at, c.windows), (Some(1000), vec![week(10.0)]));
    }

    #[test]
    fn fetches_are_spaced_out_per_provider() {
        let db = memory();
        assert!(db.claim_fetch(Provider::Claude, 1000, 60).unwrap());
        db.end_cancelled_fetch(Provider::Claude).unwrap();
        assert_eq!(db.current(Provider::Claude).unwrap().finished_at, Some(1000));
        assert!(!db.claim_fetch(Provider::Claude, 1059, 60).unwrap());
        assert!(db.claim_fetch(Provider::Codex, 1059, 60).unwrap());
        assert!(db.claim_fetch(Provider::Claude, 1060, 60).unwrap());
        assert!(db.claim_fetch(Provider::Claude, 500, 60).unwrap(), "clock set back");
    }
}
