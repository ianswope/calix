use crate::config::GoogleConfig;
use oauth2::basic::{BasicClient, BasicErrorResponseType};
use oauth2::reqwest;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl,
    RefreshToken, RequestTokenError, Scope, StandardErrorResponse, TokenResponse, TokenUrl,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};
use url::Url;

// The keyring label the secrets were saved under. It predates the app ID's
// move to com.smallswope and stays, so saved sign-ins keep working.
const KEYRING_SERVICE: &str = "com.ianswope.Calix";
const KEYRING_USERNAME_PREFIX: &str = "google-refresh-token";
const LEGACY_KEYRING_USERNAME: &str = "google-refresh-token";
const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
];
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://www.googleapis.com/oauth2/v3/token";
const REDIRECT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long to wait for the request line once a connection has been accepted.
/// Generous for a local socket that has already connected, and bounded so a
/// connection that never speaks can't hold the sign-in open.
const REDIRECT_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub struct SignInTokens {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Debug)]
pub enum AuthError {
    Io(std::io::Error),
    Oauth(String),
    /// The saved refresh token was rejected by Google (`invalid_grant`): it was
    /// revoked or expired, and the account must be reconnected.
    RefreshTokenRejected,
    MissingRedirectCode,
    StateMismatch,
    NoRefreshToken,
    RedirectTimedOut,
    /// Google refused the OAuth client itself (`invalid_client` or
    /// `unauthorized_client`): the saved client ID or secret is wrong.
    ClientRejected,
    Keyring(keyring::Error),
}

impl AuthError {
    /// Whether the saved OAuth client is the likely cause, so the place to fix
    /// it should be offered. A timeout counts: Google answers an unknown
    /// client ID with its own error page and never redirects back.
    pub fn points_at_client(&self) -> bool {
        matches!(
            self,
            AuthError::ClientRejected | AuthError::RedirectTimedOut
        )
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Io(e) => write!(f, "network error: {e}"),
            AuthError::Oauth(e) => write!(f, "Google rejected the request: {e}"),
            AuthError::RefreshTokenRejected => {
                write!(
                    f,
                    "your Google sign-in expired — open Accounts and choose Update sign-in"
                )
            }
            AuthError::MissingRedirectCode => {
                write!(f, "Google's redirect didn't include an authorization code")
            }
            AuthError::StateMismatch => write!(f, "OAuth state mismatch (possible CSRF)"),
            AuthError::NoRefreshToken => {
                write!(
                    f,
                    "Google didn't return a refresh token — try disconnecting and reconnecting"
                )
            }
            AuthError::RedirectTimedOut => {
                write!(
                    f,
                    "Google sign-in timed out. If Google showed an error page, the client ID may be wrong"
                )
            }
            AuthError::ClientRejected => write!(
                f,
                "Google didn't accept the OAuth client ID or secret — check them in Connect an account"
            ),
            AuthError::Keyring(e) => write!(f, "couldn't access the system keyring: {e}"),
        }
    }
}

fn keyring_entry(token_key: &str) -> Result<keyring::Entry, AuthError> {
    keyring::Entry::new(KEYRING_SERVICE, token_key).map_err(AuthError::Keyring)
}

pub fn token_key(provider_account_id: &str) -> String {
    format!("{KEYRING_USERNAME_PREFIX}:{provider_account_id}")
}

pub fn legacy_token_key() -> &'static str {
    LEGACY_KEYRING_USERNAME
}

/// Removes the saved refresh token for `token_key` from this machine's keyring.
/// Already-absent counts as success, so disconnecting an account whose token was
/// lost still succeeds.
///
/// Local only: the token is not revoked with Google, and the app keeps its
/// authorization until the user removes it in their Google account settings.
pub fn delete_refresh_token(token_key: &str) -> Result<(), AuthError> {
    match keyring_entry(token_key)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(AuthError::Keyring(e)),
    }
}

pub fn copy_refresh_token(from_token_key: &str, to_token_key: &str) -> Result<bool, AuthError> {
    let from_entry = keyring_entry(from_token_key)?;
    let refresh_token = match from_entry.get_password() {
        Ok(token) => token,
        Err(keyring::Error::NoEntry) => return Ok(false),
        Err(e) => return Err(AuthError::Keyring(e)),
    };
    save_refresh_token(to_token_key, &refresh_token)?;
    Ok(true)
}

