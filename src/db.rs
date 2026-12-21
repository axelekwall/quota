//! The history: one row per quota window per sample.

use crate::model::{Provider, Window};
use crate::providers::FetchError;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::fs::{OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

/// The right to end one fetch: the time it was attempted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Claim(i64);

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

/// Creates the file for the owner only, and closes an existing one to others. SQLite gives
/// its -wal and -shm files the database's permissions.
///
/// An existing file must not be opened here: closing any descriptor of it releases the POSIX
/// locks of every SQLite connection to it in this process.
///
/// Returns the file's absolute path without symlinks: SQLite names the other files after it,
/// and can mistake a relative one that starts with `file:` for a URI.
fn make_private(path: &Path) -> std::io::Result<PathBuf> {
    match OpenOptions::new().create_new(true).write(true).mode(0o600).open(path) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let real = match path.canonicalize() {
        // A symlink to a file that is not there yet
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let target = path.read_link()?;
            return make_private(&path.parent().unwrap_or(Path::new("")).join(target));
        }
        real => real?,
    };
    for suffix in ["", "-wal", "-shm"] {
        let mut file = real.as_os_str().to_owned();
        file.push(suffix);
        // Only regular files: a wrong path may name a folder, or a link to something else
        if std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o077 != 0) {
            // Fails only for another user's file, which is theirs to protect
            let _ = std::fs::set_permissions(&file, Permissions::from_mode(0o600));
        }
    }
    Ok(real)
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let real = make_private(path).with_context(|| format!("cannot create {}", path.display()))?;
        let conn = Connection::open(real).with_context(|| format!("cannot open {}", path.display()))?;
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
    /// Atomic, so two processes never fetch the same provider together. The result is saved
    /// with the returned claim.
    pub fn claim_fetch(&self, provider: Provider, now: i64, min_interval: i64) -> Result<Option<Claim>> {
        let changed = self.0.execute(
            "INSERT INTO fetches (provider, attempted_at) VALUES (?1, ?2)
             ON CONFLICT (provider) DO UPDATE SET attempted_at = ?2, finished_at = NULL
             -- A time ahead of now comes from a clock that was set back
             WHERE attempted_at <= ?2 - ?3 OR attempted_at > ?2",
            params![provider.id(), now, min_interval],
        )?;
        Ok((changed == 1).then_some(Claim(now)))
    }

    /// The claim of a fetch that has not ended.
    pub fn open_claim(&self, provider: Provider) -> Result<Option<Claim>> {
        let sql = "SELECT attempted_at FROM fetches WHERE provider = ?1 AND finished_at IS NULL";
        Ok(self.0.query_row(sql, [provider.id()], |r| r.get(0).map(Claim)).optional()?)
    }

    /// Ends the claimed fetch with its result. Does nothing when that fetch has already ended
    /// or another one has taken its place.
    pub fn save(
        &mut self,
        provider: Provider,
        claim: Claim,
        at: i64,
        result: &Result<Vec<Window>, FetchError>,
    ) -> Result<()> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let error = result.as_ref().err().map(|e| &e.message);
        let changed = tx.execute(
            "UPDATE fetches SET finished_at = ?3, error = ?4, succeeded_at = iif(?4 IS NULL, ?3, succeeded_at)
             WHERE provider = ?1 AND attempted_at = ?2 AND finished_at IS NULL",
            params![provider.id(), claim.0, at, error],
        )?;
        if changed == 0 {
            return Ok(());
        }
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
            }
            Err(FetchError { message, raw: Some(raw) }) => {
                tx.execute(
                    "INSERT INTO unparsed (provider, at, error, raw) VALUES (?1, ?2, ?3, ?4)",
                    params![provider.id(), at, message, raw],
                )?;
                tx.execute(
                    "DELETE FROM unparsed WHERE provider = ?1 AND id NOT IN
                     (SELECT id FROM unparsed WHERE provider = ?1 ORDER BY id DESC LIMIT ?2)",
                    params![provider.id(), KEEP_UNPARSED],
                )?;
            }
            Err(_) => {}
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

    /// Claims and saves in one go.
    pub fn record(db: &mut Db, p: Provider, at: i64, result: Result<Vec<Window>, FetchError>) {
        let claim = db.claim_fetch(p, at, 0).unwrap().unwrap();
        db.save(p, claim, at, &result).unwrap();
    }

    #[test]
    fn a_failure_keeps_the_last_good_sample() {
        let mut db = memory();
        let p = Provider::Claude;
        record(&mut db, p, 1000, Ok(vec![week(10.0)]));
        record(&mut db, p, 2000, Err(FetchError { message: "changed".into(), raw: Some("text".into()) }));

        let c = db.current(p).unwrap();
        assert_eq!((c.attempted_at, c.succeeded_at, c.error.as_deref()), (Some(2000), Some(1000), Some("changed")));
        assert_eq!(c.windows, [week(10.0)]);
        let raw: String = db.0.query_row("SELECT raw FROM unparsed", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "text");

        record(&mut db, p, 3000, Ok(vec![week(12.0)]));
        assert_eq!(db.current(p).unwrap().error, None);
        assert_eq!(db.points(p, "week", 0).unwrap().len(), 2);
    }

    #[test]
    fn a_fetch_can_end_only_itself() {
        let mut db = memory();
        let p = Provider::Claude;
        let old = db.claim_fetch(p, 1000, 60).unwrap().unwrap();
        let new = db.claim_fetch(p, 1060, 60).unwrap().unwrap();
        db.save(p, old, 1061, &Ok(vec![week(99.0)])).unwrap();
        assert_eq!(db.open_claim(p).unwrap(), Some(new));
        db.save(p, new, 1062, &Ok(vec![week(10.0)])).unwrap();
        assert_eq!(db.open_claim(p).unwrap(), None);
        assert_eq!(db.points(p, "week", 0).unwrap().len(), 1);
    }

    #[test]
    fn the_database_is_private_also_when_it_was_not() {
        let dir = std::env::temp_dir().join(format!("quota-private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, link) = (dir.join("quota.db"), dir.join("link.db"));
        std::os::unix::fs::symlink("quota.db", &link).unwrap();
        let first = Db::open(&link).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let file = format!("{}{suffix}", path.display());
            std::fs::set_permissions(file, Permissions::from_mode(0o644)).unwrap();
        }
        let db = Db::open(&link).unwrap();
        let modes: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|f| std::fs::metadata(f.unwrap().path()).unwrap().permissions().mode() & 0o777)
            .collect();
        drop((first, db));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(modes, [0o600; 4], "the database, the link to it, -wal and -shm");
    }

    #[test]
    fn a_folder_given_as_the_database_keeps_its_permissions() {
        let dir = std::env::temp_dir().join(format!("quota-folder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        let opened = Db::open(&dir).is_ok();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((opened, mode), (false, 0o755));
    }

    #[test]
    fn opening_again_keeps_the_locks_of_an_open_connection() {
        let path = std::env::temp_dir().join(format!("quota-locks-{}.db", std::process::id()));
        let db = Db::open(&path).unwrap();
        // In WAL mode the main file is locked only while exclusive; a rollback journal shows it
        db.0.pragma_update(None, "journal_mode", "DELETE").unwrap();
        db.0.execute_batch("BEGIN EXCLUSIVE").unwrap();
        make_private(&path).unwrap();
        // Locks do not conflict within a process, so a forked child has to look
        let file = std::fs::File::open(&path).unwrap();
        let locked = unsafe {
            let child = libc::fork();
            if child == 0 {
                let mut lock: libc::flock = std::mem::zeroed();
                lock.l_type = libc::F_WRLCK as _;
                lock.l_whence = libc::SEEK_SET as _;
                libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&file), libc::F_GETLK, &mut lock);
                libc::_exit((lock.l_type != libc::F_UNLCK as libc::c_short) as i32);
            }
            let mut status = 0;
            libc::waitpid(child, &mut status, 0);
            libc::WEXITSTATUS(status) == 1
        };
        drop((file, db));
        std::fs::remove_file(&path).unwrap();
        assert!(locked);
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
        let claims = |p, now| db.claim_fetch(p, now, 60).unwrap().is_some();
        assert!(claims(Provider::Claude, 1000));
        assert!(!claims(Provider::Claude, 1059));
        assert!(claims(Provider::Codex, 1059));
        assert!(claims(Provider::Claude, 1060));
        assert!(claims(Provider::Claude, 500), "clock set back");
    }
}
