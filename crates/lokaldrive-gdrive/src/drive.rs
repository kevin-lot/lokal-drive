//! Minimal Google Drive v3 client: token management, retries and folder listing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

use crate::auth::{self, OAuthEndpoints};
use crate::credentials::StoredCredentials;
use crate::{Error, Result};

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,md5Checksum";
const MAX_ATTEMPTS: u32 = 6;
/// Attempts when the server cannot be reached at all.
const MAX_CONNECT_ATTEMPTS: u32 = 2;
/// Renew access tokens slightly before Google expires them.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// Metadata of a Drive item, as returned by `files.list`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// Absent for folders and Google Docs; Drive encodes it as a string.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub size: Option<u64>,
    pub modified_time: Option<String>,
    pub md5_checksum: Option<String>,
}

impl DriveFile {
    #[must_use]
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    /// Google Docs/Sheets/Slides… have no binary content.
    #[must_use]
    pub fn is_google_app(&self) -> bool {
        self.mime_type.starts_with(GOOGLE_APPS_PREFIX) && !self.is_folder()
    }
}

pub(crate) fn de_opt_u64<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|s| s.parse().map_err(serde::de::Error::custom))
        .transpose()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    error: ApiError,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    message: String,
    #[serde(default)]
    errors: Vec<ApiErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorDetail {
    reason: String,
}

struct AccessToken {
    value: String,
    expires_at: Instant,
}

/// Reads the stored credentials again (blocking), so a new `lokaldrive login` is picked up
/// without restarting the daemon.
pub type CredentialSource =
    Arc<dyn Fn() -> Result<Option<StoredCredentials>> + Send + Sync + 'static>;

/// Authenticated Drive client. Cheap to share behind an `Arc`.
pub struct DriveClient {
    http: reqwest::Client,
    api_base: Url,
    endpoints: OAuthEndpoints,
    /// Locked with `token`, always after it. `None` until `reload` provides them.
    credentials: Mutex<Option<StoredCredentials>>,
    reload: Option<CredentialSource>,
    token: Mutex<Option<AccessToken>>,
    initial_backoff: Duration,
}

impl DriveClient {
    #[must_use]
    pub fn new(http: reqwest::Client, credentials: StoredCredentials) -> Self {
        Self::with_endpoints(
            http,
            credentials,
            Url::parse("https://www.googleapis.com/drive/v3/").expect("valid"),
            OAuthEndpoints::default(),
        )
    }

    /// Overrides Google's URLs, for tests.
    #[must_use]
    pub fn with_endpoints(
        http: reqwest::Client,
        credentials: StoredCredentials,
        api_base: Url,
        endpoints: OAuthEndpoints,
    ) -> Self {
        Self {
            http,
            api_base,
            endpoints,
            credentials: Mutex::new(Some(credentials)),
            reload: None,
            token: Mutex::new(None),
            initial_backoff: Duration::from_millis(500),
        }
    }

    /// A client that reads its credentials from `source` when it first needs them, and again
    /// until it gets them: the daemon starts before the session's keyring is available.
    #[must_use]
    pub fn from_source(http: reqwest::Client, source: CredentialSource) -> Self {
        Self::from_source_with_endpoints(
            http,
            source,
            Url::parse("https://www.googleapis.com/drive/v3/").expect("valid"),
            OAuthEndpoints::default(),
        )
    }

    /// [`Self::from_source`] with other URLs than Google's, for tests.
    #[must_use]
    pub fn from_source_with_endpoints(
        http: reqwest::Client,
        source: CredentialSource,
        api_base: Url,
        endpoints: OAuthEndpoints,
    ) -> Self {
        Self {
            http,
            api_base,
            endpoints,
            credentials: Mutex::new(None),
            reload: Some(source),
            token: Mutex::new(None),
            initial_backoff: Duration::from_millis(500),
        }
    }

    /// When Google revokes the login, reads the credentials again from `source`: once the user
    /// signed in again, the client resumes on its own.
    #[must_use]
    pub fn reload_credentials_from(mut self, source: CredentialSource) -> Self {
        self.reload = Some(source);
        self
    }

