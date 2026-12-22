use serde::Serialize;

pub const MINUTE: i64 = 60;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Antigravity];

    pub fn id(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Antigravity => "antigravity",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Antigravity => "Antigravity",
        }
    }
}

impl std::str::FromStr for Provider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "claude" => Ok(Provider::Claude),
            "codex" => Ok(Provider::Codex),
            "antigravity" | "agy" => Ok(Provider::Antigravity),
            _ => Err("expected claude, codex or antigravity".into()),
        }
    }
}

/// One quota window as a provider reported it. Times are Unix seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// Stable key for the history, unique within the provider.
    pub id: String,
    pub label: String,
    pub used: f64,
    pub duration_mins: Option<i64>,
    pub resets_at: Option<i64>,
}

/// Where a window ends up if use continues at the average rate since it started.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Pace {
    /// No reset time, or too early in the window to extrapolate.
    Unknown,
    /// The reset passed after the sample was taken, so the sample is outdated.
    ResetPassed,
    Exhausted,
    Ok {
        projected_percent: f64,
    },
    RunsOut {
        at: i64,
    },
}

impl Window {
    /// `sampled_at` is when `used` was measured; the rate is computed up to then. A reset that
    /// was already past at that time is a rounded one, and says nothing about the sample's age.
    pub fn pace(&self, sampled_at: i64, now: i64) -> Pace {
        if self.resets_at.is_some_and(|r| sampled_at < r && r <= now) {
            return Pace::ResetPassed;
        }
        if self.used >= 100.0 {
            return Pace::Exhausted;
        }
        let (Some(reset), Some(mins)) = (self.resets_at, self.duration_mins) else {
            return Pace::Unknown;
        };
        if reset <= sampled_at {
            return Pace::Unknown;
        }
        let duration = (mins * 60) as f64;
        let start = reset - mins * 60;
        let elapsed = (sampled_at - start) as f64;
        if elapsed < duration * 0.05 {
            return Pace::Unknown;
        }
        let projected = self.used * duration / elapsed;
        if projected > 100.0 {
            let at = start + (elapsed * 100.0 / self.used) as i64;
            Pace::RunsOut { at: at.max(now) }
        } else {
            Pace::Ok { projected_percent: projected }
        }
    }

    /// Whether the window had not started when it was sampled. Providers report such a window
    /// without a reset time, or with one a full duration ahead that moves along with the clock.
    pub fn is_idle(&self, sampled_at: i64) -> bool {
        let Some(mins) = self.duration_mins else { return false };
        self.used == 0.0 && self.resets_at.is_none_or(|r| r - sampled_at >= (mins - 5) * MINUTE)
    }

    /// How far back a trend of this window is worth showing.
    pub fn trend_span(&self) -> i64 {
        match self.duration_mins {
            Some(m) if m <= 24 * 60 => DAY,
            _ => 7 * DAY,
        }
    }
}

pub fn duration_label(mins: i64) -> String {
    match mins {
        10080 => "Week".into(),
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weekly(used: f64) -> Window {
        Window { id: "w".into(), label: "Week".into(), used, duration_mins: Some(10080), resets_at: Some(7 * DAY) }
    }

    #[test]
    fn pace_extrapolates_from_the_window_start() {
        let half = 7 * DAY / 2;
        assert_eq!(weekly(30.0).pace(half, half), Pace::Ok { projected_percent: 60.0 });
        // 80% after 3.5 days reaches 100% after 4.375 days
        assert_eq!(weekly(80.0).pace(half, half), Pace::RunsOut { at: 378_000 });
        assert_eq!(weekly(100.0).pace(half, half), Pace::Exhausted);
    }

    #[test]
    fn an_unused_window_is_idle_until_its_reset_time_stands_still() {
        assert!(weekly(0.0).is_idle(0));
        assert!(Window { resets_at: None, ..weekly(0.0) }.is_idle(0));
        assert!(!weekly(0.0).is_idle(HOUR), "it has started");
        assert!(!Window { resets_at: None, ..weekly(1.0) }.is_idle(0));
        assert!(!Window { resets_at: None, duration_mins: None, ..weekly(0.0) }.is_idle(0), "nothing is known");
    }

    #[test]
    fn pace_is_not_guessed_without_enough_information() {
        assert_eq!(weekly(5.0).pace(HOUR, HOUR), Pace::Unknown);
        assert_eq!(Window { resets_at: None, ..weekly(50.0) }.pace(DAY, DAY), Pace::Unknown);
        assert_eq!(weekly(100.0).pace(DAY, 8 * DAY), Pace::ResetPassed);
        // Sampled just after the reset time the provider still reports
        let late = 7 * DAY + 600;
        assert_eq!(weekly(50.0).pace(late, late), Pace::Unknown);
        assert_eq!(weekly(100.0).pace(late, late), Pace::Exhausted);
    }
}
