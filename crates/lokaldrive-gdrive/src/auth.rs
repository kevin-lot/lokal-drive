//! OAuth 2.0 for installed applications: PKCE (S256) with a loopback redirect.
//! See <https://developers.google.com/identity/protocols/oauth2/native-app>.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lokaldrive_core::api::RemoteCause;
use lokaldrive_exit::OrError as _;
use lokaldrive_login::AccessToken;
use lokaldrive_login::ClientId;
use lokaldrive_login::ClientSecret;
use lokaldrive_login::LoginCode;
use lokaldrive_login::LoginState;
use lokaldrive_login::PkceChallenge;
use lokaldrive_login::PkceVerifier;
use lokaldrive_login::RedirectUri;
use lokaldrive_login::RefreshToken;
use reqwest::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::time;
use url::Url;

use crate::ApiFailure;
use crate::DriveError;
use crate::Param;
use crate::param;

/// Full Drive access: required to see files created by other applications.
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";

/// How long `login` waits for the user to finish consenting in the browser.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// The OAuth codes for a login or a client that Google does not accept any more.
const LOGIN_REFUSED: &[&str] = &[
    "deleted_client",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
];
/// How long a connection to the loopback redirect may take to send its request: a silent one
/// must not hold the browser's back.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The user's own OAuth client ("Desktop app" type in Google Cloud Console).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: ClientId,
    pub client_secret: ClientSecret,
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
    ///
    /// # Errors
    /// Fails when a URL of Google is not correct.
    pub fn google() -> Result<Self, DriveError> {
        let authorize = Url::parse("https://accounts.google.com/o/oauth2/v2/auth").or_error()?;
        let revoke = Url::parse("https://oauth2.googleapis.com/revoke").or_error()?;
        let token = Url::parse("https://oauth2.googleapis.com/token").or_error()?;
        return Ok(Self {
            authorize,
            revoke,
            token,
        });
    }
}

/// A PKCE verifier and its S256 challenge (RFC 7636).
#[derive(Debug, Clone)]
pub struct Pkce {
    pub challenge: PkceChallenge,
    pub verifier: PkceVerifier,
}

impl Pkce {
    /// The verifier with its challenge.
    ///
    /// # Errors
    /// Fails when the hash is not a challenge.
    pub fn from_verifier(verifier: PkceVerifier) -> Result<Self, DriveError> {
        let hash = URL_SAFE_NO_PAD.encode(Sha256::digest(
            verifier.as_str().as_bytes(),
        ));
        let challenge = PkceChallenge::new(&hash)
            .map_err(|error| return DriveError::OAuth(error.to_string()))
            .or_error()?;
        return Ok(Self { challenge, verifier });
    }

    /// A new verifier from random bytes, for one login.
    ///
    /// # Errors
    /// Fails when the system gives no random bytes.
    pub fn generate() -> Result<Self, DriveError> {
        let verifier = PkceVerifier::new(&random_token().or_error()?)
            .map_err(|error| return DriveError::OAuth(error.to_string()))
            .or_error()?;
        return Self::from_verifier(verifier);
    }
}

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: AccessToken,
    pub expires_in: u64,
    pub refresh_token: Option<RefreshToken>,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error: String,
    error_description: Option<String>,
}

/// Builds the consent URL the user opens in a browser.
#[must_use = "it only builds the URL: the caller must open it"]
pub fn authorize_url(
    client: &ClientCredentials,
    endpoints: &OAuthEndpoints,
    pkce: &Pkce,
    redirect_uri: &RedirectUri,
    state: &LoginState,
) -> Url {
    let mut url = endpoints.authorize.clone();
    url.query_pairs_mut()
        .append_pair("client_id", client.client_id.as_str())
        .append_pair("redirect_uri", redirect_uri.as_str())
        .append_pair("response_type", "code")
        .append_pair("scope", DRIVE_SCOPE)
        .append_pair(
            "code_challenge",
            pkce.challenge.as_str(),
        )
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state.as_str())
        // Offline access + forced consent so Google always returns a refresh token.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    return url;
}

