//! Saved outgoing targets.

use super::messages::is_valid_source;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The matching shared secret is stored separately, in the secret store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookTarget {
    pub id: Uuid,
    pub name: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "sourceID")]
    pub source_id: String,
    pub enabled: bool,
}

/// Suggests a source ID such as `catguard-loki` from the computer name.
pub fn default_source_id(computer_name: &str) -> String {
    let lowered = computer_name.to_lowercase();
    let cleaned: String = lowered
        .strip_suffix(".local")
        .unwrap_or(&lowered)
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '_' => c,
            _ => '-',
        })
        .collect();
    let words: Vec<&str> = cleaned.split('-').filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return "catguard-windows".to_owned();
    }
    let mut source = format!("catguard-{}", words.join("-"));
    source.truncate(64);
    debug_assert!(is_valid_source(&source));
    source
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_source_comes_from_the_computer_name() {
        for (name, expected) in [
            ("LOKI", "catguard-loki"),
            ("Brunnr-2.local", "catguard-brunnr-2"),
            ("Oana's Big PC", "catguard-oana-s-big-pc"),
            ("!!!", "catguard-windows"),
            ("", "catguard-windows"),
        ] {
            assert_eq!(default_source_id(name), expected);
        }
        assert!(is_valid_source(&default_source_id(&"x".repeat(200))));
        assert!(is_valid_source(&default_source_id("猫のPC")));
    }
}
