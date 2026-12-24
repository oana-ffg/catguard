//! Why CatGuard should be guarding: a manual latch plus any number of independent,
//! named remote webhook sources. (Windows has no equivalent of a macOS Focus.)

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    Activated,
    Deactivated,
}

impl Transition {
    fn between(was_guarding: bool, is_guarding: bool) -> Self {
        match (was_guarding, is_guarding) {
            (false, true) => Self::Activated,
            (true, false) => Self::Deactivated,
            _ => Self::Unchanged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteSourceUpdate {
    pub transition: Transition,
    pub became_active: bool,
    pub sources_changed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardActivationReasons {
    manual_arm_active: bool,
    /// `None` keeps a source active until it is turned off or cleared.
    remote_sources: BTreeMap<String, Option<Instant>>,
}

impl GuardActivationReasons {
    pub fn manual_arm_active(&self) -> bool {
        self.manual_arm_active
    }

    /// Source IDs in sorted order.
    pub fn active_remote_sources(&self) -> Vec<String> {
        self.remote_sources.keys().cloned().collect()
    }

    /// Whether a reason other than the manual latch re-arms after a bypass idles out.
    pub fn has_auto_rearm_source(&self) -> bool {
        !self.remote_sources.is_empty()
    }

    pub fn should_guard(&self) -> bool {
        self.manual_arm_active || !self.remote_sources.is_empty()
    }

    pub fn latch_manual_arm(&mut self) -> Transition {
        self.transition(|reasons| reasons.manual_arm_active = true)
    }

    pub fn clear_manual_arm(&mut self) -> Transition {
        self.transition(|reasons| reasons.manual_arm_active = false)
    }

    pub fn set_remote_source(
        &mut self,
        source: &str,
        active: bool,
        expires_at: Option<Instant>,
    ) -> RemoteSourceUpdate {
        let was_active = self.remote_sources.contains_key(source);
        let transition = self.transition(|reasons| {
            if active {
                reasons.remote_sources.insert(source.to_owned(), expires_at);
            } else {
                reasons.remote_sources.remove(source);
            }
        });
        RemoteSourceUpdate {
            transition,
            became_active: !was_active && active,
            sources_changed: was_active != active,
        }
    }

    /// Removes every source whose lease has ended and returns their sorted IDs.
    pub fn expire_remote_sources(&mut self, now: Instant) -> (Transition, Vec<String>) {
        let is_expired = |expiry: &Option<Instant>| expiry.is_some_and(|at| at <= now);
        let expired: Vec<String> = self
            .remote_sources
            .iter()
            .filter(|(_, expiry)| is_expired(expiry))
            .map(|(source, _)| source.clone())
            .collect();
        let transition =
            self.transition(|reasons| reasons.remote_sources.retain(|_, e| !is_expired(e)));
        (transition, expired)
    }

    pub fn clear_all_remote_sources(&mut self) -> Transition {
        self.transition(|reasons| reasons.remote_sources.clear())
    }

    pub fn next_remote_expiry_delay(&self, now: Instant) -> Option<Duration> {
        let earliest = self.remote_sources.values().flatten().min()?;
        Some(earliest.saturating_duration_since(now))
    }

    fn transition(&mut self, change: impl FnOnce(&mut Self)) -> Transition {
        let was_guarding = self.should_guard();
        change(self);
        Transition::between(was_guarding, self.should_guard())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_and_manual_arm_are_independent() {
        let mut reasons = GuardActivationReasons::default();
        assert!(!reasons.should_guard());
        assert_eq!(reasons.latch_manual_arm(), Transition::Activated);
        assert!(!reasons.has_auto_rearm_source());

        let desk = reasons.set_remote_source("desk", true, None);
        assert_eq!(desk.transition, Transition::Unchanged);
        assert!(desk.became_active && desk.sources_changed);
        reasons.set_remote_source("camera", true, None);
        assert_eq!(reasons.active_remote_sources(), ["camera", "desk"]);

        assert_eq!(reasons.clear_manual_arm(), Transition::Unchanged);
        let off = reasons.set_remote_source("desk", false, None);
        assert_eq!(off.transition, Transition::Unchanged);
        assert!(reasons.has_auto_rearm_source());
        let last = reasons.set_remote_source("camera", false, None);
        assert_eq!(last.transition, Transition::Deactivated);
        assert!(!reasons.should_guard());
    }

    #[test]
    fn refresh_and_unknown_off_change_nothing() {
        let mut reasons = GuardActivationReasons::default();
        let unknown = reasons.set_remote_source("desk", false, None);
        assert_eq!(unknown.transition, Transition::Unchanged);
        assert!(!unknown.sources_changed);

        reasons.set_remote_source("desk", true, None);
        let refresh = reasons.set_remote_source("desk", true, None);
        assert_eq!(refresh.transition, Transition::Unchanged);
        assert!(!refresh.became_active && !refresh.sources_changed);
    }

    #[test]
    fn leases_expire_individually_and_refresh_extends_them() {
        let now = Instant::now();
        let after = |secs| now + Duration::from_secs(secs);
        let mut reasons = GuardActivationReasons::default();
        reasons.set_remote_source("short", true, Some(after(10)));
        reasons.set_remote_source("long", true, Some(after(30)));
        assert_eq!(
            reasons.next_remote_expiry_delay(now),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            reasons.expire_remote_sources(after(9)),
            (Transition::Unchanged, vec![])
        );

        reasons.set_remote_source("short", true, Some(after(20)));
        assert!(reasons.expire_remote_sources(after(10)).1.is_empty());
        assert_eq!(
            reasons.expire_remote_sources(after(20)),
            (Transition::Unchanged, vec!["short".to_owned()])
        );
        assert_eq!(
            reasons.expire_remote_sources(after(30)),
            (Transition::Deactivated, vec!["long".to_owned()])
        );
        assert_eq!(reasons.next_remote_expiry_delay(after(30)), None);
    }

    #[test]
    fn sources_without_a_lease_never_expire() {
        let now = Instant::now();
        let mut reasons = GuardActivationReasons::default();
        reasons.set_remote_source("desk", true, None);
        assert_eq!(reasons.next_remote_expiry_delay(now), None);
        let much_later = now + Duration::from_secs(1_000_000);
        assert!(reasons.expire_remote_sources(much_later).1.is_empty());
        assert!(reasons.should_guard());
    }

    #[test]
    fn clearing_remote_sources_keeps_the_manual_latch() {
        let mut reasons = GuardActivationReasons::default();
        reasons.set_remote_source("desk", true, None);
        reasons.latch_manual_arm();
        assert_eq!(reasons.clear_all_remote_sources(), Transition::Unchanged);
        assert!(reasons.should_guard());
        assert_eq!(reasons.clear_manual_arm(), Transition::Deactivated);
        assert_eq!(reasons.clear_all_remote_sources(), Transition::Unchanged);
    }
}
