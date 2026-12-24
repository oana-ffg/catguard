//! The update feed document and the trust decisions made from it.

use super::archive::VerifiedArchive;
use crate::hex;
use crate::url::{Scheme, Url};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;

const ALLOWED_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
pub const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    MalformedFeed(&'static str),
    MalformedPublicKey,
    UntrustedUrl,
    TooManyRedirects,
    Http(u16),
    Network(String),
    LengthMismatch { expected: usize, actual: usize },
    ChecksumMismatch,
    InvalidSignature,
    UnsafeArchive(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedFeed(what) => write!(f, "The update feed is invalid ({what})."),
            Self::MalformedPublicKey => f.write_str("The built-in update key is invalid."),
            Self::UntrustedUrl => {
                f.write_str("The update pointed to an address outside GitHub and was refused.")
            }
            Self::TooManyRedirects => f.write_str("The update server redirected too many times."),
            Self::Http(404) => f.write_str("No Windows update has been published yet."),
            Self::Http(status) => write!(f, "The update server replied with HTTP {status}."),
            Self::Network(reason) => write!(f, "The update server could not be reached: {reason}"),
            Self::LengthMismatch { expected, actual } => write!(
                f,
                "The update download has the wrong size ({actual} instead of {expected} bytes)."
            ),
            Self::ChecksumMismatch => f.write_str("The update download is corrupted."),
            Self::InvalidSignature => {
                f.write_str("The update is not signed by CatGuard’s publisher and was refused.")
            }
            Self::UnsafeArchive(reason) => write!(f, "The update archive was refused: {reason}"),
        }
    }
}

/// Ordered by build number first, as macOS does, then by version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Release {
    pub build: u32,
    pub version: Version,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub [u16; 3]);

impl Version {
    /// Exactly three plain numbers, such as `0.4.0`.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<u16> = text
            .split('.')
            .map(|part| {
                let plain = part.bytes().all(|b| b.is_ascii_digit());
                plain.then(|| part.parse().ok()).flatten()
            })
            .collect::<Option<_>>()?;
        parts.try_into().ok().map(Self)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// A structurally valid feed. Its contents are only trusted as far as the archive
/// signature goes, which is why the installed binary's own version is checked too.
#[derive(Debug, Clone)]
pub struct Appcast {
    pub release: Release,
    pub minimum_windows_build: u32,
    pub url: Url,
    length: usize,
    sha256: [u8; 32],
    signature: Signature,
}

impl Appcast {
    pub fn parse(json: &[u8]) -> Result<Self, UpdateError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            version: String,
            build: u32,
            minimum_windows_build: u32,
            url: String,
            length: usize,
            sha256: String,
            ed_signature: String,
        }

        let invalid = UpdateError::MalformedFeed;
        let wire: Wire = serde_json::from_slice(json).map_err(|_| invalid("not a valid feed"))?;
        let version = Version::parse(&wire.version).ok_or(invalid("version"))?;
        let url = Url::parse(&wire.url).ok_or(invalid("url"))?;
        require_trusted(&url)?;
        if !(1..=MAX_ARCHIVE_BYTES).contains(&wire.length) {
            return Err(invalid("length"));
        }
        let sha256 = Some(&wire.sha256)
            .filter(|text| !text.bytes().any(|b| b.is_ascii_uppercase()))
            .and_then(|text| hex::decode(text)?.try_into().ok())
            .ok_or(invalid("sha256"))?;
        let signature = STANDARD
            .decode(&wire.ed_signature)
            .ok()
            .and_then(|bytes| Signature::from_slice(&bytes).ok())
            .ok_or(invalid("edSignature"))?;
        Ok(Self {
            release: Release {
                build: wire.build,
                version,
            },
            minimum_windows_build: wire.minimum_windows_build,
            url,
            length: wire.length,
            sha256,
            signature,
        })
    }

    pub fn length(&self) -> usize {
        self.length
    }

    /// Checks the length, the checksum and the publisher's signature over the exact
    /// archive bytes. This is the only way to obtain a [`VerifiedArchive`].
    pub fn verify(
        &self,
        archive: Vec<u8>,
        publisher: &PublisherKey,
    ) -> Result<VerifiedArchive, UpdateError> {
        if archive.len() != self.length {
            return Err(UpdateError::LengthMismatch {
                expected: self.length,
                actual: archive.len(),
            });
        }
        if Sha256::digest(&archive)[..] != self.sha256 {
            return Err(UpdateError::ChecksumMismatch);
        }
        publisher
            .0
            .verify_strict(&archive, &self.signature)
            .map_err(|_| UpdateError::InvalidSignature)?;
        Ok(VerifiedArchive::new(archive))
    }
}

/// The Ed25519 key that signs both macOS and Windows updates.
pub struct PublisherKey(VerifyingKey);

impl PublisherKey {
    pub fn from_base64(text: &str) -> Result<Self, UpdateError> {
        STANDARD
            .decode(text)
            .ok()
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes.try_into().ok()?).ok())
            .map(Self)
            .ok_or(UpdateError::MalformedPublicKey)
    }
}

