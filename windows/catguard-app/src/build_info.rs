//! Facts fixed at build time, all taken from `Config/CatGuard-Info.plist`.

use catguard_core::update::appcast::{Release, Version};

pub const VERSION: &str = env!("CATGUARD_VERSION");
pub const PUBLISHER_KEY: &str = env!("CATGUARD_PUBLISHER_KEY");
pub const COPYRIGHT: &str = env!("CATGUARD_COPYRIGHT");
pub const REPOSITORY_URL: &str = env!("CARGO_PKG_REPOSITORY");

pub fn release() -> Release {
    Release {
        build: env!("CATGUARD_BUILD").parse().expect("checked by build.rs"),
        version: Version::parse(VERSION).expect("checked by build.rs"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::update::appcast::PublisherKey;

    #[test]
    fn embedded_facts_are_usable() {
        assert_eq!(release().version.to_string(), VERSION);
        assert!(release().build > 0);
        assert!(PublisherKey::from_base64(PUBLISHER_KEY).is_ok());
    }
}
