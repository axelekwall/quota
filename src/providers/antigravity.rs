//! `agy usage --json`, its documented command for scripts.

use crate::model::{Window, duration_label};
use crate::process::{Output, run};
use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::Deserialize;
use std::process::Command;

pub fn fetch() -> Result<Output> {
    run(
        // mise sets agy's version, and a timer has none of the shell's environment
        Command::new("agy").args(["usage", "--json"]).env("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),
        "",
        super::TIMEOUT,
        |_| false,
    )
}

#[derive(Deserialize)]
struct Reply {
    status: String,
    #[serde(default)]
    response: String,
    command: Option<CommandReply>,
}

#[derive(Deserialize)]
struct CommandReply {
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    name: String,
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    id: String,
    name: String,
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<Timestamp>,
}

pub fn parse(raw: &str) -> Result<Vec<Window>> {
    let reply: Reply = serde_json::from_str(raw.trim()).context("agy's usage report has changed")?;
    ensure!(reply.status == "SUCCESS", "agy: {} {}", reply.status, reply.response.trim());
    let groups = reply.command.context("agy's usage report has no quota data")?.data.groups;

    let mut windows = Vec::new();
    for group in groups {
        let scope = group.name.trim_end_matches(" Models").trim_end_matches(" models");
        for b in group.buckets {
            // agy leaves out empty fields, so a missing fraction may mean nothing is left.
            // The text report has the same number.
            let remaining = b
                .remaining_fraction
                .or_else(|| remaining_in_text(&reply.response, &group.name, &b.name))
                .with_context(|| format!("agy gives no remaining quota for {} {}", group.name, b.name))?;
            let duration_mins = match b.window.as_deref() {
                Some("weekly") => Some(10080),
                Some(w) => w.strip_suffix('h').and_then(|h| h.parse::<i64>().ok()).map(|h| h * 60),
                None => None,
            };
            let length = duration_mins.map_or(b.name, duration_label);
            windows.push(Window {
                id: b.id,
                label: format!("{length} · {scope}"),
                used: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                duration_mins,
                resets_at: b.reset_time.map(|t| t.as_second()),
            });
        }
    }
    Ok(windows)
}

/// `Gemini Models\tWeekly Limit Remaining\t100%\t2026-12-24T07:57:00Z`
fn remaining_in_text(text: &str, group: &str, bucket: &str) -> Option<f64> {
    text.lines().find_map(|line| match line.split('\t').collect::<Vec<_>>()[..] {
        [g, b, percent, ..] if g == group && b == bucket => {
            percent.trim().strip_suffix('%')?.parse::<f64>().ok().map(|p| p / 100.0)
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/antigravity.json");

    #[test]
    fn turns_remaining_into_used_and_allows_no_reset() {
        let w = parse(FIXTURE).unwrap();
        let labels: Vec<_> = w.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["Week · Gemini", "5h · Gemini", "Week · Claude and GPT", "5h · Claude and GPT"]);
        assert!((w[0].used - 0.474).abs() < 0.001);
        assert_eq!(w[1].duration_mins, Some(300));
        assert_eq!(w[0].resets_at, Some("2026-12-24T07:57:00Z".parse::<Timestamp>().unwrap().as_second()));
        assert_eq!(w[2].resets_at, None);
    }

    #[test]
    fn a_missing_fraction_comes_from_the_text_report() {
        let raw = FIXTURE
            .replace(r#""remaining_fraction":0.9952570796012878,"#, "")
            .replace(r"Gemini Models\tWeekly Limit Remaining\t100%", r"Gemini Models\tWeekly Limit Remaining\t0%");
        assert_eq!(parse(&raw).unwrap()[0].used, 100.0);
        assert!(parse(&raw.replace("0%", "?")).is_err());
    }
}