/// Exchanges the authorization code for tokens.
///
/// # Errors
/// Fails when the request fails or when Google refuses the code.
pub async fn exchange_code(
    client: &ClientCredentials,
    code: &LoginCode,
    endpoints: &OAuthEndpoints,
    http: &reqwest::Client,
    pkce: &Pkce,
    redirect_uri: &RedirectUri,
) -> Result<TokenResponse, DriveError> {
    return token_request(
        endpoints,
        &[
            param("grant_type", "authorization_code"),
            param("code", code.as_str()),
            param("redirect_uri", redirect_uri.as_str()),
            param("code_verifier", pkce.verifier.as_str()),
            param("client_id", client.client_id.as_str()),
            param(
                "client_secret",
                client.client_secret.as_str(),
            ),
        ],
        http,
    )
    .await;
}

/// A new state from random bytes, for one login.
///
/// # Errors
/// Fails when the system gives no random bytes.
pub fn new_state() -> Result<LoginState, DriveError> {
    return random_token().map(LoginState::new);
}

/// 32 random bytes, base64url-encoded: 43 characters, valid as PKCE verifier and as `state`.
pub(crate) fn random_token() -> Result<String, DriveError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| return DriveError::OAuth(format!("no randomness: {error}")))
        .or_error()?;
    return Ok(URL_SAFE_NO_PAD.encode(bytes));
}

/// Waits for the browser on the loopback redirect, and returns the authorization code.
/// Other requests on the port get an answer but cannot stop the login: other paths, wrong `state`.
///
/// # Errors
/// Fails when the port gives no connection or when Google refuses the login.
pub async fn receive_code(
    expected_state: &LoginState,
    listener: &TcpListener,
) -> Result<LoginCode, DriveError> {
    return receive_code_within(
        expected_state,
        listener,
        REQUEST_TIMEOUT,
    )
    .await;
}

/// Obtains a fresh access token from a refresh token.
///
/// # Errors
/// Fails when the request fails or when Google refuses the refresh token.
pub async fn refresh_access_token(
    client: &ClientCredentials,
    endpoints: &OAuthEndpoints,
    http: &reqwest::Client,
    refresh_token: &RefreshToken,
) -> Result<TokenResponse, DriveError> {
    return token_request(
        endpoints,
        &[
            param("grant_type", "refresh_token"),
            param("refresh_token", refresh_token.as_str()),
            param("client_id", client.client_id.as_str()),
            param(
                "client_secret",
                client.client_secret.as_str(),
            ),
        ],
        http,
    )
    .await;
}

/// Revokes a token at Google. Used by `logout`.
///
/// # Errors
/// Fails when the request fails or when Google refuses it.
pub async fn revoke(
    endpoints: &OAuthEndpoints,
    http: &reqwest::Client,
    token: &RefreshToken,
) -> Result<(), DriveError> {
    let response = http
        .post(endpoints.revoke.clone())
        .form(&[param("token", token.as_str())])
        .send()
        .await
        .or_error()?;
    if !response.status().is_success() {
        return Err(DriveError::OAuth(format!(
            "revocation failed: {}",
            response.status()
        )));
    }
    return Ok(());
}

/// The error of Google, with its description when there is one.
fn error_text(body: OAuthErrorBody) -> String {
    match body.error_description {
        None => return body.error,
        Some(description) => return format!("{}: {description}", body.error),
    }
}

/// Reads an HTTP/1.x request head and returns its request target, if it is a GET.
async fn read_request_target(stream: &mut TcpStream) -> Result<Option<String>, DriveError> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    while !head.windows(4).any(|w| return w == b"\r\n\r\n") {
        let count = stream.read(&mut chunk).await.or_error()?;
        let read = chunk.get(..count).unwrap_or_default();
        if read.is_empty() || head.len().saturating_add(read.len()) > MAX_HEAD {
            return Ok(None);
        }
        head.extend_from_slice(read);
    }
    let head = String::from_utf8_lossy(&head);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    return Ok(match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) => Some(target.to_owned()),
        _ => None,
    });
}

