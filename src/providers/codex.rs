//! `codex app-server` speaks JSON-RPC over stdio, one message per line.

use crate::model::{Window, duration_label};
use crate::process::{Output, run};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::Command;

const REQUESTS: &str = concat!(
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"quota","version":""#,
    env!("CARGO_PKG_VERSION"),
    r#""}}}"#,
    "\n",
    r#"{"method":"initialized"}"#,
    "\n",
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
    "\n",
);

pub fn fetch() -> Result<Output> {
    let out = run(Command::new("codex").arg("app-server"), REQUESTS, super::TIMEOUT, is_answer)?;
    // Notifications come in between; only the answer is worth keeping
    let answer = out
        .stdout
        .lines()
        .find(|l| is_answer(l))
        .with_context(|| out.failure.clone().unwrap_or_else(|| "codex ended without answering".into()))?;
    Ok(Output { stdout: answer.to_owned(), failure: None })
}

/// The rate limits, or the failure of either request.
fn is_answer(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|m| m["id"] == 2 || (m["id"] == 1 && m.get("error").is_some()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    rate_limits: Snapshot,
    rate_limits_by_limit_id: Option<BTreeMap<String, Snapshot>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    limit_id: Option<String>,
    limit_name: Option<String>,
    primary: Option<Limit>,
    secondary: Option<Limit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limit {
    used_percent: f64,
    window_duration_mins: Option<i64>,
    resets_at: Option<i64>,
}

pub fn parse(raw: &str) -> Result<Vec<Window>> {
    let mut answer: Value = serde_json::from_str(raw)?;
    if let Some(error) = answer.get("error") {
        bail!("codex: {}", error["message"].as_str().unwrap_or("unknown error"));
    }
    let limits: Limits = serde_json::from_value(answer["result"].take()).context("codex's rate limits have changed")?;
    let snapshots = match limits.rate_limits_by_limit_id {
        Some(by_id) if !by_id.is_empty() => {
            by_id.into_iter().map(|(id, s)| Snapshot { limit_id: s.limit_id.or(Some(id)), ..s }).collect()
        }
        _ => vec![limits.rate_limits],
    };

    let mut windows = Vec::new();
    for s in snapshots {
        let limit_id = s.limit_id.unwrap_or_else(|| "codex".into());
        let scope = (limit_id != "codex").then(|| s.limit_name.unwrap_or_else(|| limit_id.clone()));
        // A window's slot depends on the plan, so its length names it
        for (slot, limit) in [("primary", s.primary), ("secondary", s.secondary)] {
            let Some(limit) = limit else { continue };
            let length = limit.window_duration_mins.map_or(slot.to_owned(), duration_label);
            windows.push(Window {
                id: format!("{limit_id}-{}", length.to_lowercase()),
                label: scope.as_ref().map_or(length.clone(), |scope| format!("{length} · {scope}")),
                used: limit.used_percent,
                duration_mins: limit.window_duration_mins,
                resets_at: limit.resets_at,
            });
        }
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_window_by_its_length_not_its_slot() {
        let w = parse(include_str!("../../tests/fixtures/codex.json")).unwrap();
        assert_eq!(
            w,
            [Window {
                id: "codex-week".into(),
                label: "Week".into(),
                used: 10.0,
                duration_mins: Some(10080),
                resets_at: Some(1798369164),
            }]
        );
    }

    #[test]
    fn reads_every_limit_and_reports_rpc_errors() {
        let raw = r#"{"id":2,"result":{"rateLimits":{},"rateLimitsByLimitId":{
            "codex":{"limitId":"codex","primary":{"usedPercent":1,"windowDurationMins":300},"secondary":{"usedPercent":2,"windowDurationMins":10080}},
            "extra":{"limitName":"Extra","primary":{"usedPercent":3,"windowDurationMins":10080}}}}}"#;
        let labels: Vec<_> = parse(raw).unwrap().into_iter().map(|w| w.label).collect();
        assert_eq!(labels, ["5h", "Week", "Week · Extra"]);
        let err = parse(r#"{"id":2,"error":{"code":-1,"message":"login required"}}"#).unwrap_err();
        assert_eq!(err.to_string(), "codex: login required");
    }
}
