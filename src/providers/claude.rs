//! `claude -p "/usage"` prints text meant for people. It uses no quota.

use crate::model::{HOUR, Window};
use crate::process::{Output, run};
use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use std::process::Command;

pub fn fetch() -> Result<Output> {
    run(
        Command::new("claude").args([
            "-p",
            "/usage",
            "--output-format",
            "json",
            // Without this every call leaves a session file behind
            "--no-session-persistence",
            // Skips hooks, plugins and MCP servers
            "--safe-mode",
        ]),
        "",
        super::TIMEOUT,
        |_| false,
    )
}

pub fn parse(raw: &str, now: i64) -> Result<Vec<Window>> {
    let reply: serde_json::Value = serde_json::from_str(raw.trim()).context("claude did not print JSON")?;
    let text = reply["result"].as_str().context("claude's reply has no result")?;
    let first_line = text.lines().next().unwrap_or_default();
    ensure!(reply["is_error"] != true, "claude: {first_line}");

    let windows = text
        .lines()
        // The breakdown below this heading has percentages that are not quotas
        .take_while(|l| !l.starts_with("What's contributing"))
        .filter(|l| l.contains("% used"))
        .map(|l| parse_line(l, now).with_context(|| format!("cannot read claude's line \"{l}\"")))
        .collect::<Result<Vec<_>>>()?;
    ensure!(!windows.is_empty(), "claude reported no quota: {first_line}");
    Ok(windows)
}

/// `Current week (Fable): 14% used · resets Dec 23, 6pm (Europe/Stockholm)`
fn parse_line(line: &str, now: i64) -> Result<Window> {
    let (name, rest) = line.split_once(':').context("no name")?;
    let (percent, _) = rest.split_once("% used").context("no percentage")?;
    let used: f64 = percent.trim().parse().context("bad percentage")?;
    let resets_at = rest
        .split('·')
        .find_map(|part| part.trim().strip_prefix("resets "))
        .map(|reset| parse_reset(reset, now).with_context(|| format!("unknown reset time \"{reset}\"")))
        .transpose()?;

    let name = name.trim();
    let lower = name.to_lowercase();
    let (id, label, duration_mins) = if lower == "current session" {
        ("session".to_owned(), "5h".to_owned(), Some(300))
    } else if let Some(scope) = lower.strip_prefix("current week") {
        let scope = scope.trim().trim_matches(['(', ')']);
        if scope.is_empty() || scope == "all models" {
            ("week".to_owned(), "Week".to_owned(), Some(10080))
        } else {
            let shown = name["current week".len()..].trim().trim_matches(['(', ')']);
            (format!("week-{}", scope.replace(' ', "-")), format!("Week · {shown}"), Some(10080))
        }
    } else {
        (lower.replace(' ', "-"), name.to_owned(), None)
    };
    Ok(Window { id, label, used, duration_mins, resets_at })
}

/// `Dec 23, 6pm (Europe/Stockholm)`, or only a time when the reset is within a day.
/// The year is never given, so this is the first match from now on. Claude rounds the time,
/// so a match up to an hour ago still counts as now.
fn parse_reset(text: &str, now: i64) -> Result<i64> {
    let (when, zone) = text.split_once('(').context("no time zone")?;
    let tz = TimeZone::get(zone.trim().trim_end_matches(')'))?;
    let earliest = Timestamp::from_second(now - HOUR)?;
    let today = earliest.to_zoned_datetime(tz.clone()).date();

    let when = when.replace(',', " ").replace(" at ", " ");
    let (candidates, time): (Vec<Date>, &str) = match when.split_whitespace().collect::<Vec<_>>()[..] {
        [time] => (vec![today, today.tomorrow()?], time),
        [month, day, time] => {
            let month = month_number(month)?;
            let day = day.parse()?;
            let dates = [today.year(), today.year() + 1].into_iter().filter_map(|y| Date::new(y, month, day).ok());
            (dates.collect(), time)
        }
        _ => bail!("unknown format"),
    };
    let time = parse_time(time)?;
    for date in candidates {
        let at = date.to_datetime(time).to_zoned_datetime(tz.clone())?.timestamp();
        if at >= earliest {
            return Ok(at.as_second());
        }
    }
    bail!("no such date ahead")
}

fn month_number(name: &str) -> Result<i8> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let name = name.to_lowercase();
    let index = MONTHS.iter().position(|m| name.starts_with(m)).context("unknown month")?;
    Ok(index as i8 + 1)
}

/// `6pm`, `6:30pm` or `18:30`
fn parse_time(text: &str) -> Result<Time> {
    let lower = text.to_lowercase();
    let (digits, pm) = match (lower.strip_suffix("am"), lower.strip_suffix("pm")) {
        (Some(d), _) => (d, Some(false)),
        (_, Some(d)) => (d, Some(true)),
        _ => (lower.as_str(), None),
    };
    let (hour, minute) = digits.split_once(':').unwrap_or((digits, "0"));
    let hour: i8 = hour.parse()?;
    let hour = match pm {
        None => hour,
        Some(pm) => hour % 12 + if pm { 12 } else { 0 },
    };
    Ok(Time::new(hour, minute.parse()?, 0, 0)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        s.parse::<Timestamp>().unwrap().as_second()
    }

    #[test]
    fn reads_the_windows_and_not_the_breakdown() {
        let raw = include_str!("../../tests/fixtures/claude.json");
        let w = parse(raw, at("2026-12-21T22:00:00Z")).unwrap();
        let summary: Vec<_> = w.iter().map(|w| (w.id.as_str(), w.label.as_str(), w.used, w.duration_mins)).collect();
        assert_eq!(
            summary,
            [
                ("session", "5h", 11.0, Some(300)),
                ("week", "Week", 25.0, Some(10080)),
                ("week-fable", "Week · Fable", 14.0, Some(10080)),
            ]
        );
        assert_eq!(w[0].resets_at, Some(at("2026-12-22T01:00:00Z")));
        assert_eq!(w[1].resets_at, Some(at("2026-12-23T17:00:00Z")));
    }

    #[test]
    fn reset_times_without_a_year_or_date_are_the_next_ones() {
        let now = at("2026-12-30T12:00:00Z");
        assert_eq!(parse_reset("Jan 2, 6:30pm (Europe/Stockholm)", now).unwrap(), at("2027-01-02T17:30:00Z"));
        assert_eq!(parse_reset("2am (Europe/Stockholm)", now).unwrap(), at("2026-12-31T01:00:00Z"));
        assert_eq!(parse_reset("12am (UTC)", now).unwrap(), at("2026-12-31T00:00:00Z"));
        // Rounded down to an hour that has just passed: now, not next year
        assert_eq!(parse_reset("Dec 30, 12pm (UTC)", now + 60).unwrap(), now);
    }

    #[test]
    fn text_without_quotas_is_an_error_that_shows_it() {
        let err = parse(r#"{"is_error":false,"result":"Not signed in"}"#, 0).unwrap_err();
        assert_eq!(err.to_string(), "claude reported no quota: Not signed in");
        assert!(parse(r#"{"result":"Current session: 5% used · resets soon"}"#, 0).is_err());
    }
}
