use crate::db::{Db, Point};
use crate::format;
use crate::model::{HOUR, Provider, Window};
use anyhow::Result;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::Serialize;

/// A fall of at least this many points is a reset, also when it comes before the reset time
/// (providers grant those). A smaller one is rounding by the provider.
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

fn was_reset(before: &Point, after: &Point) -> bool {
    // Claude rounds its reset time, so passing it proves nothing until a new one is given
    let passed = before.resets_at.is_some_and(|r| r <= after.at && after.resets_at.is_none_or(|new| new - r > HOUR));
    passed || before.used - after.used >= RESET_DROP
}

/// `before` is the last sample ahead of `points`, to count the first day's use from.
pub fn by_day(before: Option<Point>, points: &[Point], tz: &TimeZone) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut previous = before;
    // The highest level since the last reset, so that coming back from a rounding dip is not use
    let mut level = before.map(|p| p.used);
    for p in points {
        let date = Timestamp::from_second(p.at).unwrap_or_default().to_zoned_datetime(tz.clone()).date();
        if previous.is_some_and(|before| was_reset(&before, p)) {
            level = Some(0.0);
        }
        let used = (p.used - level.unwrap_or(p.used)).max(0.0);
        level = Some(level.map_or(p.used, |l| l.max(p.used)));
        previous = Some(*p);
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
    let today = Timestamp::from_second(now)?.to_zoned_datetime(tz.clone()).date();
    let first = today.checked_sub(i64::from(days.saturating_sub(1)).days())?;
    Ok(first.to_zoned_datetime(tz.clone())?.start_of_day()?.timestamp().as_second())
}

fn series(db: &Db, provider: Option<Provider>, since: i64, tz: &TimeZone) -> Result<Vec<(Provider, Window, Vec<Day>)>> {
    let mut all = Vec::new();
    for p in Provider::ALL.into_iter().filter(|p| provider.is_none_or(|only| only == *p)) {
        for w in db.windows_since(p, since)? {
            let days = by_day(db.last_point_before(p, &w.id, since)?, &db.points(p, &w.id, since)?, tz);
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
    use crate::model::DAY;

    fn point(at: i64, used: f64, resets_at: i64) -> Point {
        Point { at, used, resets_at: Some(resets_at) }
    }

    #[test]
    fn use_is_counted_across_resets_but_not_rounding() {
        let far = 30 * DAY;
        let points = [(0, 40.0), (100, 60.0), (200, 59.0), (250, 60.0), (300, 5.0), (DAY, 8.0)]
            .map(|(at, used)| point(at, used, far));
        let days = by_day(None, &points, &TimeZone::UTC);
        assert_eq!(days.len(), 2);
        assert_eq!((days[0].peak_percent, days[0].used_points, days[0].samples), (60.0, 25.0, 5));
        assert_eq!((days[1].peak_percent, days[1].used_points), (8.0, 3.0));
    }

    #[test]
    fn a_passed_reset_counts_even_when_the_level_rose() {
        let before = point(900, 10.0, 1000);
        let used = |after| by_day(Some(before), &[after], &TimeZone::UTC)[0].used_points;
        assert_eq!(used(point(1800, 15.0, 1000 + 5 * HOUR)), 15.0);
        assert_eq!(used(point(1800, 15.0, 1000)), 5.0, "the same reset time, rounded");
    }

    #[test]
    fn the_first_day_counts_from_the_sample_before_it() {
        let days = by_day(Some(point(-300, 10.0, DAY)), &[point(600, 30.0, DAY)], &TimeZone::UTC);
        assert_eq!((days.len(), days[0].used_points, days[0].samples), (1, 20.0, 1));
    }

    #[test]
    fn ranges_are_calendar_days_across_a_clock_change() {
        let tz = TimeZone::get("Europe/Stockholm").unwrap();
        let at = |s: &str| s.parse::<Timestamp>().unwrap().as_second();
        // 00:30 on 30 March 2026, the night after the clocks went forward
        assert_eq!(start_of_range(at("2026-03-29T22:30:00Z"), 2, &tz).unwrap(), at("2026-03-28T23:00:00Z"));
    }
}
