//! Text shared by the plain output and the TUI.

use crate::db::{Current, Point};
use crate::model::{DAY, HOUR, Pace};
use jiff::Timestamp;
use jiff::tz::TimeZone;

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

pub fn span(seconds: i64) -> String {
    match seconds.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < HOUR => format!("{}m", s / 60),
        s if s < DAY => format!("{}h {:02}m", s / HOUR, s % HOUR / 60),
        s => format!("{}d {}h", s / DAY, s % DAY / HOUR),
    }
}

/// A local time, with only as much of the date as its distance from now needs.
pub fn clock(at: i64, now: i64, tz: &TimeZone) -> String {
    let local = |s| Timestamp::from_second(s).unwrap_or_default().to_zoned_datetime(tz.clone());
    let format = match (at - now).abs() {
        _ if local(at).date() == local(now).date() => "%H:%M",
        d if d < 6 * DAY => "%a %H:%M",
        _ => "%-d %b %H:%M",
    };
    local(at).strftime(format).to_string()
}

pub fn reset(resets_at: Option<i64>, now: i64, tz: &TimeZone) -> String {
    match resets_at {
        None => "—".into(),
        Some(at) if at <= now => "passed".into(),
        Some(at) => format!("{} ({})", span(at - now), clock(at, now, tz)),
    }
}

pub fn pace(pace: Pace, now: i64, tz: &TimeZone) -> String {
    match pace {
        Pace::Unknown => "—".into(),
        Pace::ResetPassed => "outdated".into(),
        Pace::Exhausted => "used up".into(),
        Pace::Ok { projected_percent } => format!("ok, {projected_percent:.0}% at reset"),
        Pace::RunsOut { at } => format!("runs out {}", clock(at, now, tz)),
    }
}

/// Right-aligned in five columns. Neither a little use nor a little left is rounded away.
pub fn percent(value: f64) -> String {
    let text = match value {
        v if v > 0.0 && v < 1.0 => "<1%".into(),
        v if v > 99.0 && v < 100.0 => ">99%".into(),
        v => format!("{v:.0}%"),
    };
    format!("{text:>5}")
}

pub fn bar(percent: f64, width: usize) -> String {
    let filled = (percent / 100.0 * width as f64).round() as usize;
    // Any use shows, and only a full quota fills the bar
    let filled = if percent > 0.0 { filled.max(1) } else { 0 };
    let filled = if percent < 100.0 { filled.min(width.saturating_sub(1)) } else { width };
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// The highest value in each of `width` equal parts of the time range, blank without samples.
pub fn sparkline(points: &[Point], from: i64, to: i64, width: usize) -> String {
    let mut peaks = vec![None::<f64>; width];
    for p in points.iter().filter(|p| p.at >= from && p.at <= to) {
        let i = ((p.at - from) as usize * width / (to - from).max(1) as usize).min(width - 1);
        peaks[i] = Some(peaks[i].map_or(p.used, |v| v.max(p.used)));
    }
    peaks.into_iter().map(|p| p.map_or(' ', |v| BLOCKS[((v / 100.0 * 8.0) as usize).min(7)])).collect()
}

/// Why a provider's numbers are missing or old.
pub fn problem(c: &Current, now: i64) -> Option<String> {
    match (&c.error, c.succeeded_at) {
        (None, None) => Some("no data yet".into()),
        (None, Some(_)) => None,
        (Some(e), None) => Some(e.clone()),
        (Some(e), Some(at)) => Some(format!("{e} (showing data from {} ago)", span(now - at))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_and_sparklines_scale_to_their_width() {
        assert_eq!(bar(0.0, 4), "░░░░");
        assert_eq!(bar(0.4, 4), "█░░░");
        assert_eq!(bar(99.0, 4), "███░");
        assert_eq!(bar(100.0, 4), "████");
        assert_eq!([percent(0.4), percent(99.6), percent(100.0)], ["  <1%", " >99%", " 100%"]);
        let points = [(0, 0.0), (10, 50.0), (100, 100.0)].map(|(at, used)| Point { at, used, resets_at: None });
        assert_eq!(sparkline(&points, 0, 100, 4), "▅  █");
    }

    #[test]
    fn times_show_only_the_date_parts_they_need() {
        let now = 20 * HOUR;
        assert_eq!(clock(now + HOUR, now, &TimeZone::UTC), "21:00");
        assert_eq!(clock(now + 5 * HOUR, now, &TimeZone::UTC), "Fri 01:00");
        assert_eq!(clock(now + 8 * DAY, now, &TimeZone::UTC), "9 Jan 20:00");
        assert_eq!(reset(Some(now + 90 * 60), now, &TimeZone::UTC), "1h 30m (21:30)");
    }
}
