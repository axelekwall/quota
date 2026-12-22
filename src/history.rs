use crate::db::{Db, Point};
use crate::format;
use crate::model::{DAY, HOUR, MINUTE, Provider, Window};
use anyhow::Result;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::Serialize;

/// A fall of at least this many points is a reset, also when it comes before the reset time
/// (providers grant those). A smaller one is rounding by the provider.
const RESET_DROP: f64 = 3.0;

/// How far ahead of the range to read, to know the level it starts from: the longest window.
pub const LEAD: i64 = 7 * DAY;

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

pub fn was_reset(before: &Point, after: &Point) -> bool {
    // Claude rounds its reset time, so passing it proves nothing until a new one is given
    let renewed = |by| before.resets_at.is_some_and(|r| after.resets_at.is_none_or(|new| new - r > by));
    let passed = before.resets_at.is_some_and(|r| r <= after.at);
    let emptied = before.used > 0.0 && after.used == 0.0;
    (renewed(HOUR) && passed) || (renewed(5 * MINUTE) && emptied) || before.used - after.used >= RESET_DROP
}

/// When the window was reset, as far as the samples and its reported reset times tell. A reset
/// time that passed after the last sample is not among them: the next sample has to confirm it.
pub fn resets(points: &[Point], window: &Window) -> Vec<i64> {
    // Nothing is reset when the moving reset time of an idle window passes
    let idle = |p: &Point| Window { used: p.used, resets_at: p.resets_at, ..window.clone() }.is_idle(p.at);
    points
        .windows(2)
        .filter(|pair| was_reset(&pair[0], &pair[1]) && !idle(&pair[0]))
        // One that came early, or later than reported, was somewhere between the samples
        .map(|pair| pair[0].resets_at.map_or(pair[1].at, |r| r.clamp(pair[0].at, pair[1].at)))
        .collect()
}

/// Leaves out the days before `from`; their points only tell what was used by then.
pub fn by_day(points: &[Point], from: i64, tz: &TimeZone) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut previous: Option<Point> = None;
    // The highest level since the last reset, so that coming back from a rounding dip is not use
    let mut level: Option<f64> = None;
    for p in points {
        let date = Timestamp::from_second(p.at).unwrap_or_default().to_zoned_datetime(tz.clone()).date();
        if previous.is_some_and(|before| was_reset(&before, p)) {
            level = Some(0.0);
        }
        let used = (p.used - level.unwrap_or(p.used)).max(0.0);
        level = Some(level.map_or(p.used, |l| l.max(p.used)));
        previous = Some(*p);
        if p.at < from {
            continue;
        }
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
            let days = by_day(&db.points(p, &w.id, since - LEAD)?, since, tz);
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

    fn point(at: i64, used: f64, resets_at: i64) -> Point {
        Point { at, used, resets_at: Some(resets_at) }
    }

    #[test]
    fn use_is_counted_across_resets_but_not_rounding() {
        let far = 30 * DAY;
        let points = [(0, 40.0), (100, 60.0), (200, 59.0), (250, 60.0), (300, 5.0), (DAY, 8.0)]
            .map(|(at, used)| point(at, used, far));
        let days = by_day(&points, 0, &TimeZone::UTC);
        assert_eq!(days.len(), 2);
        assert_eq!((days[0].peak_percent, days[0].used_points, days[0].samples), (60.0, 25.0, 5));
        assert_eq!((days[1].peak_percent, days[1].used_points), (8.0, 3.0));
    }

    #[test]
    fn a_passed_reset_counts_even_when_the_level_rose() {
        let before = point(900, 10.0, 1000);
        let used = |after| by_day(&[before, after], 0, &TimeZone::UTC)[0].used_points;
        assert_eq!(used(point(1800, 15.0, 1000 + 5 * HOUR)), 15.0);
        assert_eq!(used(point(1800, 15.0, 1000)), 5.0, "the same reset time, rounded");
    }

    #[test]
    fn resets_are_found_at_their_time() {
        let session =
            Window { id: "s".into(), label: "5h".into(), used: 0.0, duration_mins: Some(300), resets_at: None };
        let resets = |points: &[Point]| resets(points, &session);
        let unset = Point { at: 1800, used: 0.0, resets_at: None };

        assert_eq!(resets(&[point(900, 14.0, 1000), unset]), [1000], "no new window yet");
        assert_eq!(resets(&[point(900, 60.0, 9000), point(1800, 5.0, 19_000)]), [1800], "granted early");
        let light = point(900, 2.0, 9000);
        assert_eq!(resets(&[light, unset]), [1800], "early, after little use");
        assert_eq!(resets(&[light, point(1800, 0.0, 1800 + 5 * HOUR)]), [1800], "the same, with a moving time");
        assert_eq!(resets(&[light, point(1800, 0.0, 9900)]), [1800], "soon after its start");
        assert_eq!(resets(&[light, point(1800, 0.0, 9000)]), [0; 0], "a rounding dip");
        assert_eq!(resets(&[point(900, 14.0, 1000), point(1100, 14.0, 1000)]), [0; 0], "passed, but not reset");
        assert_eq!(resets(&[point(900, 14.0, 9000), point(1800, 14.0, 9001)]), [0; 0], "a second of jitter");

        // The reset time of an unused window moves with the clock, also across a long gap
        let idle = [0, 900, 10 * HOUR].map(|at| point(at, 0.0, at + 5 * HOUR));
        assert_eq!(resets(&idle), [0; 0]);
    }

    #[test]
    fn the_first_day_counts_from_the_level_before_it() {
        // 9% is a rounding dip, so the level at midnight is 10%
        let points = [(-600, 10.0), (-300, 9.0), (600, 30.0)].map(|(at, used)| point(at, used, DAY));
        let days = by_day(&points, 0, &TimeZone::UTC);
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
