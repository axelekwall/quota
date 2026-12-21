use crate::db::{Current, Db};
use crate::model::Provider;
use crate::providers;
use anyhow::Result;
use std::path::Path;

/// Claude is known to refuse usage requests that come too often.
pub const MIN_INTERVAL: i64 = 60;

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Fetches and saves one provider's quota, unless that was done within `MIN_INTERVAL`.
/// A failed fetch is saved as the provider's error; only database trouble is returned.
pub fn refresh(path: &Path, provider: Provider) -> Result<()> {
    let mut db = Db::open(path)?;
    if !db.claim_fetch(provider, now(), MIN_INTERVAL)? {
        return Ok(());
    }
    let result = providers::fetch(provider, now());
    db.save(provider, now(), &result)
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
