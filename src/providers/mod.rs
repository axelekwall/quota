//! Each provider has a `fetch` that runs its CLI and a `parse` for what the CLI printed.

mod antigravity;
mod claude;
mod codex;

use crate::model::{Provider, Window};
use crate::process::Output;
use anyhow::Result;
use std::time::Duration;

/// The longest a fetch can take.
pub const TIMEOUT: Duration = Duration::from_secs(45);

pub struct FetchError {
    pub message: String,
    /// What the CLI printed, when that is what could not be understood.
    pub raw: Option<String>,
}

pub fn fetch(provider: Provider, now: i64) -> Result<Vec<Window>, FetchError> {
    let Output { stdout: raw, failure } = match provider {
        Provider::Claude => claude::fetch(),
        Provider::Codex => codex::fetch(),
        Provider::Antigravity => antigravity::fetch(),
    }
    .map_err(|e| FetchError { message: format!("{e:#}"), raw: None })?;
    // Parsed first: what a failing CLI printed explains more than its exit status
    let windows = parse(provider, &raw, now).map_err(|e| FetchError { message: format!("{e:#}"), raw: Some(raw) })?;
    match failure {
        Some(message) => Err(FetchError { message, raw: None }),
        None => Ok(windows),
    }
}

fn parse(provider: Provider, raw: &str, now: i64) -> Result<Vec<Window>> {
    let windows = match provider {
        Provider::Claude => claude::parse(raw, now),
        Provider::Codex => codex::parse(raw),
        Provider::Antigravity => antigravity::parse(raw),
    }?;
    anyhow::ensure!(!windows.is_empty(), "the CLI reported no quota windows");
    Ok(windows)
}
