//! Holds a ready update back while anything still wants protection.

/// A bypassed or unavailable guard still blocks installation, because its
/// activation reasons remain. Quitting is never blocked.
#[derive(Debug)]
pub struct UpdateInstallationGate<T> {
    protection_requested: bool,
    ready: Option<T>,
}

impl<T> Default for UpdateInstallationGate<T> {
    fn default() -> Self {
        Self {
            protection_requested: false,
            ready: None,
        }
    }
}

impl<T> UpdateInstallationGate<T> {
    pub fn set_protection_requested(&mut self, requested: bool) {
        self.protection_requested = requested;
    }

    /// Keeps `update` until it is safe, replacing any older one.
    pub fn defer(&mut self, update: T) {
        self.ready = Some(update);
    }

    pub fn is_waiting(&self) -> bool {
        self.ready.is_some()
    }

    /// Hands the update out exactly once, and only when installing is safe.
    pub fn take_if_safe(&mut self) -> Option<T> {
        if self.protection_requested {
            return None;
        }
        self.ready.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_the_update_once_protection_is_no_longer_requested() {
        let mut gate = UpdateInstallationGate::default();
        gate.set_protection_requested(true);
        gate.defer("0.5.0");
        assert_eq!(gate.take_if_safe(), None);
        assert!(gate.is_waiting());
        gate.defer("0.5.1");
        gate.set_protection_requested(false);
        assert_eq!(gate.take_if_safe(), Some("0.5.1"));
        assert_eq!(gate.take_if_safe(), None);
    }
}