    #[cfg(test)]
    fn with_initial_backoff(mut self, backoff: Duration) -> Self {
        self.initial_backoff = backoff;
        self
    }

    async fn access_token(&self) -> Result<String> {
        let mut token = self.token.lock().await;
        if let Some(t) = token.as_ref()
            && Instant::now() < t.expires_at
        {
            return Ok(t.value.clone());
        }
        let mut slot = self.credentials.lock().await;
        let current = self.current_credentials(&mut slot).await?;
        let fresh = match self.refresh(&current).await {
            Err(Error::OAuth(message)) if message.starts_with("invalid_grant") => {
                match self.reloaded(&current).await {
                    Some(newer) => {
                        let fresh = self.refresh(&newer).await?;
                        tracing::info!("using the new Google login");
                        *slot = Some(newer);
                        fresh
                    }
                    None => return Err(Error::OAuth(message)),
                }
            }
            other => other?,
        };
        drop(slot);
        let lifetime = Duration::from_secs(fresh.expires_in).saturating_sub(EXPIRY_MARGIN);
        *token = Some(AccessToken {
            value: fresh.access_token.clone(),
            expires_at: Instant::now() + lifetime,
        });
        Ok(fresh.access_token)
    }

    async fn refresh(&self, credentials: &StoredCredentials) -> Result<auth::TokenResponse> {
        auth::refresh_access_token(
            &self.http,
            &self.endpoints,
            &credentials.client,
            &credentials.refresh_token,
        )
        .await
    }

    /// The credentials in `slot`, read from the source the first time.
    async fn current_credentials(
        &self,
        slot: &mut Option<StoredCredentials>,
    ) -> Result<StoredCredentials> {
        if let Some(current) = slot.as_ref() {
            return Ok(current.clone());
        }
        let loaded = self.load().await?;
        *slot = Some(loaded.clone());
        Ok(loaded)
    }

    /// The credentials from the source; an error until they are there.
    async fn load(&self) -> Result<StoredCredentials> {
        let source = Arc::clone(self.reload.as_ref().ok_or(Error::NotLoggedIn)?);
        tokio::task::spawn_blocking(move || source())
            .await
            .map_err(|e| Error::Credentials(e.to_string()))??
            .ok_or(Error::NotLoggedIn)
    }