/// Runs the full interactive OAuth flow: opens the user's browser, waits for
/// the redirect on a one-shot local loopback listener, exchanges the code
/// for tokens, and saves the refresh token to the system keyring.
///
/// This blocks the calling thread on network I/O and the user's browser
/// interaction — always call it from a background thread, never the GTK
/// main thread.
pub fn sign_in(config: &GoogleConfig) -> Result<SignInTokens, AuthError> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(AuthError::Io)?;
    listener.set_nonblocking(true).map_err(AuthError::Io)?;
    let port = listener.local_addr().map_err(AuthError::Io)?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let client = BasicClient::new(ClientId::new(config.client_id.clone()))
        .set_client_secret(ClientSecret::new(config.client_secret.clone()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.to_string()).expect("AUTH_URL is a valid URL"))
        .set_token_uri(TokenUrl::new(TOKEN_URL.to_string()).expect("TOKEN_URL is a valid URL"))
        .set_redirect_uri(RedirectUrl::new(redirect_uri).expect("loopback URL is always valid"));

    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut auth_request = client.authorize_url(CsrfToken::new_random);
    for scope in SCOPES {
        auth_request = auth_request.add_scope(Scope::new(scope.to_string()));
    }

    let (auth_url, csrf_token) = auth_request
        .set_pkce_challenge(pkce_challenge)
        // offline + consent ensures Google actually issues a refresh token,
        // not just an access token — without these it only does on first
        // ever consent, which breaks re-connecting after a sign-out.
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "select_account consent")
        .url();

    open_in_browser(auth_url.as_str())?;

    let (code, state) = receive_redirect(&listener)?;
    if state.secret() != csrf_token.secret() {
        return Err(AuthError::StateMismatch);
    }

    let http_client = http_client()?;
    let token = client
        .exchange_code(code)
        .set_pkce_verifier(pkce_verifier)
        .request(&http_client)
        .map_err(token_error)?;

    let refresh_token = token.refresh_token().ok_or(AuthError::NoRefreshToken)?;

    Ok(SignInTokens {
        access_token: token.access_token().secret().clone(),
        refresh_token: refresh_token.secret().clone(),
    })
}

pub fn save_refresh_token(token_key: &str, refresh_token: &str) -> Result<(), AuthError> {
    keyring_entry(token_key)?
        .set_password(refresh_token)
        .map_err(AuthError::Keyring)
}

/// Exchanges the saved refresh token for a fresh access token. Returns
/// `Ok(None)` if no account has been connected yet. Blocks on network I/O —
/// call from a background thread.
pub fn get_access_token(
    config: &GoogleConfig,
    token_key: &str,
) -> Result<Option<String>, AuthError> {
    let entry = keyring_entry(token_key)?;
    let refresh_token = match entry.get_password() {
        Ok(token) => token,
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(e) => return Err(AuthError::Keyring(e)),
    };

    let client = BasicClient::new(ClientId::new(config.client_id.clone()))
        .set_client_secret(ClientSecret::new(config.client_secret.clone()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.to_string()).expect("AUTH_URL is a valid URL"))
        .set_token_uri(TokenUrl::new(TOKEN_URL.to_string()).expect("TOKEN_URL is a valid URL"));

    let http_client = http_client()?;
    let token = client
        .exchange_refresh_token(&RefreshToken::new(refresh_token))
        .request(&http_client)
        .map_err(token_error)?;

    Ok(Some(token.access_token().secret().clone()))
}

/// Converts a token request error (code exchange or refresh) into an
/// `AuthError`, logging the raw error to stderr so it stays diagnosable after
/// the toast disappears. Google answers `invalid_grant` when the saved refresh
/// token has been revoked or has expired (a Testing-mode OAuth client expires
/// them after 7 days), and `invalid_client` when the client ID or secret is
/// wrong. Each becomes a prompt to fix the right thing rather than an opaque
/// error code.
fn token_error<RE>(
    error: RequestTokenError<RE, StandardErrorResponse<BasicErrorResponseType>>,
) -> AuthError
where
    RE: std::error::Error + 'static,
{
    eprintln!("calix: Google token request failed: {error}");
    match &error {
        RequestTokenError::ServerResponse(response) => match response.error() {
            BasicErrorResponseType::InvalidGrant => AuthError::RefreshTokenRejected,
            BasicErrorResponseType::InvalidClient | BasicErrorResponseType::UnauthorizedClient => {
                AuthError::ClientRejected
            }
            _ => AuthError::Oauth(error.to_string()),
        },
        _ => AuthError::Oauth(error.to_string()),
    }
}

fn http_client() -> Result<reqwest::blocking::Client, AuthError> {
    // Following redirects here would open the client up to SSRF.
    crate::http::no_redirect_client().map_err(AuthError::Oauth)
}

fn receive_redirect(listener: &TcpListener) -> Result<(AuthorizationCode, CsrfToken), AuthError> {
    receive_redirect_within(listener, REDIRECT_TIMEOUT, REDIRECT_READ_TIMEOUT)
}

