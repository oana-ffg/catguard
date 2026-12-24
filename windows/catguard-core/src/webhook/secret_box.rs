//! The incoming secret together with its rotation generation.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Clone, Default)]
pub struct SecretSnapshot {
    pub secret: Option<String>,
    /// Identifies the exact secret and enabled period that a request was verified
    /// under. A request from an older generation must never be applied.
    pub generation: u64,
}

/// Shared between the listener, which verifies, and the coordinator, which applies.
#[derive(Clone, Default)]
pub struct SecretBox(Arc<Mutex<SecretSnapshot>>);

impl SecretBox {
    pub fn snapshot(&self) -> SecretSnapshot {
        self.lock().clone()
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn is_configured(&self) -> bool {
        self.lock().secret.is_some()
    }

    /// Replaces the secret, starting a new generation if it actually changed.
    pub fn set(&self, secret: Option<String>) {
        let mut current = self.lock();
        if current.secret != secret {
            current.generation += 1;
            current.secret = secret;
        }
    }

    /// Invalidates requests that were already verified but not yet applied.
    pub fn invalidate_in_flight(&self) {
        self.lock().generation += 1;
    }

    fn lock(&self) -> MutexGuard<'_, SecretSnapshot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_changes_only_with_the_secret_or_explicitly() {
        let secrets = SecretBox::default();
        secrets.set(Some("one".into()));
        let first = secrets.generation();
        secrets.set(Some("one".into()));
        assert_eq!(secrets.generation(), first);
        secrets.set(Some("two".into()));
        assert_ne!(secrets.generation(), first);
        let second = secrets.generation();
        secrets.invalidate_in_flight();
        assert_ne!(secrets.generation(), second);
        assert_eq!(secrets.snapshot().secret.as_deref(), Some("two"));
    }
}
