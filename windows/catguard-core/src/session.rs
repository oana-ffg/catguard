//! What happened during one guarded session, and when a bypass has idled out.

use std::time::{Duration, Instant, SystemTime};

/// A wall-clock moment already converted to the user's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl std::fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Converts moments to local time. The app implements it with the Windows time
/// zone database; tests use a fixed zone.
pub trait LocalClock {
    fn zone_name(&self) -> String;
    fn local(&self, at: SystemTime) -> LocalDateTime;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardSessionReport {
    pub blocked_keyboard_inputs: u64,
    pub blocked_pointer_clicks: u64,
    pub bypass_times: Vec<SystemTime>,
}

impl GuardSessionReport {
    /// Bypasses first, when there were any, then the two separate input counts.
    pub fn notification_lines(&self, clock: &dyn LocalClock) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.bypass_times.is_empty() {
            lines.push(format!("Bypasses: {}", self.bypass_times.len()));
            lines.push(format!("Bypass times ({}):", clock.zone_name()));
            lines.extend(
                self.bypass_times
                    .iter()
                    .map(|at| format!("• {}", clock.local(*at))),
            );
        }
        lines.push(format!(
            "Blocked keyboard inputs: {}",
            self.blocked_keyboard_inputs
        ));
        lines.push(format!(
            "Blocked pointer clicks: {}",
            self.blocked_pointer_clicks
        ));
        lines
    }
}

/// Counts are recorded only while a session is active.
#[derive(Debug, Default)]
pub struct GuardSessionTracker {
    current: Option<GuardSessionReport>,
}

impl GuardSessionTracker {
    /// Starts a session. Does nothing if one is already running.
    pub fn begin(&mut self) {
        self.current.get_or_insert(GuardSessionReport {
            blocked_keyboard_inputs: 0,
            blocked_pointer_clicks: 0,
            bypass_times: Vec::new(),
        });
    }

    pub fn record_blocked_keyboard_input(&mut self) {
        if let Some(session) = &mut self.current {
            session.blocked_keyboard_inputs += 1;
        }
    }

    pub fn record_blocked_pointer_click(&mut self) {
        if let Some(session) = &mut self.current {
            session.blocked_pointer_clicks += 1;
        }
    }

    pub fn record_bypass(&mut self, at: SystemTime) {
        if let Some(session) = &mut self.current {
            session.bypass_times.push(at);
        }
    }

    pub fn end(&mut self) -> Option<GuardSessionReport> {
        self.current.take()
    }
}

/// Tracks continuous physical inactivity during a bypass. Uses a monotonic clock,
/// so a wall-clock correction can neither re-arm early nor block re-arming.
#[derive(Debug, Default)]
pub struct BypassIdleTimer {
    last_activity_at: Option<Instant>,
}

impl BypassIdleTimer {
    pub const INACTIVITY: Duration = Duration::from_secs(5 * 60);

    pub fn begin(&mut self, now: Instant) {
        self.last_activity_at = Some(now);
    }

    /// Restarts the idle period. Ignored when no bypass is running.
    pub fn record_activity(&mut self, now: Instant) {
        if let Some(last) = &mut self.last_activity_at {
            *last = now;
        }
    }

    /// Time until re-arming, or `None` when no bypass is running.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        let idle = now.saturating_duration_since(self.last_activity_at?);
        Some(Self::INACTIVITY.saturating_sub(idle))
    }

    pub fn should_rearm(&self, now: Instant) -> bool {
        self.remaining(now) == Some(Duration::ZERO)
    }

    pub fn reset(&mut self) {
        self.last_activity_at = None;
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::time_format::testing::civil_from_unix;

    /// UTC+1 with a fixed name.
    pub struct FixedZone;

    impl LocalClock for FixedZone {
        fn zone_name(&self) -> String {
            "Test Standard Time".to_owned()
        }

        fn local(&self, at: SystemTime) -> LocalDateTime {
            let unix = at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
            civil_from_unix(unix as i64 + 3_600)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FixedZone;
    use super::*;

    #[test]
    fn report_lists_local_bypass_times_before_separate_counts() {
        let mut tracker = GuardSessionTracker::default();
        tracker.begin();
        tracker.record_blocked_keyboard_input();
        tracker.record_blocked_keyboard_input();
        tracker.record_blocked_pointer_click();
        // 2026-12-24T12:00:00Z
        tracker.record_bypass(SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_113_600));
        let report = tracker.end().unwrap();
        assert_eq!(
            report.notification_lines(&FixedZone),
            [
                "Bypasses: 1",
                "Bypass times (Test Standard Time):",
                "• 2026-12-24 13:00:00",
                "Blocked keyboard inputs: 2",
                "Blocked pointer clicks: 1",
            ]
        );
    }

    #[test]
    fn report_without_bypasses_has_only_the_counts() {
        let mut tracker = GuardSessionTracker::default();
        tracker.begin();
        assert_eq!(
            tracker.end().unwrap().notification_lines(&FixedZone),
            ["Blocked keyboard inputs: 0", "Blocked pointer clicks: 0"]
        );
    }

    #[test]
    fn records_only_inside_a_session_and_begin_does_not_restart() {
        let mut tracker = GuardSessionTracker::default();
        tracker.record_blocked_keyboard_input();
        assert!(tracker.end().is_none());
        tracker.begin();
        tracker.record_blocked_keyboard_input();
        tracker.begin();
        assert_eq!(tracker.end().unwrap().blocked_keyboard_inputs, 1);
        assert!(tracker.end().is_none());
    }

    #[test]
    fn rearms_only_after_five_continuous_idle_minutes() {
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        let mut timer = BypassIdleTimer::default();
        timer.record_activity(start);
        assert!(!timer.should_rearm(after(1_000)), "not started");

        timer.begin(start);
        assert!(!timer.should_rearm(after(299)));
        timer.record_activity(after(299));
        assert!(!timer.should_rearm(after(598)));
        assert_eq!(timer.remaining(after(598)), Some(Duration::from_secs(1)));
        assert!(timer.should_rearm(after(599)));
        timer.reset();
        assert_eq!(timer.remaining(after(599)), None);
    }
}