/// [`receive_redirect`] with both deadlines given, so a test can drive them
/// without waiting out the real ones.
fn receive_redirect_within(
    listener: &TcpListener,
    accept_timeout: Duration,
    read_timeout: Duration,
) -> Result<(AuthorizationCode, CsrfToken), AuthError> {
    let deadline = Instant::now() + accept_timeout;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(AuthError::RedirectTimedOut);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(AuthError::Io(error)),
        }
    };
    // The listener is non-blocking so the accept loop above can time out; the
    // accepted socket may inherit that, and a non-blocking read would fail
    // instantly on a connection that hasn't sent its request yet. Blocking with
    // a deadline is what's wanted: a browser preconnect that opens a socket and
    // sends nothing would otherwise hang this thread — and the sign-in — for
    // good, since the accept deadline is already behind us.
    stream.set_nonblocking(false).map_err(AuthError::Io)?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(AuthError::Io)?;
    let mut reader = BufReader::new(&stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).map_err(AuthError::Io)?;

    let path = request_line
        .split_whitespace()
        .nth(1)
        .ok_or(AuthError::MissingRedirectCode)?;
    let url = Url::parse(&format!("http://127.0.0.1{path}"))
        .map_err(|_| AuthError::MissingRedirectCode)?;

    let code = url
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| AuthorizationCode::new(value.into_owned()))
        .ok_or(AuthError::MissingRedirectCode)?;
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| CsrfToken::new(value.into_owned()))
        .ok_or(AuthError::MissingRedirectCode)?;

    let body = "<html><body>Signed in to Calix \u{2014} you can close this tab.</body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());

    Ok((code, state))
}

fn open_in_browser(url: &str) -> Result<(), AuthError> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(AuthError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    /// A listener set up the way `sign_in` sets one up.
    fn loopback() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        listener
            .set_nonblocking(true)
            .expect("non-blocking, as sign_in sets it");
        let port = listener.local_addr().expect("an address").port();
        (listener, port)
    }

    /// What the oauth2 crate hands back when Google answers a token request
    /// with an error code.
    fn google_said(
        code: BasicErrorResponseType,
    ) -> RequestTokenError<std::io::Error, StandardErrorResponse<BasicErrorResponseType>> {
        RequestTokenError::ServerResponse(StandardErrorResponse::new(code, None, None))
    }

    #[test]
    fn a_rejected_client_secret_is_reported_as_the_clients_fault() {
        // A wrong secret gets as far as the code exchange, where Google
        // answers invalid_client. Saying "rejected the request" left nothing
        // to suggest the saved client was what needed changing.
        for code in [
            BasicErrorResponseType::InvalidClient,
            BasicErrorResponseType::UnauthorizedClient,
        ] {
            let error = token_error(google_said(code));
            assert!(matches!(error, AuthError::ClientRejected), "{error:?}");
            assert!(error.points_at_client());
        }
    }

    #[test]
    fn an_expired_sign_in_is_still_the_accounts_fault_not_the_clients() {
        let error = token_error(google_said(BasicErrorResponseType::InvalidGrant));
        assert!(matches!(error, AuthError::RefreshTokenRejected));
        assert!(!error.points_at_client());
    }

    #[test]
    fn a_sign_in_that_never_comes_back_may_be_a_wrong_client_id() {
        // Google shows its own error page for an unknown client ID and never
        // redirects, so a timeout is the only symptom Calix sees.
        assert!(AuthError::RedirectTimedOut.points_at_client());
        assert!(
            AuthError::RedirectTimedOut
                .to_string()
                .contains("client ID")
        );
        assert!(!AuthError::StateMismatch.points_at_client());
        assert!(!AuthError::NoRefreshToken.points_at_client());
    }

    #[test]
    fn a_redirect_carrying_the_code_and_state_is_read() {
        let (listener, port) = loopback();
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("to connect");
            let _ = stream.write_all(b"GET /?code=abc123&state=xyz789 HTTP/1.1\r\n\r\n");
            // Hold the connection open while the server replies.
            std::thread::sleep(Duration::from_millis(50));
        });

        let (code, state) =
            receive_redirect_within(&listener, Duration::from_secs(5), Duration::from_secs(5))
                .expect("the redirect to be read");

        assert_eq!(code.secret(), "abc123");
        assert_eq!(state.secret(), "xyz789");
        client.join().expect("the client thread");
    }

    #[test]
    fn a_connection_that_never_sends_a_request_gives_up_instead_of_hanging() {
        // What a browser's speculative preconnect looks like: the socket opens
        // and nothing follows. Without a read deadline this blocked forever,
        // leaving Accounts disabled and the sign-in unfinishable.
        let (listener, port) = loopback();
        let silent = TcpStream::connect(("127.0.0.1", port)).expect("to connect");

        let started = Instant::now();
        let result =
            receive_redirect_within(&listener, Duration::from_secs(5), Duration::from_millis(50));

        assert!(result.is_err(), "a silent connection must not be waited on");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "it gave up after {:?}, which is not a deadline",
            started.elapsed()
        );
        drop(silent);
    }
}
