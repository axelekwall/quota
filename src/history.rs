use crate::db::{Db, Point};
use crate::format;
use crate::model::{DAY, Provider, Window};
use anyhow::Result;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::Serialize;

/// A fall of at least this many points is a reset; a smaller one is rounding by the provider.
const RESET_DROP: f64 = 3.0;

#[derive(Debug, PartialEq, Serialize)]
pub struct Day {
    pub date: Date,
    /// The highest level seen.
    pub peak_percent: f64,
    /// Points of the quota used during the day, across resets.
    pub used_points: f64,
    pub samples: usize,
}

#[derive(Serialize)]
struct Series {
    provider: &'static str,
    window: String,
    label: String,
    days: Vec<Day>,
}

pub fn by_day(points: &[Point], tz: &TimeZone) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut previous: Option<f64> = None;
    for p in points {
        let date = Timestamp::from_second(p.at).unwrap_or_default().to_zoned_datetime(tz.clone()).date();
        let used = match previous {
            None => 0.0,
            Some(before) if p.used >= before => p.used - before,
            Some(before) if before - p.used >= RESET_DROP => p.used,
            Some(_) => 0.0,
        };
        previous = Some(p.used);
        match days.last_mut().filter(|d| d.date == date) {
            Some(d) => {
                d.peak_percent = d.peak_percent.max(p.used);
                d.used_points += used;
                d.samples += 1;
            }
            None => days.push(Day { date, peak_percent: p.used, used_points: used, samples: 1 }),
        }
    }
    days
}

/// Midnight at the start of the range, so that its first day is complete.
fn start_of_range(now: i64, days: u32, tz: &TimeZone) -> Result<i64> {
    let first = Timestamp::from_second(now - i64::from(days.saturating_sub(1)) * DAY)?.to_zoned_datetime(tz.clone());
    Ok(first.start_of_day()?.timestamp().as_second())
}

fn series(db: &Db, provider: Option<Provider>, since: i64, tz: &TimeZone) -> Result<Vec<(Provider, Window, Vec<Day>)>> {
    let mut all = Vec::new();
    for p in Provider::ALL.into_iter().filter(|p| provider.is_none_or(|only| only == *p)) {
        for w in db.windows_since(p, since)? {
            let days = by_day(&db.points(p, &w.id, since)?, tz);
            all.push((p, w, days));
        }
    }
    Ok(all)
}

pub fn render(db: &Db, provider: Option<Provider>, days: u32, json: bool, now: i64, tz: &TimeZone) -> Result<String> {
    let all = series(db, provider, start_of_range(now, days, tz)?, tz)?;
    if json {
        let all: Vec<_> = all
            .into_iter()
            .map(|(p, w, days)| Series { provider: p.id(), window: w.id, label: w.label, days })
            .collect();
        return Ok(serde_json::to_string_pretty(&all)? + "\n");
    }
    if all.is_empty() {
        return Ok("No samples in this period. Run `quota record` to take one.\n".into());
    }
    let mut out = String::new();
    for (i, (p, w, days)) in all.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out += &format!("{} {}\n", p.name(), w.label);
        out += "  Day         Peak                             Used  Samples\n";
        for d in days {
            out += &format!(
                "  {}  {} {}  {:>5.0} pts  {:>7}\n",
                d.date.strftime("%a %d %b"),
                format::bar(d.peak_percent, 20),
                format::percent(d.peak_percent),
                d.used_points,
                d.samples
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_is_counted_across_resets_but_not_rounding() {
        let points: Vec<_> =
            [(0, 40.0), (100, 60.0), (200, 59.0), (300, 5.0), (DAY, 8.0)].map(|(at, used)| Point { at, used }).to_vec();
        let days = by_day(&points, &TimeZone::UTC);
        assert_eq!(days.len(), 2);
        assert_eq!((days[0].peak_percent, days[0].used_points, days[0].samples), (60.0, 25.0, 4));
        assert_eq!((days[1].peak_percent, days[1].used_points), (8.0, 3.0));
    }
}
