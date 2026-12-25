//! Named secrets. Values live in Windows Credential Manager, never in settings files.

use std::fmt;
use uuid::Uuid;

pub const RESCUE_PHRASE: &str = "CatGuard/rescue-phrase";
pub const INCOMING_WEBHOOK_SECRET: &str = "CatGuard/webhooks/incoming-secret";

pub fn webhook_target_secret(id: Uuid) -> String {
    format!("CatGuard/webhooks/target-{id}")
}

/// Never carries the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretError(pub String);

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub trait SecretStore: Send + Sync {
    /// `Ok(None)` means the secret does not exist; every other problem is an error.
    fn read(&self, name: &str) -> Result<Option<String>, SecretError>;
    fn write(&self, name: &str, value: &str) -> Result<(), SecretError>;
    /// Succeeds when the secret is already absent.
    fn delete(&self, name: &str) -> Result<(), SecretError>;
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    pub struct MemorySecrets {
        values: Mutex<HashMap<String, String>>,
        reads_fail: AtomicBool,
        writes_fail: AtomicBool,
    }

    impl MemorySecrets {
        pub fn get(&self, name: &str) -> Option<String> {
            self.values.lock().unwrap().get(name).cloned()
        }

        pub fn names(&self) -> Vec<String> {
            self.values.lock().unwrap().keys().cloned().collect()
        }

        pub fn set(&self, name: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(name.to_owned(), value.to_owned());
        }

        pub fn fail_reads(&self, fail: bool) {
            self.reads_fail.store(fail, Ordering::SeqCst);
        }

        pub fn fail_writes(&self, fail: bool) {
            self.writes_fail.store(fail, Ordering::SeqCst);
        }

        fn check(flag: &AtomicBool) -> Result<(), SecretError> {
            if flag.load(Ordering::SeqCst) {
                return Err(SecretError("vault is locked".to_owned()));
            }
            Ok(())
        }
    }

    impl SecretStore for MemorySecrets {
        fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
            Self::check(&self.reads_fail)?;
            Ok(self.get(name))
        }

        fn write(&self, name: &str, value: &str) -> Result<(), SecretError> {
            Self::check(&self.writes_fail)?;
            self.set(name, value);
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<(), SecretError> {
            Self::check(&self.writes_fail)?;
            self.values.lock().unwrap().remove(name);
            Ok(())
        }
    }
}