    /// Stored credentials that differ from `current`, if any.
    async fn reloaded(&self, current: &StoredCredentials) -> Option<StoredCredentials> {
        let source = Arc::clone(self.reload.as_ref()?);
        match tokio::task::spawn_blocking(move || source()).await {
            Ok(Ok(Some(stored))) if stored != *current => Some(stored),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                tracing::debug!("cannot read the credentials again: {e}");
                None
            }
            Err(e) => {
                tracing::debug!("cannot read the credentials again: {e}");
                None
            }
        }
    }

    async fn invalidate_token(&self) {
        *self.token.lock().await = None;
    }

    /// GET a Drive endpoint and parse its JSON response.
    pub(crate) async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        Ok(self.get(endpoint, query).await?.json().await?)
    }

    /// GET a Drive endpoint, retrying rate limits and server errors with exponential backoff.
    /// Returns the successful response with its body unread.
    pub(crate) async fn get(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let url = self.api_base.join(endpoint).expect("static endpoint");
        self.send(reqwest::Method::GET, url, query, None).await
    }

    /// Base URL of the media upload endpoints.
    pub(crate) fn upload_base(&self) -> Url {
        self.api_base
            .join("../../upload/drive/v3/")
            .expect("valid upload base")
    }

    pub(crate) fn api_url(&self, endpoint: &str) -> Url {
        self.api_base.join(endpoint).expect("static endpoint")
    }

    /// Sends a request with an optional JSON body, retrying rate limits and server errors with
    /// exponential backoff. Returns the successful response with its body unread.
    pub(crate) async fn send(
        &self,
        method: reqwest::Method,
        url: Url,
        query: &[(&str, &str)],
        json: Option<&serde_json::Value>,
    ) -> Result<reqwest::Response> {
        self.send_with(method, url, query, |request| match json {
            Some(body) => request.json(body),
            None => request,
        })
        .await
    }

    /// Like [`Self::send`] with a raw body (multipart uploads), resent on each retry.
    pub(crate) async fn send_bytes(
        &self,
        method: reqwest::Method,
        url: Url,
        query: &[(&str, &str)],
        content_type: &str,
        body: &[u8],
    ) -> Result<reqwest::Response> {
        self.send_with(method, url, query, |request| {
            request
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(body.to_vec())
        })
        .await
    }

    pub(crate) async fn send_with(
        &self,
        method: reqwest::Method,
        url: Url,
        query: &[(&str, &str)],
        attach: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let mut backoff = self.initial_backoff;
        let mut attempt = 1;
        loop {
            let token = self.access_token().await?;
            let request = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(token)
                .query(query);
            match attach(request).send().await {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body: Option<ApiErrorBody> = r.json().await.ok();
                    // Access token revoked or expired early: renew it once, and retry.
                    let renew = status == 401 && attempt == 1;
                    if renew {
                        self.invalidate_token().await;
                    }
                    let give_up = !is_retryable(status, body.as_ref()) || attempt >= MAX_ATTEMPTS;
                    if !renew && give_up {
                        let message =
                            body.map_or_else(|| format!("HTTP {status}"), |b| b.error.message);
                        return Err(Error::Api { status, message });
                    }
                }
                // Cannot connect at all (offline): retry once, then report it quickly. The
                // keeper, the uploader and the poller try again on their own schedule.
                Err(e) if e.is_connect() && attempt < MAX_CONNECT_ATTEMPTS => {}
                Err(e) if e.is_timeout() && !e.is_connect() && attempt < MAX_ATTEMPTS => {}
                Err(e) => return Err(e.into()),
            }
            tracing::debug!(attempt, ?backoff, "retrying Drive request");
            tokio::time::sleep(jittered(backoff)).await;
            backoff = backoff.saturating_mul(2);
            attempt += 1;
        }
    }

    /// A fresh access token, for requests built outside [`Self::send`] (upload bodies).
    pub(crate) async fn bearer(&self) -> Result<String> {
        self.access_token().await
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Email address of the connected account.
    pub async fn account_email(&self) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct About {
            user: User,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct User {
            email_address: String,
        }
        let about: About = self
            .get_json("about", &[("fields", "user(emailAddress)")])
            .await?;
        Ok(about.user.email_address)
    }

    /// Lists the non-trashed children of a folder (`"root"` for the top of My Drive),
    /// folders first, following pagination.
    pub async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>> {
        let q = format!(
            "'{}' in parents and trashed = false",
            escape_query(folder_id)
        );
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut files = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = vec![
                ("q", q.as_str()),
                ("fields", fields.as_str()),
                ("pageSize", "1000"),
                ("orderBy", "folder,name"),
                ("spaces", "drive"),
            ];
            if let Some(token) = page_token.as_deref() {
                query.push(("pageToken", token));
            }
            let page: FileList = self.get_json("files", &query).await?;
            files.extend(page.files);
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => return Ok(files),
            }
        }
    }

    /// Resolves a `/`-separated path from the root of My Drive.
    ///
    /// Returns `None` for the root itself. Fails on duplicate names: local disambiguation
    /// (`PLAN.md` §5.1) arrives with the metadata store in M1.
    pub async fn resolve_path(&self, path: &str) -> Result<Option<DriveFile>> {
        let mut current: Option<DriveFile> = None;
        for component in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            let parent_id = match &current {
                None => "root".to_owned(),
                Some(f) if f.is_folder() => f.id.clone(),
                Some(_) => return Err(Error::NotFound(path.to_owned())),
            };
            let mut matches: Vec<_> = self
                .list_children(&parent_id)
                .await?
                .into_iter()
                .filter(|f| f.name == component)
                .collect();
            current = match matches.len() {
                0 => return Err(Error::NotFound(path.to_owned())),
                1 => matches.pop(),
                count => {
                    return Err(Error::Ambiguous {
                        name: component.to_owned(),
                        count,
                    });
                }
            };
        }
        Ok(current)
    }
}

