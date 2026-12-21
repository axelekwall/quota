mod db;
mod format;
mod history;
mod model;
mod process;
mod providers;
mod service;
mod status;
mod tui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use db::{Current, Db};
use jiff::tz::TimeZone;
use model::Provider;
use std::io::Write;
use std::process::ExitCode;

/// Quota of the Claude, Codex and Antigravity subscriptions. Without a command it opens the TUI.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch the quotas and print them
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Fetch the quotas and save them, printing only errors; for a timer
    Record,
    /// Print past use per day
    History {
        /// claude, codex or antigravity; all when left out
        provider: Option<Provider>,
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..=3650))]
        days: u32,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("quota: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let path = db::default_path()?;
    let tz = TimeZone::system();
    if !matches!(cli.command, Some(Command::History { .. })) {
        process::cancel_on_signals()?;
    }
    match cli.command {
        None => tui::run(&path, tz)?,
        Some(Command::Status { json }) => {
            service::refresh_all(&path)?;
            if process::cancelled() {
                return Ok(ExitCode::from(130));
            }
            let all = service::current(&Db::open(&path)?)?;
            let now = service::now();
            print(&if json { status::json(&all, now)? } else { status::text(&all, now, &tz) })?;
            return Ok(exit_code(&all));
        }
        Some(Command::Record) => {
            service::refresh_all(&path)?;
            if process::cancelled() {
                return Ok(ExitCode::from(130));
            }
            let all = service::current(&Db::open(&path)?)?;
            for c in &all {
                if let Some(e) = &c.error {
                    eprintln!("quota: {}: {e}", c.provider.id());
                }
            }
            return Ok(exit_code(&all));
        }
        Some(Command::History { provider, days, json }) => {
            print(&history::render(&Db::open(&path)?, provider, days, json, service::now(), &tz)?)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// One broken provider is reported but is not a failure while another works.
fn exit_code(all: &[Current]) -> ExitCode {
    if all.iter().all(|c| c.error.is_some() || c.succeeded_at.is_none()) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// A closed pipe, as with `quota history | head`, is not an error.
fn print(text: &str) -> Result<()> {
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}
