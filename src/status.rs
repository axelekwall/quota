use crate::db::Current;
use crate::format;
use crate::model::Pace;
use anyhow::Result;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

pub fn text(all: &[Current], now: i64, tz: &TimeZone) -> String {
    let widest = all.iter().flat_map(|c| &c.windows).map(|w| w.label.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (i, c) in all.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out += &format!("{}\n", c.provider.name());
        if let Some(problem) = format::problem(c, now) {
            out += &format!("  ! {problem}\n");
        }
        for w in &c.windows {
            let line = format!(
                "  {:<widest$}  {} {}  resets {:<22}  {}",
                w.label,
                format::bar(w.used, 20),
                format::percent(w.used),
                format::reset(w.resets_at, now, tz),
                format::pace(w.pace(c.succeeded_at.unwrap_or(now), now), now, tz),
            );
            out += line.trim_end();
            out.push('\n');
        }
    }
    out
}

pub fn json(all: &[Current], now: i64) -> Result<String> {
    let time = |at: Option<i64>| at.and_then(|s| Timestamp::from_second(s).ok()).map(|t| t.to_string());
    let providers: Vec<Value> = all
        .iter()
        .map(|c| {
            let windows: Vec<Value> = c
                .windows
                .iter()
                .map(|w| {
                    let pace = match w.pace(c.succeeded_at.unwrap_or(now), now) {
                        Pace::RunsOut { at } => json!({ "state": "runs_out", "at": time(Some(at)) }),
                        pace => json!(pace),
                    };
                    json!({
                        "id": w.id,
                        "label": w.label,
                        "used_percent": w.used,
                        "duration_mins": w.duration_mins,
                        "resets_at": time(w.resets_at),
                        "pace": pace,
                    })
                })
                .collect();
            json!({
                "provider": c.provider.id(),
                "sampled_at": time(c.succeeded_at),
                "error": c.error,
                "windows": windows,
            })
        })
        .collect();
    Ok(serde_json::to_string_pretty(&json!({ "providers": providers }))? + "\n")
}
