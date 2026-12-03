//! OAuth 2.0 for installed applications: PKCE (S256) with a loopback redirect.
//!
//! See <https://developers.google.com/identity/protocols/oauth2/native-app>.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::{Error, Result};

/// Full Drive access: required to see files created by other applications.
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";

/// How long `login` waits for the user to finish consenting in the browser.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a connection to the loopback redirect may take to send its request: a silent one
/// must not hold the browser's back.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The user's own OAuth client ("Desktop app" type in Google Cloud Console).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

impl std::fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientCredentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .finish()
    }
}

/// Google's OAuth endpoints, overridable for tests.
#[derive(Debug, Clone)]
pub struct OAuthEndpoints {
    pub authorize: Url,
    pub revoke: Url,
    pub token: Url,
}

impl OAuthEndpoints {
    /// Google's endpoints.
    pub fn google() -> Result<Self> {
        Ok(Self {
            authorize: Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?,
            revoke: Url::parse("https://oauth2.googleapis.com/revoke")?,
            token: Url::parse("https://oauth2.googleapis.com/token")?,
        })
    }
}

/// A PKCE verifier and its S256 challenge (RFC 7636).
#[derive(Debug, Clone)]
pub struct Pkce {
    pub challenge: String,
    pub verifier: String,
}

impl Pkce {
    #[must_use]
    pub fn from_verifier(verifier: String) -> Self {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            challenge,
            verifier,
        }
    }

    pub fn generate() -> Result<Self> {
        Ok(Self::from_verifier(random_token()?))
    }
}

#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error: String,
    error_description: Option<String>,
}

/// Builds the consent URL the user opens in a browser.
#[must_use]
pub fn authorize_url(
    client: &ClientCredentials,
    endpoints: &OAuthEndpoints,
    pkce: &Pkce,
    redirect_uri: &str,
    state: &str,
) -> Url {
    let mut url = endpoints.authorize.clone();
    url.query_pairs_mut()
        .append_pair("client_id", &client.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", DRIVE_SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        // Offline access + forced consent so Google always returns a refresh token.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url
}

/// Exchanges the authorization code for tokens.
pub async fn exchange_code(
    client: &ClientCredentials,
    code: &str,
    endpoints: &OAuthEndpoints,
    http: &reqwest::Client,
    pkce: &Pkce,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    token_request(
        endpoints,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", &pkce.verifier),
            ("client_id", &client.client_id),
            ("client_secret", &client.client_secret),
        ],
        http,
    )
    .await
}

/// 32 random bytes, base64url-encoded (43 characters, valid as PKCE verifier and as `state`).
pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Error::OAuth(format!("no randomness: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Waits for the browser to hit the loopback redirect and returns the authorization code.
///
/// Anything else on the port is answered and ignored, so it cannot end the login: requests
/// for other paths (e.g. `/favicon.ico`), a wrong `state` (another local program), and
/// connections that stay silent.
pub async fn receive_code(expected_state: &str, listener: &TcpListener) -> Result<String> {
    receive_code_within(expected_state, listener, REQUEST_TIMEOUT).await
}

/// Obtains a fresh access token from a refresh token.
pub async fn refresh_access_token(
    client: &ClientCredentials,
    endpoints: &OAuthEndpoints,
    http: &reqwest::Client,
    refresh_token: &str,
) -> Result<TokenResponse> {
    token_request(
        endpoints,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &client.client_id),
            ("client_secret", &client.client_secret),
        ],
        http,
    )
    .await
}

/// Revokes a token at Google. Used by `logout`.
pub async fn revoke(endpoints: &OAuthEndpoints, http: &reqwest::Client, token: &str) -> Result<()> {
    let response = http
        .post(endpoints.revoke.clone())
        .form(&[("token", token)])
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(Error::OAuth(format!(
            "revocation failed: {}",
            response.status()
        )));
    }
    Ok(())
}

/// Reads an HTTP/1.x request head and returns its request target, if it is a GET.
async fn read_request_target(stream: &mut tokio::net::TcpStream) -> Result<Option<String>> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 || head.len() + n > MAX_HEAD {
            return Ok(None);
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    Ok(match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) => Some(target.to_owned()),
        _ => None,
    })
}

async fn receive_code_within(
    expected_state: &str,
    listener: &TcpListener,
    request_timeout: Duration,
) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let request = tokio::time::timeout(request_timeout, read_request_target(&mut stream));
        let target = match request.await {
            Ok(Ok(Some(target))) => target,
            _ => continue,
        };
        let url = match Url::parse("http://localhost").and_then(|base| base.join(&target)) {
            Err(_) => {
                respond("Invalid request.", "400 Bad Request", &mut stream).await;
                continue;
            }
            Ok(url) => url,
        };
        if url.path() != "/" {
            respond("", "404 Not Found", &mut stream).await;
            continue;
        }
        if !url
            .query_pairs()
            .any(|(k, v)| k == "state" && v == expected_state)
        {
            respond("Unexpected request.", "400 Bad Request", &mut stream).await;
            continue;
        }
        let outcome = redirect_code(expected_state, &url);
        let (status, body) = match &outcome {
            Err(_) => (
                "400 Bad Request",
                "Login failed. See the terminal for details.",
            ),
            Ok(_) => (
                "200 OK",
                "Lokal Drive is connected. You can close this tab.",
            ),
        };
        respond(body, status, &mut stream).await;
        return outcome;
    }
}

