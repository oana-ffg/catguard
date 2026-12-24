//! The fallback phrase typed on the guarded keyboard, and how it is loaded.

use crate::secrets::{RESCUE_PHRASE, SecretError, SecretStore};
use std::fmt;

const DEFAULT_PHRASE: &str = "catguard";

/// 4–32 lowercase ASCII letters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RescuePhrase(String);

impl Default for RescuePhrase {
    fn default() -> Self {
        Self(DEFAULT_PHRASE.to_owned())
    }
}

impl RescuePhrase {
    pub fn parse(candidate: &str) -> Option<Self> {
        let normalized = candidate.trim().to_lowercase();
        let valid = (4..=32).contains(&normalized.len())
            && normalized.bytes().all(|b| b.is_ascii_lowercase());
        valid.then_some(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Creates the default only when no credential exists. A read failure or an
    /// invalid stored value is preserved and must never become the default.
    pub fn load(store: &dyn SecretStore) -> Result<Self, RescuePhraseLoadError> {
        match store
            .read(RESCUE_PHRASE)
            .map_err(RescuePhraseLoadError::Store)?
        {
            Some(stored) => Self::parse(&stored).ok_or(RescuePhraseLoadError::InvalidPhrase),
            None => {
                let phrase = Self::default();
                store
                    .write(RESCUE_PHRASE, phrase.as_str())
                    .map_err(RescuePhraseLoadError::Store)?;
                Ok(phrase)
            }
        }
    }
}

#[derive(Debug)]
pub enum RescuePhraseLoadError {
    InvalidPhrase,
    Store(SecretError),
}

impl fmt::Display for RescuePhraseLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPhrase => f.write_str(
                "The stored rescue phrase is invalid. It has been preserved. \
                 Choose and save a valid phrase before arming.",
            ),
            Self::Store(error) => error.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::testing::MemorySecrets;

    #[test]
    fn accepts_only_four_to_thirty_two_ascii_letters() {
        assert_eq!(
            RescuePhrase::parse("  CatGuard \n").unwrap().as_str(),
            "catguard"
        );
        assert!(RescuePhrase::parse("cats").is_some());
        assert!(RescuePhrase::parse(&"a".repeat(32)).is_some());
        for invalid in ["cat", "cat guard", "cat1", "kätzchen", "", &"a".repeat(33)] {
            assert!(RescuePhrase::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn missing_credential_creates_the_default() {
        let store = MemorySecrets::default();
        assert_eq!(RescuePhrase::load(&store).unwrap(), RescuePhrase::default());
        assert_eq!(store.get(RESCUE_PHRASE).as_deref(), Some("catguard"));
    }

    #[test]
    fn read_failure_preserves_the_credential() {
        let store = MemorySecrets::default();
        store.set(RESCUE_PHRASE, "whiskers");
        store.fail_reads(true);
        assert!(matches!(
            RescuePhrase::load(&store),
            Err(RescuePhraseLoadError::Store(_))
        ));
        assert_eq!(store.get(RESCUE_PHRASE).as_deref(), Some("whiskers"));
    }

    #[test]
    fn invalid_stored_phrase_is_reported_and_preserved() {
        let store = MemorySecrets::default();
        store.set(RESCUE_PHRASE, "no");
        assert!(matches!(
            RescuePhrase::load(&store),
            Err(RescuePhraseLoadError::InvalidPhrase)
        ));
        assert_eq!(store.get(RESCUE_PHRASE).as_deref(), Some("no"));
    }
}