fn is_retryable(status: u16, body: Option<&ApiErrorBody>) -> bool {
    match status {
        429 | 500 | 502 | 503 | 504 => true,
        403 => body.is_some_and(|b| {
            b.error.errors.iter().any(|d| {
                matches!(
                    d.reason.as_str(),
                    "rateLimitExceeded" | "userRateLimitExceeded"
                )
            })
        }),
        _ => false,
    }
}

/// Adds up to 25 % random jitter so concurrent clients do not retry in lockstep.
fn jittered(base: Duration) -> Duration {
    let mut byte = [0u8; 1];
    let _ = getrandom::fill(&mut byte);
    base + base.mul_f64(f64::from(byte[0]) / 255.0 / 4.0)
}

/// Escapes a literal for the Drive query language.
fn escape_query(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::ClientCredentials;
    use wiremock::matchers::{
        body_string_contains, header, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn file(id: &str, name: &str, mime: &str) -> serde_json::Value {
        serde_json::json!({ "id": id, "name": name, "mimeType": mime })
    }

    async fn client_for(server: &MockServer) -> DriveClient {
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at", "expires_in": 3599
            })))
            .mount(server)
            .await;
        let base = Url::parse(&server.uri()).unwrap();
        DriveClient::with_endpoints(
            reqwest::Client::new(),
            StoredCredentials {
                client: ClientCredentials {
                    client_id: "id".to_owned(),
                    client_secret: "cs".to_owned(),
                },
                refresh_token: "rt".to_owned(),
            },
            base.join("/drive/v3/").unwrap(),
            OAuthEndpoints {
                authorize: base.join("/auth").unwrap(),
                token: base.join("/token").unwrap(),
                revoke: base.join("/revoke").unwrap(),
            },
        )
        .with_initial_backoff(Duration::from_millis(1))
    }

    fn credentials(refresh_token: &str) -> StoredCredentials {
        StoredCredentials {
            client: ClientCredentials {
                client_id: "id".to_owned(),
                client_secret: "cs".to_owned(),
            },
            refresh_token: refresh_token.to_owned(),
        }
    }

    /// A client whose stored refresh token is `rt-old`, revoked by Google; `rt-new` works.
    async fn revoked_client(server: &MockServer, stored: &'static str) -> DriveClient {
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("refresh_token=rt-old"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "Token has been expired or revoked."
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("refresh_token=rt-new"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-new", "expires_in": 3599
            })))
            .mount(server)
            .await;
        let base = Url::parse(&server.uri()).unwrap();
        DriveClient::with_endpoints(
            reqwest::Client::new(),
            credentials("rt-old"),
            base.join("/drive/v3/").unwrap(),
            OAuthEndpoints {
                authorize: base.join("/auth").unwrap(),
                token: base.join("/token").unwrap(),
                revoke: base.join("/revoke").unwrap(),
            },
        )
        .reload_credentials_from(Arc::new(move || Ok(Some(credentials(stored)))))
    }

    #[tokio::test]
    async fn a_new_login_is_picked_up_after_google_revokes_the_old_one() {
        let server = MockServer::start().await;
        let client = revoked_client(&server, "rt-new").await;
        assert_eq!(client.access_token().await.unwrap(), "at-new");
        let credentials = client.credentials.lock().await.clone().unwrap();
        assert_eq!(credentials.refresh_token, "rt-new");
    }

    #[tokio::test]
    async fn credentials_are_read_when_first_needed_and_until_they_are_there() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at", "expires_in": 3599
            })))
            .mount(&server)
            .await;
        let base = Url::parse(&server.uri()).unwrap();
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let source_ready = Arc::clone(&ready);
        let client = DriveClient::from_source_with_endpoints(
            reqwest::Client::new(),
            Arc::new(move || {
                if !source_ready.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(Error::Credentials("waiting for the keyring".into()));
                }
                Ok(Some(credentials("rt")))
            }),
            base.join("/drive/v3/").unwrap(),
            OAuthEndpoints {
                authorize: base.join("/auth").unwrap(),
                token: base.join("/token").unwrap(),
                revoke: base.join("/revoke").unwrap(),
            },
        );
        let waiting = client.access_token().await.unwrap_err().to_string();
        assert!(waiting.contains("waiting for the keyring"), "{waiting}");
        ready.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(client.access_token().await.unwrap(), "at");
    }

    #[tokio::test]
    async fn a_revoked_login_stays_an_error_until_the_user_signs_in_again() {
        let server = MockServer::start().await;
        let client = revoked_client(&server, "rt-old").await;
        let error = client.access_token().await.unwrap_err().to_string();
        assert!(error.contains("invalid_grant"), "{error}");
    }

    #[test]
    fn parses_string_sizes_and_kinds() {
        let f: DriveFile = serde_json::from_value(serde_json::json!({
            "id": "1", "name": "a.pdf", "mimeType": "application/pdf", "size": "1234"
        }))
        .unwrap();
        assert_eq!(f.size, Some(1234));
        assert!(!f.is_folder() && !f.is_google_app());
        let doc: DriveFile =
            serde_json::from_value(file("2", "Doc", "application/vnd.google-apps.document"))
                .unwrap();
        assert!(doc.is_google_app() && doc.size.is_none());
    }

    #[test]
    fn escapes_query_literals() {
        assert_eq!(escape_query(r"it's a\b"), r"it\'s a\\b");
    }

    #[tokio::test]
    async fn list_children_follows_pagination_with_bearer_token() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(header("authorization", "Bearer at"))
            .and(query_param("q", "'root' in parents and trashed = false"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [file("1", "Documents", FOLDER_MIME)], "nextPageToken": "p2"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("pageToken", "p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [file("2", "notes.txt", "text/plain")]
            })))
            .mount(&server)
            .await;

        let names: Vec<_> = client
            .list_children("root")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["Documents", "notes.txt"]);
    }

    #[tokio::test]
    async fn retries_rate_limits_then_succeeds() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": { "code": 403, "message": "Rate Limit Exceeded",
                           "errors": [{ "reason": "userRateLimitExceeded" }] }
            })))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "files": [] })),
            )
            .mount(&server)
            .await;
        assert_eq!(
            client.list_children("root").await.unwrap(),
            Vec::<DriveFile>::new()
        );
    }

    #[tokio::test]
    async fn unreachable_servers_fail_fast() {
        let server = MockServer::start().await;
        let mut client = client_for(&server).await;
        // Nothing listens on port 9 (discard) of localhost: connection refused at once.
        client.api_base = Url::parse("http://127.0.0.1:9/drive/v3/").unwrap();
        client.initial_backoff = Duration::from_millis(200);
        let started = Instant::now();
        let err = client.list_children("root").await.unwrap_err();
        assert!(matches!(err, Error::Http(ref e) if e.is_connect()), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn does_not_retry_permission_errors() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": { "code": 403, "message": "Insufficient permissions",
                           "errors": [{ "reason": "insufficientFilePermissions" }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = client.list_children("root").await.unwrap_err();
        assert!(matches!(err, Error::Api { status: 403, .. }));
    }

    #[tokio::test]
    async fn resolve_path_walks_folders_and_reports_duplicates() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(query_param("q", "'root' in parents and trashed = false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [file("d1", "Documents", FOLDER_MIME)]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("q", "'d1' in parents and trashed = false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [file("a", "rapport.pdf", "application/pdf"),
                          file("b", "rapport.pdf", "application/pdf"),
                          file("c", "notes.txt", "text/plain")]
            })))
            .mount(&server)
            .await;

        assert_eq!(client.resolve_path("/").await.unwrap(), None);
        let notes = client
            .resolve_path("Documents/notes.txt")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notes.id, "c");
        assert!(matches!(
            client.resolve_path("Documents/rapport.pdf").await,
            Err(Error::Ambiguous { count: 2, .. })
        ));
        assert!(matches!(
            client.resolve_path("Documents/absent").await,
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            client.resolve_path("Documents/notes.txt/x").await,
            Err(Error::NotFound(_))
        ));
    }
}