/// The authorization code in Google's redirect, once its state matches the one sent.
fn redirect_code(expected_state: &str, url: &Url) -> Result<String> {
    let param = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    if param("state").as_deref() != Some(expected_state) {
        return Err(Error::OAuth("state mismatch in OAuth redirect".to_owned()));
    }
    if let Some(error) = param("error") {
        return Err(Error::OAuth(format!("authorization refused: {error}")));
    }
    param("code").ok_or_else(|| Error::OAuth("redirect without code".to_owned()))
}

async fn respond(body: &str, status: &str, stream: &mut tokio::net::TcpStream) {
    let html =
        format!("<!doctype html><meta charset=utf-8><title>Lokal Drive</title><p>{body}</p>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    // The browser closing early must not fail the login.
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn token_request(
    endpoints: &OAuthEndpoints,
    form: &[(&str, &str)],
    http: &reqwest::Client,
) -> Result<TokenResponse> {
    let response = http.post(endpoints.token.clone()).form(form).send().await?;
    if response.status().is_success() {
        return Ok(response.json().await?);
    }
    let status = response.status();
    let message = match response.json::<OAuthErrorBody>().await {
        Err(_) => status.to_string(),
        Ok(body) => match body.error_description {
            None => body.error,
            Some(desc) => format!("{}: {desc}", body.error),
        },
    };
    Err(Error::OAuth(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn authorize_url_requests_offline_drive_access_with_pkce() {
        let pkce = Pkce::from_verifier("v".repeat(43));
        let url = authorize_url(
            &client(),
            &OAuthEndpoints::google().unwrap(),
            &pkce,
            "http://127.0.0.1:4242",
            "st",
        );
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["scope"], DRIVE_SCOPE);
        assert_eq!(q["code_challenge"], pkce.challenge);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:4242");
        assert_eq!(q["state"], "st");
        assert!(!url.as_str().contains("secret"), "secret must not leak");
    }

    fn client() -> ClientCredentials {
        ClientCredentials {
            client_id: "id.apps.googleusercontent.com".to_owned(),
            client_secret: "secret".to_owned(),
        }
    }

    #[test]
    fn debug_output_redacts_the_client_secret() {
        assert!(!format!("{:?}", client()).contains("secret\""));
    }

    #[test]
    fn debug_output_redacts_the_tokens() {
        let tokens = TokenResponse {
            access_token: "ya29.secret".to_owned(),
            expires_in: 3599,
            refresh_token: Some("1//secret".to_owned()),
        };
        let shown = format!("{tokens:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("3599"));
    }

    fn endpoints_for(server: &MockServer) -> OAuthEndpoints {
        let base = Url::parse(&server.uri()).unwrap();
        OAuthEndpoints {
            authorize: base.join("/auth").unwrap(),
            revoke: base.join("/revoke").unwrap(),
            token: base.join("/token").unwrap(),
        }
    }

    #[tokio::test]
    async fn exchange_code_sends_verifier_and_parses_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code_verifier=verif"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at", "expires_in": 3599, "refresh_token": "rt",
                "scope": DRIVE_SCOPE, "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        let tokens = exchange_code(
            &client(),
            "code",
            &endpoints_for(&server),
            &reqwest::Client::new(),
            &Pkce::from_verifier("verif".to_owned()),
            "http://127.0.0.1:1",
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "at");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt"));
    }

    async fn get(addr: std::net::SocketAddr, target: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    /// Another local program cannot end the login: neither with a wrong state nor by
    /// connecting and staying silent.
    #[tokio::test]
    async fn loopback_ignores_wrong_states_and_silent_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            receive_code_within("good", &listener, Duration::from_millis(200)).await
        });
        assert!(
            get(addr, "/?state=evil&code=x")
                .await
                .starts_with("HTTP/1.1 400")
        );
        let _silent = TcpStream::connect(addr).await.unwrap();
        assert!(
            get(addr, "/?state=good&code=right")
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(server.await.unwrap().unwrap(), "right");
    }

    #[tokio::test]
    async fn loopback_reports_user_denial() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { receive_code("s", &listener).await });
        get(addr, "/?state=s&error=access_denied").await;
        let err = server.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[tokio::test]
    async fn loopback_returns_code_and_ignores_other_paths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { receive_code("good", &listener).await });
        assert!(get(addr, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(
            get(addr, "/?state=good&code=4%2Fabc")
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(server.await.unwrap().unwrap(), "4/abc");
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        let pkce = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_owned());
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_valid_pkce_verifiers() {
        let a = random_token().unwrap();
        assert_eq!(a.len(), 43);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_ne!(a, random_token().unwrap());
    }

    #[tokio::test]
    async fn token_errors_carry_google_description() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        let err = refresh_access_token(
            &client(),
            &endpoints_for(&server),
            &reqwest::Client::new(),
            "rt",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid_grant: Token has been expired")
        );
    }
}
