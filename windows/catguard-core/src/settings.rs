//! Preferences in `%LOCALAPPDATA%\CatGuard`. Secrets are never stored here.
//!
//! Targets have their own file, so an unreadable list can neither take the other
//! preferences down with it nor be overwritten by saving one of them.

use crate::webhook::target::WebhookTarget;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PREFERENCES_FILE: &str = "settings.json";
const TARGETS_FILE: &str = "webhook-targets.json";
pub const DEFAULT_WEBHOOK_PORT: u16 = 38_471;
pub const MINIMUM_WEBHOOK_PORT: u16 = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Preferences {
    pub circle_enabled: bool,
    pub automatic_updates: bool,
    pub first_launch_done: bool,
    pub incoming_webhooks_enabled: bool,
    pub incoming_webhook_port: u16,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            circle_enabled: true,
            automatic_updates: true,
            first_launch_done: false,
            incoming_webhooks_enabled: false,
            incoming_webhook_port: DEFAULT_WEBHOOK_PORT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SettingsStore {
    directory: PathBuf,
}

impl SettingsStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub fn load_preferences(&self) -> io::Result<Preferences> {
        let mut preferences: Preferences = self.load(PREFERENCES_FILE)?;
        if preferences.incoming_webhook_port < MINIMUM_WEBHOOK_PORT {
            preferences.incoming_webhook_port = DEFAULT_WEBHOOK_PORT;
        }
        Ok(preferences)
    }

    pub fn save_preferences(&self, preferences: &Preferences) -> io::Result<()> {
        self.save(PREFERENCES_FILE, preferences)
    }

    /// Moves unreadable preferences aside, so saving cannot destroy them. Returns
    /// where they went.
    pub fn set_aside_preferences(&self) -> io::Result<PathBuf> {
        let kept = self.directory.join("settings.unreadable.json");
        fs::rename(self.directory.join(PREFERENCES_FILE), &kept)?;
        Ok(kept)
    }

    pub fn load_targets(&self) -> io::Result<Vec<WebhookTarget>> {
        self.load(TARGETS_FILE)
    }

    pub fn save_targets(&self, targets: &[WebhookTarget]) -> io::Result<()> {
        self.save(TARGETS_FILE, targets)
    }

    /// A missing file means nothing was saved yet.
    fn load<T: DeserializeOwned + Default>(&self, name: &str) -> io::Result<T> {
        match fs::read(self.directory.join(name)) {
            Ok(json) => Ok(serde_json::from_slice(&json)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
            Err(error) => Err(error),
        }
    }

    /// Replaces the file atomically, so a crash leaves the old or the new contents.
    fn save<T: Serialize + ?Sized>(&self, name: &str, value: &T) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let temporary = self.directory.join(format!("{name}.new"));
        fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
        fs::rename(&temporary, self.directory.join(name))
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let directory = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(directory.path().join("CatGuard"));
        (directory, store)
    }

    #[test]
    fn missing_files_load_safe_defaults() {
        let (_directory, store) = store();
        let preferences = store.load_preferences().unwrap();
        assert!(!preferences.incoming_webhooks_enabled);
        assert_eq!(preferences.incoming_webhook_port, 38_471);
        assert!(preferences.circle_enabled && preferences.automatic_updates);
        assert!(store.load_targets().unwrap().is_empty());
    }

    #[test]
    fn saved_values_round_trip() {
        let (_directory, store) = store();
        let preferences = Preferences {
            circle_enabled: false,
            incoming_webhook_port: 5_000,
            ..Preferences::default()
        };
        let targets = [WebhookTarget {
            id: Uuid::from_u128(7),
            name: "Brunnr".to_owned(),
            base_url: "http://brunnr.local:38471".to_owned(),
            source_id: "manual-loki".to_owned(),
            enabled: true,
        }];
        store.save_preferences(&preferences).unwrap();
        store.save_targets(&targets).unwrap();
        assert_eq!(store.load_preferences().unwrap(), preferences);
        assert_eq!(store.load_targets().unwrap(), targets);
    }

    #[test]
    fn unreadable_preferences_are_kept_aside() {
        let (_directory, store) = store();
        store.save_preferences(&Preferences::default()).unwrap();
        let path = store.directory().join(PREFERENCES_FILE);
        fs::write(&path, "{broken").unwrap();
        assert!(store.load_preferences().is_err());
        let kept = store.set_aside_preferences().unwrap();
        assert_eq!(fs::read_to_string(kept).unwrap(), "{broken");
        assert_eq!(store.load_preferences().unwrap(), Preferences::default());
    }

    #[test]
    fn partial_files_and_privileged_ports_fall_back_to_defaults() {
        let (_directory, store) = store();
        fs::create_dir_all(store.directory()).unwrap();
        fs::write(
            store.directory().join(PREFERENCES_FILE),
            r#"{"circleEnabled":false,"incomingWebhookPort":80}"#,
        )
        .unwrap();
        let preferences = store.load_preferences().unwrap();
        assert!(!preferences.circle_enabled && preferences.automatic_updates);
        assert_eq!(preferences.incoming_webhook_port, DEFAULT_WEBHOOK_PORT);
    }
}
