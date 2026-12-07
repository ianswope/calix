//! The one HTTP client every provider request goes through.
//!
//! Requests run on worker threads while the GTK side polls their channel and
//! keeps the button that started them insensitive. A request with no timeout
//! therefore isn't just slow: a peer that accepts the connection and then stops
//! responding leaves Add/Sync/Save/Delete disabled, and the polling source
//! alive, for the rest of the process. Every client built here carries both a
//! connect and a whole-request deadline so that failure arrives as an ordinary
//! error the UI already knows how to report.

use oauth2::reqwest;
use std::sync::OnceLock;
use std::time::Duration;

/// Long enough for a slow handshake to a distant server, short enough that a
/// black-holed connection reports back while the user is still watching.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Covers the whole request, including reading the body. A full calendar
/// REPORT over a slow link is the longest legitimate request here, so this is
/// generous — its job is to bound the hang, not to police latency.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

static CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();
static NO_REDIRECT_CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();

/// The shared client for Google and CalDAV calls. Cloning is cheap — the
/// clones share one connection pool — so callers take it by value.
pub fn client() -> Result<reqwest::blocking::Client, String> {
    CLIENT
        .get_or_init(|| build(following_without_downgrade()))
        .clone()
}

/// A client that refuses redirects, for the OAuth token endpoints where
/// following one would open the flow up to SSRF.
pub fn no_redirect_client() -> Result<reqwest::blocking::Client, String> {
    NO_REDIRECT_CLIENT
        .get_or_init(|| build(reqwest::redirect::Policy::none()))
        .clone()
}

/// The redirect limit reqwest's default policy uses.
const MAX_REDIRECTS: usize = 10;

/// Follows redirects like reqwest's default, but refuses one that leaves TLS.
///
/// reqwest drops `Authorization` on a redirect only when the host or port
/// changes, not the scheme, so `https://dav.example/` to
/// `http://dav.example:443/` would send a CalDAV password or a Google token in
/// cleartext.
fn following_without_downgrade() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let downgrade = attempt
            .previous()
            .last()
            .is_some_and(|previous| is_downgrade(previous, attempt.url()));
        if downgrade {
            attempt.error("the server redirected from HTTPS to unencrypted HTTP")
        } else {
            attempt.follow()
        }
    })
}

fn is_downgrade(from: &url::Url, to: &url::Url) -> bool {
    from.scheme() == "https" && to.scheme() != "https"
}

fn build(redirect: reqwest::redirect::Policy) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::ClientBuilder::new()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect)
        // A redirect would otherwise carry the old URL along, and a
        // subscription feed's secret lives in its query string.
        .referer(false)
        .build()
        .map_err(|e| format!("couldn't start an HTTP client: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_shared_clients_build_with_their_timeouts_applied() {
        // A builder misconfiguration would otherwise only surface as a failed
        // sync on a machine with no network to blame it on.
        assert!(client().is_ok());
        assert!(no_redirect_client().is_ok());
    }

    fn url(text: &str) -> url::Url {
        url::Url::parse(text).unwrap()
    }

    #[test]
    fn a_redirect_from_https_to_plain_http_is_a_downgrade_even_on_the_same_host_and_port() {
        // reqwest keeps Authorization across these, since host and port match.
        for (from, to) in [
            ("https://caldav.example/", "http://caldav.example:443/"),
            (
                "https://caldav.example:8443/a",
                "http://caldav.example:8443/a",
            ),
            ("https://caldav.example/", "http://elsewhere.example/"),
        ] {
            assert!(is_downgrade(&url(from), &url(to)), "{from} -> {to}");
        }
    }

    #[test]
    fn redirects_that_keep_or_gain_tls_are_not_downgrades() {
        for (from, to) in [
            ("https://caldav.example/", "https://caldav.example/dav/"),
            ("http://nas.local:5232/", "https://nas.local/"),
            ("http://nas.local:5232/", "http://nas.local:5232/user/"),
        ] {
            assert!(!is_downgrade(&url(from), &url(to)), "{from} -> {to}");
        }
    }
}