/// Every address contacted for an update, redirects included, must pass this.
pub(super) fn require_trusted(url: &Url) -> Result<(), UpdateError> {
    let trusted = url.scheme == Scheme::Https
        && url.port() == 443
        && ALLOWED_HOSTS.contains(&url.host.to_ascii_lowercase().as_str());
    trusted.then_some(()).ok_or(UpdateError::UntrustedUrl)
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn publisher(key: &SigningKey) -> PublisherKey {
        PublisherKey::from_base64(&STANDARD.encode(key.verifying_key().to_bytes())).unwrap()
    }

    pub const URL: &str = "https://github.com/oana-ffg/catguard/releases/download/v0.4.0/CatGuard-0.4.0-windows-x86_64.zip";

    pub fn feed(archive: &[u8], key: &SigningKey, url: &str) -> serde_json::Value {
        serde_json::json!({
            "version": "0.4.0",
            "build": 5,
            "pubDate": "2026-12-25T12:00:00Z",
            "minimumWindowsBuild": 19041,
            "url": url,
            "length": archive.len(),
            "sha256": hex::encode(&Sha256::digest(archive)),
            "edSignature": STANDARD.encode(key.sign(archive).to_bytes()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    fn parse(value: &serde_json::Value) -> Result<Appcast, UpdateError> {
        Appcast::parse(value.to_string().as_bytes())
    }

    #[test]
    fn accepts_only_an_intact_archive_from_the_publisher() {
        let archive = b"archive bytes".to_vec();
        let key = signing_key(1);
        let appcast = parse(&feed(&archive, &key, URL)).unwrap();
        assert!(appcast.verify(archive.clone(), &publisher(&key)).is_ok());

        let mut flipped = archive.clone();
        flipped[0] ^= 1;
        assert_eq!(
            appcast.verify(flipped, &publisher(&key)).err(),
            Some(UpdateError::ChecksumMismatch)
        );
        assert_eq!(
            appcast
                .verify(archive[1..].to_vec(), &publisher(&key))
                .err(),
            Some(UpdateError::LengthMismatch {
                expected: 13,
                actual: 12
            })
        );
        assert_eq!(
            appcast.verify(archive, &publisher(&signing_key(2))).err(),
            Some(UpdateError::InvalidSignature)
        );
    }

    #[test]
    fn a_consistent_feed_for_a_tampered_archive_still_needs_the_signature() {
        let key = signing_key(1);
        let tampered = b"tampered archive".to_vec();
        let mut forged = feed(&tampered, &key, URL);
        forged["edSignature"] = feed(b"original archive", &key, URL)["edSignature"].clone();
        assert_eq!(
            parse(&forged)
                .unwrap()
                .verify(tampered, &publisher(&key))
                .err(),
            Some(UpdateError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_untrusted_addresses() {
        let key = signing_key(1);
        for url in [
            "http://github.com/a.zip",
            "https://github.com:8443/a.zip",
            "https://github.com.evil.example/a.zip",
            "https://gist.github.com/a.zip",
            "https://evil.example/github.com/a.zip",
        ] {
            assert_eq!(
                parse(&feed(b"x", &key, url)).err(),
                Some(UpdateError::UntrustedUrl),
                "{url}"
            );
        }
        for url in ["https://user@github.com/a.zip", "file:///C:/a.zip", "a.zip"] {
            assert_eq!(
                parse(&feed(b"x", &key, url)).err(),
                Some(UpdateError::MalformedFeed("url")),
                "{url}"
            );
        }
        for host in ALLOWED_HOSTS {
            assert!(parse(&feed(b"x", &key, &format!("https://{host}/a.zip"))).is_ok());
        }
    }

    #[test]
    fn rejects_malformed_fields() {
        let key = signing_key(1);
        for (field, value) in [
            ("version", serde_json::json!("0.4")),
            ("version", serde_json::json!("0.4.0-beta")),
            ("version", serde_json::json!("0.+4.0")),
            ("length", serde_json::json!(0)),
            ("length", serde_json::json!(MAX_ARCHIVE_BYTES + 1)),
            ("sha256", serde_json::json!("abcd")),
            ("sha256", serde_json::json!("AB".repeat(32))),
            ("edSignature", serde_json::json!("not base64")),
            ("edSignature", serde_json::json!("AAAA")),
        ] {
            let mut feed = feed(b"x", &key, URL);
            feed[field] = value.clone();
            assert_eq!(
                parse(&feed).err(),
                Some(UpdateError::MalformedFeed(field)),
                "{field}={value}"
            );
        }
        assert!(Appcast::parse(b"<html>").is_err());
    }

    #[test]
    fn orders_releases_by_build_then_version() {
        let release = |build, version| Release {
            build,
            version: Version::parse(version).unwrap(),
        };
        assert!(release(5, "0.4.0") > release(4, "0.3.1"));
        assert!(release(4, "0.3.2") > release(4, "0.3.1"));
        assert!(release(4, "0.10.0") > release(4, "0.9.0"));
        assert!(release(3, "9.0.0") < release(4, "0.3.1"));
        assert!(release(4, "0.3.1") <= release(4, "0.3.1"));
    }

    #[test]
    fn the_documented_public_key_is_usable() {
        assert!(PublisherKey::from_base64("2kl7jhY6yzrSloV7OFVWKZR9QstzFz3oYHzohDOV9A0=").is_ok());
        assert!(PublisherKey::from_base64("c2hvcnQ=").is_err());
    }
}
