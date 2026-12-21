use crate::db::{Current, Db};
use crate::model::Provider;
use crate::providers::FetchError;
use crate::{process, providers};
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

const INTERRUPTED: &str = "the last fetch was interrupted";
const CANCELLED: &str = "the last refresh was cancelled";

/// Claude is known to refuse usage requests that come too often.
pub const MIN_INTERVAL: i64 = 60;

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Fetches and saves one provider's quota, unless that was done within `MIN_INTERVAL`. When
/// another process is fetching it, waits for that instead.
/// A failed fetch is saved as the provider's error; only database trouble is returned.
pub fn refresh(path: &Path, provider: Provider) -> Result<()> {
    let mut db = Db::open(path)?;
    let failed = |message: &str| Err(FetchError { message: message.into(), raw: None });
    if let Some(claim) = db.claim_fetch(provider, now(), MIN_INTERVAL)? {
        let result = providers::fetch(provider, now());
        // It still counts as an attempt: the provider may have been asked
        let result = if process::cancelled() { failed(CANCELLED) } else { result };
        return db.save(provider, claim, now(), &result);
    }
    while is_running(&db.current(provider)?, now()) {
        if process::cancelled() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Some(claim) = db.open_claim(provider)? {
        // Checked again by its claim: a new fetch may have started since
        if !is_running(&db.current(provider)?, now()) {
            db.save(provider, claim, now(), &failed(INTERRUPTED))?;
        }
    }
    Ok(())
}

/// A process that died during its fetch counts as running only until the fetch would have ended.
fn is_running(c: &Current, now: i64) -> bool {
    let longest = providers::TIMEOUT.as_secs() as i64 + 5;
    c.attempted_at.is_some_and(|at| c.finished_at.is_none_or(|end| end < at) && (0..longest).contains(&(now - at)))
}

pub fn refresh_all(path: &Path) -> Result<()> {
    // Create the database before the threads share it
    Db::open(path)?;
    std::thread::scope(|s| {
        let threads = Provider::ALL.map(|p| s.spawn(move || refresh(path, p)));
        threads.into_iter().try_for_each(|t| t.join().expect("a fetch panicked"))
    })
}

pub fn current(db: &Db) -> Result<Vec<Current>> {
    Provider::ALL.into_iter().map(|p| db.current(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_that_died_is_reported() {
        let path = std::env::temp_dir().join(format!("quota-test-{}.db", std::process::id()));
        // Too long ago to be running, too recent to try again
        Db::open(&path).unwrap().claim_fetch(Provider::Claude, now() - 52, MIN_INTERVAL).unwrap();
        refresh(&path, Provider::Claude).unwrap();
        let error = Db::open(&path).unwrap().current(Provider::Claude).unwrap().error;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        assert_eq!(error.as_deref(), Some(INTERRUPTED));
    }

    #[test]
    fn a_fetch_is_running_until_it_ends_or_must_have_died() {
        let c = |attempted_at, finished_at| Current {
            provider: Provider::Claude,
            attempted_at,
            finished_at,
            succeeded_at: None,
            error: None,
            windows: Vec::new(),
        };
        assert!(!is_running(&c(None, None), 1000));
        assert!(is_running(&c(Some(1000), None), 1010));
        assert!(is_running(&c(Some(1000), Some(900)), 1010));
        assert!(!is_running(&c(Some(1000), Some(1003)), 1010));
        assert!(!is_running(&c(Some(1000), None), 1100));
    }
}
