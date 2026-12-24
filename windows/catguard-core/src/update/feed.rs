//! Downloads the feed and archives from GitHub.

use super::appcast::{Appcast, PublisherKey, Release, UpdateError, require_trusted};
use super::archive::VerifiedArchive;
use crate::http_client::{HttpRequest, HttpResponse, HttpTransport, Method};
use crate::url::Url;
use std::time::Duration;

const FEED_URL: &str =
    "https://github.com/oana-ffg/catguard/releases/latest/download/windows-appcast.json";
const MAX_FEED_BYTES: usize = 64 * 1024;
const FEED_TIMEOUT: Duration = Duration::from_secs(30);
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_REDIRECTS: usize = 5;

#[derive(Debug)]
pub enum UpdateCheck {
    UpToDate,
    /// Newer, but this Windows version is too old for it.
    UnsupportedWindows(Appcast),
    Available(Appcast),
}

pub fn check(
    transport: &dyn HttpTransport,
    current: Release,
    windows_build: u32,
) -> Result<UpdateCheck, UpdateError> {
    let url = Url::parse(FEED_URL).expect("the feed address is valid");
    let appcast = Appcast::parse(&fetch(transport, url, FEED_TIMEOUT, MAX_FEED_BYTES)?)?;
    Ok(if appcast.release <= current {
        UpdateCheck::UpToDate
    } else if windows_build < appcast.minimum_windows_build {
        UpdateCheck::UnsupportedWindows(appcast)
    } else {
        UpdateCheck::Available(appcast)
    })
}

pub fn download(
    transport: &dyn HttpTransport,
    appcast: &Appcast,
    publisher: &PublisherKey,
) -> Result<VerifiedArchive, UpdateError> {
    let url = appcast.url.clone();
    let archive = fetch(transport, url, ARCHIVE_TIMEOUT, appcast.length())?;
    appcast.verify(archive, publisher)
}

/// GitHub serves release files through redirects. Each hop is checked before it
/// is contacted, so a redirect cannot leave the allowed hosts.
fn fetch(
    transport: &dyn HttpTransport,
    mut url: Url,
    timeout: Duration,
    max_response_bytes: usize,
) -> Result<Vec<u8>, UpdateError> {
    for _ in 0..=MAX_REDIRECTS {
        require_trusted(&url)?;
        let request = HttpRequest {
            method: Method::Get,
            url,
            headers: Vec::new(),
            body: Vec::new(),
            timeout,
            max_response_bytes,
        };
        let response = transport
            .send(&request)
            .map_err(|error| UpdateError::Network(error.to_string()))?;
        match response.status {
            200 => return Ok(response.body),
            301 | 302 | 303 | 307 | 308 => url = redirect_target(&response)?,
            status => return Err(UpdateError::Http(status)),
        }
    }
    Err(UpdateError::TooManyRedirects)
}

fn redirect_target(response: &HttpResponse) -> Result<Url, UpdateError> {
    response
        .header("location")
        .and_then(Url::parse)
        .ok_or(UpdateError::UntrustedUrl)
}

#[cfg(test)]
mod tests {
    use super::super::appcast::Version;
    use super::super::appcast::testing::{URL, feed, publisher, signing_key};
    use super::super::archive::testing::zip;
    use super::*;
    use crate::http_client::TransportError;
    use std::collections::HashMap;

    /// Serves fixed responses by URL and fails the test for any other address.
    struct Site(HashMap<String, HttpResponse>);

    impl HttpTransport for Site {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let url = request.url.to_string();
            let response = self
                .0
                .get(&url)
                .unwrap_or_else(|| panic!("contacted {url}"));
            if response.body.len() > request.max_response_bytes {
                return Err(TransportError("response too large".to_owned()));
            }
            Ok(response.clone())
        }
    }

    const CDN: &str = "https://release-assets.githubusercontent.com/file?sig=1";

    fn ok(body: Vec<u8>) -> HttpResponse {
        HttpResponse {
            status: 200,
            body,
            ..HttpResponse::default()
        }
    }

    fn redirect(location: &str) -> HttpResponse {
        HttpResponse {
            status: 302,
            headers: vec![("location".to_owned(), location.to_owned())],
            ..HttpResponse::default()
        }
    }

    fn site(pages: Vec<(&str, HttpResponse)>) -> Site {
        Site(pages.into_iter().map(|(u, r)| (u.to_owned(), r)).collect())
    }

    fn release(build: u32, version: &str) -> Release {
        Release {
            build,
            version: Version::parse(version).unwrap(),
        }
    }

    #[test]
    fn finds_downloads_and_verifies_an_update_through_redirects() {
        let key = signing_key(1);
        let archive = zip(&[("CatGuard.exe", b"MZ new version")]);
        let feed = feed(&archive, &key, URL).to_string().into_bytes();
        let site = site(vec![
            (FEED_URL, redirect(CDN)),
            (CDN, ok(feed)),
            (URL, redirect("https://objects.githubusercontent.com/zip")),
            ("https://objects.githubusercontent.com/zip", ok(archive)),
        ]);
        let Ok(UpdateCheck::Available(appcast)) = check(&site, release(4, "0.3.1"), 26_100) else {
            panic!("expected an update");
        };
        let verified = download(&site, &appcast, &publisher(&key)).unwrap();
        assert_eq!(verified.executable().unwrap(), b"MZ new version");
    }

    #[test]
    fn compares_release_and_windows_version() {
        let feed = feed(b"x", &signing_key(1), URL).to_string().into_bytes();
        let site = site(vec![(FEED_URL, ok(feed))]);
        for current in [
            release(5, "0.4.0"),
            release(6, "0.4.0"),
            release(5, "0.4.1"),
        ] {
            assert!(matches!(
                check(&site, current, 26_100),
                Ok(UpdateCheck::UpToDate)
            ));
        }
        assert!(matches!(
            check(&site, release(4, "0.3.1"), 19_040),
            Ok(UpdateCheck::UnsupportedWindows(_))
        ));
    }

    #[test]
    fn never_contacts_a_redirect_outside_the_allowlist() {
        for location in [
            "http://github.com/feed",
            "https://evil.example/feed",
            "/relative",
            "",
        ] {
            let site = site(vec![(FEED_URL, redirect(location))]);
            assert_eq!(
                check(&site, release(4, "0.3.1"), 26_100).err(),
                Some(UpdateError::UntrustedUrl),
                "{location}"
            );
        }
    }

    #[test]
    fn stops_redirect_loops_and_reports_http_errors() {
        let looping = site(vec![(FEED_URL, redirect(FEED_URL))]);
        assert_eq!(
            check(&looping, release(4, "0.3.1"), 26_100).err(),
            Some(UpdateError::TooManyRedirects)
        );
        let missing = HttpResponse {
            status: 404,
            ..HttpResponse::default()
        };
        let empty = site(vec![(FEED_URL, missing)]);
        let error = check(&empty, release(4, "0.3.1"), 26_100).unwrap_err();
        assert_eq!(
            error.to_string(),
            "No Windows update has been published yet."
        );
    }
}