async fn receive_code_within(
    expected_state: &LoginState,
    listener: &TcpListener,
    request_timeout: Duration,
) -> Result<LoginCode, DriveError> {
    loop {
        let (mut stream, _) = listener.accept().await.or_error()?;
        let request = time::timeout(
            request_timeout,
            read_request_target(&mut stream),
        );
        let target = match request.await {
            Ok(Ok(Some(target))) => target,
            _ => continue,
        };
        let url = match Url::parse("http://localhost").and_then(|base| return base.join(&target)) {
            Err(_) => {
                respond(
                    "Invalid request.",
                    "400 Bad Request",
                    &mut stream,
                )
                .await;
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
            .any(|(key, value)| return key == "state" && value == expected_state.as_str())
        {
            respond(
                "Unexpected request.",
                "400 Bad Request",
                &mut stream,
            )
            .await;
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
fn redirect_code(
    expected_state: &LoginState,
    url: &Url,
) -> Result<LoginCode, DriveError> {
    let param = |key: &str| {
        return url
            .query_pairs()
            .find(|(name, _)| return name == key)
            .map(|(_, value)| return value.into_owned());
    };
    if param("state").as_deref() != Some(expected_state.as_str()) {
        return Err(DriveError::OAuth(
            "state mismatch in OAuth redirect".to_owned(),
        ));
    }
    match param("error") {
        None => {}
        Some(error) => {
            return Err(DriveError::OAuth(format!(
                "authorization refused: {error}"
            )));
        }
    }
    return param("code")
        .map(LoginCode::new)
        .ok_or_else(|| return DriveError::OAuth("redirect without code".to_owned()));
}

/// The error for the answer of Google. A new sign-in corrects only the codes of `LOGIN_REFUSED`.
fn refusal(body: OAuthErrorBody) -> DriveError {
    if LOGIN_REFUSED.contains(&body.error.as_str()) {
        return DriveError::LoginRefused(error_text(body));
    }
    return DriveError::OAuth(error_text(body));
}

async fn respond(
    body: &str,
    status: &str,
    stream: &mut TcpStream,
) {
    let html = format!("<!doctype html><meta charset=utf-8><title>Lokal Drive</title><p>{body}</p>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    // The browser closing early must not fail the login.
    match stream.write_all(response.as_bytes()).await {
        Err(error) => {
            tracing::debug!("the browser did not read the answer: {error}");
        }
        Ok(()) => {}
    }
    match stream.shutdown().await {
        Err(error) => {
            tracing::debug!("the browser closed the connection first: {error}");
        }
        Ok(()) => {}
    }
}

async fn token_request(
    endpoints: &OAuthEndpoints,
    form: &[Param<'_>],
    http: &reqwest::Client,
) -> Result<TokenResponse, DriveError> {
    let response = http.post(endpoints.token.clone()).form(form).send().await.or_error()?;
    if response.status().is_success() {
        return response.json().await.map_err(Into::into);
    }
    let status = response.status();
    // A failure of Google, not of the login: the callers try again later.
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(DriveError::Api(ApiFailure {
            // No request can go without a token: all of them wait.
            cause: RemoteCause::RateLimited,
            message: "the sign-in service has a problem".to_owned(),
            status: status.as_u16(),
        }));
    }
    match response.json::<OAuthErrorBody>().await {
        Err(_) => return Err(DriveError::OAuth(status.to_string())),
        Ok(body) => return Err(refusal(body)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;

    use lokaldrive_core::api::RemoteError;
    use tokio::net::TcpStream;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::body_string_contains;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    use super::*;
    use crate::testing;

    /// The verifier in the example of RFC 7636.
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

    #[tokio::test]
    async fn an_outage_of_the_token_server_is_tried_again() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;
        let error = refresh_access_token(
            &testing::client_credentials(),
            &testing::endpoints(&server),
            &reqwest::Client::new(),
            &RefreshToken::new("rt").unwrap(),
        )
        .await
        .unwrap_err();
        assert!(RemoteError::from(error).transient);
    }

    #[test]
    fn authorize_url_requests_offline_drive_access_with_pkce() {
        let pkce = Pkce::from_verifier(PkceVerifier::new(&"v".repeat(43)).unwrap()).unwrap();
        let url = authorize_url(
            &testing::client_credentials(),
            &OAuthEndpoints::google().unwrap(),
            &pkce,
            &RedirectUri::new("http://127.0.0.1:4242"),
            &LoginState::new("st"),
        );
        let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(params["scope"], DRIVE_SCOPE);
        assert_eq!(
            params["code_challenge"],
            pkce.challenge.as_str()
        );
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["access_type"], "offline");
        assert_eq!(
            params["redirect_uri"],
            "http://127.0.0.1:4242"
        );
        assert_eq!(params["state"], "st");
        assert!(
            !url.as_str().contains("cs"),
            "secret must not leak"
        );
    }

    #[test]
    fn debug_output_redacts_the_client_secret() {
        assert!(!format!("{:?}", testing::client_credentials()).contains("cs"));
    }

    #[test]
    fn debug_output_redacts_the_tokens() {
        let tokens = TokenResponse {
            access_token: AccessToken::new("ya29.secret").unwrap(),
            expires_in: 3599,
            refresh_token: Some(RefreshToken::new("1//secret").unwrap()),
        };
        let shown = format!("{tokens:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("3599"));
    }

    #[tokio::test]
    async fn exchange_code_sends_verifier_and_parses_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains(
                "grant_type=authorization_code",
            ))
            .and(body_string_contains(
                "code_verifier=dBjftJeZ4CVP",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "at", "expires_in": 3599_i32, "refresh_token": "rt",
                    "scope": DRIVE_SCOPE, "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;
        let tokens = exchange_code(
            &testing::client_credentials(),
            &LoginCode::new("code"),
            &testing::endpoints(&server),
            &reqwest::Client::new(),
            &Pkce::from_verifier(PkceVerifier::new(VERIFIER).unwrap()).unwrap(),
            &RedirectUri::new("http://127.0.0.1:1"),
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token.as_str(), "at");
        assert_eq!(
            tokens.refresh_token,
            Some(RefreshToken::new("rt").unwrap())
        );
    }

    async fn get(
        addr: SocketAddr,
        target: &str,
    ) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        return out;
    }

    /// Another local program cannot end the login: neither with a wrong state nor by
    /// connecting and staying silent.
    #[tokio::test]
    async fn loopback_ignores_wrong_states_and_silent_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            return receive_code_within(
                &LoginState::new("good"),
                &listener,
                Duration::from_millis(200),
            )
            .await;
        });
        assert!(get(addr, "/?state=evil&code=x").await.starts_with("HTTP/1.1 400"));
        let _silent = TcpStream::connect(addr).await.unwrap();
        assert!(get(addr, "/?state=good&code=right").await.starts_with("HTTP/1.1 200"));
        assert_eq!(
            server.await.unwrap().unwrap().as_str(),
            "right"
        );
    }

    #[tokio::test]
    async fn loopback_reports_user_denial() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { return receive_code(&LoginState::new("s"), &listener).await });
        get(addr, "/?state=s&error=access_denied").await;
        let err = server.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[tokio::test]
    async fn loopback_returns_code_and_ignores_other_paths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { return receive_code(&LoginState::new("good"), &listener).await });
        assert!(get(addr, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(get(addr, "/?state=good&code=4%2Fabc").await.starts_with("HTTP/1.1 200"));
        assert_eq!(
            server.await.unwrap().unwrap().as_str(),
            "4/abc"
        );
    }

    #[test]
    fn only_a_refused_login_asks_for_a_new_sign_in() {
        let answer = |error: &str| {
            return refusal(OAuthErrorBody {
                error: error.to_owned(),
                error_description: None,
            });
        };
        for code in [
            "deleted_client",
            "invalid_client",
            "invalid_grant",
        ] {
            let error = answer(code);
            assert!(
                matches!(error, DriveError::LoginRefused(_)),
                "{error}"
            );
        }
        let error = answer("temporarily_unavailable");
        assert!(
            matches!(error, DriveError::OAuth(_)),
            "{error}"
        );
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        let pkce = Pkce::from_verifier(PkceVerifier::new(VERIFIER).unwrap()).unwrap();
        assert_eq!(
            pkce.challenge.as_str(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_valid_pkce_verifiers() {
        let first = random_token().unwrap();
        PkceVerifier::new(&first).unwrap();
        assert_ne!(first, random_token().unwrap());
    }

    #[tokio::test]
    async fn token_errors_carry_google_description() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": "invalid_grant", "error_description": "Token has been expired or revoked."
                })),
            )
            .mount(&server)
            .await;
        let err = refresh_access_token(
            &testing::client_credentials(),
            &testing::endpoints(&server),
            &reqwest::Client::new(),
            &RefreshToken::new("rt").unwrap(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, DriveError::LoginRefused(_)),
            "{err}"
        );
        assert!(err.to_string().contains("invalid_grant: Token has been expired"));
    }
}
