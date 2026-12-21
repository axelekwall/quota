use crate::db::{Current, Db};
use crate::model::Provider;
use crate::{process, providers};
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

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
    if !db.claim_fetch(provider, now(), MIN_INTERVAL)? {
        while is_running(&db.current(provider)?, now()) && !process::cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        return Ok(());
    }
    let result = providers::fetch(provider, now());
    if process::cancelled() {
        return db.end_cancelled_fetch(provider);
    }
    db.save(provider, now(), &result)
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
