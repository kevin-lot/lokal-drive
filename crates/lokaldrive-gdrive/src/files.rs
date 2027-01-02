//! Minimal Google Drive v3 client: token management, retries and folder listing.

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use lokaldrive_core::api::RemoteCause;
use lokaldrive_core::connectivity::Connectivity;
use lokaldrive_core::values::DriveName;
use lokaldrive_core::values::FileId;
use lokaldrive_core::values::InvalidValue;
use lokaldrive_core::values::MimeType;
use lokaldrive_core::values::PageToken;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use lokaldrive_login::AccessToken;
use reqwest::header;
use serde::Deserialize;
use serde::Deserializer;
use serde::de;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use tokio::task;
use tokio::time;
use url::Url;

use crate::ApiFailure;
use crate::DriveError;
use crate::Duplicates;
use crate::Param;
use crate::Reach;
use crate::auth;
use crate::auth::OAuthEndpoints;
use crate::credentials::StoredLogin;
use crate::next_page;
use crate::or_left_out;
use crate::param;
use crate::resumable::Sessions;

/// Reads the stored credentials again (blocking), so a new `lokaldrive login` is picked up
/// without restarting the daemon.
pub type CredentialSource = Arc<dyn Fn() -> Result<Option<StoredLogin>, DriveError> + Send + Sync + 'static>;

/// Google's Drive API.
const DRIVE_API: &str = "https://www.googleapis.com/drive/v3/";
/// Renew access tokens slightly before Google expires them.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime";
const MAX_ATTEMPTS: u32 = 6;
/// Google's access tokens last one hour: a longer lifetime is capped, so that the expiry time
/// never overflows.
const MAX_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);

/// Authenticated Drive client. Cheap to share behind an `Arc`.
pub struct DriveClient {
    api_base: Url,
    /// Set after each request: an answer from Google means online, no answer means offline.
    connectivity: Connectivity,
    /// Locked with `token`, always after it. `None` until `reload` provides them.
    credentials: Mutex<Option<StoredLogin>>,
    endpoints: OAuthEndpoints,
    http: reqwest::Client,
    initial_backoff: Duration,
    /// Drive IDs asked in advance, for the items to create.
    new_ids: Mutex<Vec<FileId>>,
    reload: Option<CredentialSource>,
    token: Mutex<Option<KeptToken>>,
    /// The resumable uploads that a failure left open, for the next try.
    upload_sessions: Sessions,
}

impl DriveClient {
    /// Email address of the connected account.
    ///
    /// # Errors
    /// Fails when the request fails.
    pub async fn account_email(&self) -> Result<String, DriveError> {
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
            .get_json(
                "about",
                &[param("fields", "user(emailAddress)")],
            )
            .await
            .or_error()?;
        return Ok(about.user.email_address);
    }

    pub(crate) fn api_url(
        &self,
        endpoint: &str,
    ) -> Result<Url, DriveError> {
        return self.api_base.join(endpoint).map_err(Into::into);
    }

    /// A client that reads its credentials from `source` when it first needs them, and again
    /// until it gets them: the daemon starts before the session's keyring is available.
    ///
    /// # Errors
    /// Fails when a URL of Google is not correct.
    pub fn from_source(
        http: reqwest::Client,
        source: CredentialSource,
    ) -> Result<Self, DriveError> {
        let base = Url::parse(DRIVE_API).or_error()?;
        let endpoints = OAuthEndpoints::google().or_error()?;
        return Ok(Self::from_source_with_endpoints(
            base,
            endpoints,
            http,
            source,
        ));
    }

    /// [`Self::from_source`] with other URLs than Google's, for tests.
    #[must_use = "the client does nothing before its first request"]
    pub fn from_source_with_endpoints(
        api_base: Url,
        endpoints: OAuthEndpoints,
        http: reqwest::Client,
        source: CredentialSource,
    ) -> Self {
        return Self::build(
            api_base,
            None,
            endpoints,
            http,
            Some(source),
        );
    }

    /// GET a Drive endpoint, retrying rate limits and server errors with exponential backoff.
    /// Returns the successful response with its body unread.
    pub(crate) async fn get(
        &self,
        endpoint: &str,
        query: &[Param<'_>],
    ) -> Result<reqwest::Response, DriveError> {
        let url = self.api_url(endpoint).or_error()?;
        return self.send(None, reqwest::Method::GET, query, url).await;
    }

    /// GET a Drive endpoint and parse its JSON response.
    pub(crate) async fn get_json<T>(
        &self,
        endpoint: &str,
        query: &[Param<'_>],
    ) -> Result<T, DriveError>
    where
        T: DeserializeOwned,
    {
        let found = self.get(endpoint, query).await.or_error()?;
        return found.json().await.map_err(Into::into);
    }

    /// Forgets the access token: the next request gets a new one.
    pub(crate) async fn invalidate_token(&self) {
        *self.token.lock().await = None;
    }

    /// Lists the non-trashed children of a folder (`"root"` for the top of My Drive),
    /// folders first, following pagination.
    ///
    /// # Errors
    /// Fails when a request fails.
    pub async fn list_children(
        &self,
        folder_id: Option<&FileId>,
    ) -> Result<Vec<DriveFile>, DriveError> {
        let filter = format!(
            "'{}' in parents and trashed = false",
            // The name that Drive gives to the root of My Drive.
            folder_id.map_or("root", FileId::as_str)
        );
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut files = Vec::new();
        let mut page_token: Option<PageToken> = None;
        loop {
            let mut query = vec![
                param("q", filter.as_str()),
                param("fields", fields.as_str()),
                param("pageSize", "1000"),
                param("orderBy", "folder,name"),
                param("spaces", "drive"),
            ];
            match &page_token {
                None => {}
                Some(token) => {
                    query.push(param("pageToken", token.as_str()));
                }
            }
            let page: FileList = self.get_json("files", &query).await.or_error()?;
            files.extend(
                page.files
                    .into_iter()
                    .filter_map(|file| return or_left_out(file.try_into())),
            );
            page_token = next_page(page.next_page_token.as_deref()).or_error()?;
            if page_token.is_none() {
                return Ok(files);
            }
        }
    }

    /// Whether Google answers, from the result of the last request.
    pub(crate) const fn network(&self) -> &Connectivity {
        return &self.connectivity;
    }

    /// A client for `credentials`, with the URLs of Google.
    ///
    /// # Errors
    /// Fails when a URL of Google is not correct.
    pub fn new(
        credentials: StoredLogin,
        http: reqwest::Client,
    ) -> Result<Self, DriveError> {
        let base = Url::parse(DRIVE_API).or_error()?;
        let endpoints = OAuthEndpoints::google().or_error()?;
        return Ok(Self::with_endpoints(
            base,
            credentials,
            endpoints,
            http,
        ));
    }

    /// The Drive IDs asked in advance.
    pub(crate) const fn new_ids(&self) -> &Mutex<Vec<FileId>> {
        return &self.new_ids;
    }

    /// Sets the connectivity from the result of a request, and returns the result. An answer
    /// from Google, even an error, means online. No answer means offline.
    pub(crate) fn observe<T>(
        &self,
        result: Result<T, DriveError>,
    ) -> Result<T, DriveError> {
        let reach = match &result {
            Err(error) => error.reach(),
            Ok(_) => Some(Reach::Answer),
        };
        match reach {
            None => {}
            Some(Reach::Answer) => self.connectivity.set_online(),
            Some(Reach::NoAnswer) => self.connectivity.set_offline(),
        }
        return result;
    }

    /// When Google revokes the login, reads the credentials again from `source`: once the user
    /// signed in again, the client resumes on its own.
    #[must_use = "only the returned client reads the credentials again"]
    pub fn reload_credentials_from(
        mut self,
        source: CredentialSource,
    ) -> Self {
        self.reload = Some(source);
        return self;
    }

    /// Finds a `/`-separated path from the root of My Drive.
    /// Returns `None` for the root.
    ///
    /// # Errors
    /// Fails when a request fails, when no item has this path, or on duplicate names.
    pub async fn resolve_path(
        &self,
        path: &str,
    ) -> Result<Option<DriveFile>, DriveError> {
        let mut current: Option<DriveFile> = None;
        for component in path
            .split('/')
            .filter(|component| return !component.is_empty() && *component != ".")
        {
            if current.as_ref().is_some_and(|item| return !item.is_folder()) {
                return Err(DriveError::NotFound(path.to_owned()));
            }
            let parent_id = current.as_ref().map(|folder| return &folder.id);
            let children = self.list_children(parent_id).await.or_error()?;
            let mut matches: Vec<_> = children
                .into_iter()
                .filter(|file| return file.name.as_str() == component)
                .collect();
            current = match matches.len() {
                0 => return Err(DriveError::NotFound(path.to_owned())),
                1 => matches.pop(),
                count => {
                    return Err(DriveError::Ambiguous(Duplicates {
                        count,
                        name: DriveName::new(component),
                    }));
                }
            };
        }
        return Ok(current);
    }

    /// Sends a request with an optional JSON body, retrying rate limits and server errors with
    /// exponential backoff. Returns the successful response with its body unread.
    pub(crate) async fn send(
        &self,
        json: Option<&serde_json::Value>,
        method: reqwest::Method,
        query: &[Param<'_>],
        url: Url,
    ) -> Result<reqwest::Response, DriveError> {
        return self
            .send_with(
                |request| match json {
                    None => return request,
                    Some(body) => return request.json(body),
                },
                method,
                query,
                url,
            )
            .await;
    }

    /// Like [`Self::send`] with a raw body (multipart uploads), resent on each retry.
    pub(crate) async fn send_bytes(
        &self,
        body: &[u8],
        content_type: &str,
        method: reqwest::Method,
        query: &[Param<'_>],
        url: Url,
    ) -> Result<reqwest::Response, DriveError> {
        return self
            .send_with(
                |request| {
                    return request.header(header::CONTENT_TYPE, content_type).body(body.to_vec());
                },
                method,
                query,
                url,
            )
            .await;
    }

    /// One try of a request, with a fresh access token. Each request to Drive goes through
    /// here, so that each one sets the connectivity. The answer can have any status.
    pub(crate) async fn send_once(
        &self,
        attach: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
        method: reqwest::Method,
        url: Url,
    ) -> Result<reqwest::Response, DriveError> {
        let result = self.try_once(attach, method, url).await;
        return self.observe(result);
    }

    /// Sends a request, retrying rate limits and server errors. A 401 at the first try renews the
    /// token. Without an answer, no new try: the callers wait for the network (`Connectivity`).
    pub(crate) async fn send_with(
        &self,
        attach: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
        method: reqwest::Method,
        query: &[Param<'_>],
        url: Url,
    ) -> Result<reqwest::Response, DriveError> {
        let mut backoff = self.initial_backoff;
        let mut attempt = 1;
        loop {
            let response = self
                .send_once(
                    |request| return attach(request.query(query)),
                    method.clone(),
                    url.clone(),
                )
                .await
                .or_error()?;
            if response.status().is_success() {
                return Ok(response);
            }
            let status = response.status().as_u16();
            let failure = api_failure(response).await;
            // Access token revoked or expired early: renew it once, and retry.
            let renew = status == 401 && attempt == 1;
            if renew {
                self.invalidate_token().await;
            }
            // 501 and 505: the server does not take this request, so a try now gives the same
            // answer. They stay retryable: the uploader tries again later.
            let retry_now = failure.is_retryable() && !matches!(status, 501 | 505);
            if !renew && (!retry_now || attempt >= MAX_ATTEMPTS) {
                return Err(DriveError::Api(failure));
            }
            tracing::debug!(
                attempt,
                ?backoff,
                "retrying Drive request"
            );
            time::sleep(jittered(backoff)).await;
            backoff = backoff.saturating_mul(2);
            attempt = attempt.saturating_add(1);
        }
    }

    /// The uploads that a failure left open.
    pub(crate) const fn sessions(&self) -> &Sessions {
        return &self.upload_sessions;
    }

    /// Base URL of the media upload endpoints.
    pub(crate) fn upload_base(&self) -> Result<Url, DriveError> {
        return self.api_base.join("../../upload/drive/v3/").map_err(Into::into);
    }

    /// Overrides Google's URLs, for tests.
    #[must_use = "the client does nothing before its first request"]
    pub fn with_endpoints(
        api_base: Url,
        credentials: StoredLogin,
        endpoints: OAuthEndpoints,
        http: reqwest::Client,
    ) -> Self {
        return Self::build(
            api_base,
            Some(credentials),
            endpoints,
            http,
            None,
        );
    }

    async fn access_token(&self) -> Result<AccessToken, DriveError> {
        let mut token = self.token.lock().await;
        match token.as_ref() {
            Some(kept) if Instant::now() < kept.expires_at => return Ok(kept.value.clone()),
            None | Some(_) => {}
        }
        let mut slot = self.credentials.lock().await;
        let current = self.current_credentials(&mut slot).await.or_error()?;
        let fresh = match self.refresh(&current).await {
            Err(DriveError::LoginRefused(message)) => {
                self.refresh_reloaded(&current, message, &mut slot).await.or_error()?
            }
            Err(error) => return Err(error),
            Ok(fresh) => fresh,
        };
        drop(slot);
        let lifetime = Duration::from_secs(fresh.expires_in)
            .min(MAX_TOKEN_LIFETIME)
            .saturating_sub(EXPIRY_MARGIN);
        *token = Instant::now().checked_add(lifetime).map(|expires_at| {
            return KeptToken {
                expires_at,
                value: fresh.access_token.clone(),
            };
        });
        // Locked until here: one renewal at a time.
        drop(token);
        return Ok(fresh.access_token);
    }

    fn build(
        api_base: Url,
        credentials: Option<StoredLogin>,
        endpoints: OAuthEndpoints,
        http: reqwest::Client,
        reload: Option<CredentialSource>,
    ) -> Self {
        return Self {
            api_base,
            connectivity: Connectivity::default(),
            credentials: Mutex::new(credentials),
            endpoints,
            http,
            initial_backoff: Duration::from_millis(500),
            new_ids: Mutex::default(),
            reload,
            token: Mutex::new(None),
            upload_sessions: Sessions::default(),
        };
    }

    /// The credentials in `slot`, read from the source the first time.
    async fn current_credentials(
        &self,
        slot: &mut Option<StoredLogin>,
    ) -> Result<StoredLogin, DriveError> {
        match slot.as_ref() {
            None => {}
            Some(current) => return Ok(current.clone()),
        }
        let loaded = self.load().await.or_error()?;
        *slot = Some(loaded.clone());
        return Ok(loaded);
    }

    /// The credentials from the source; an error until they are there.
    async fn load(&self) -> Result<StoredLogin, DriveError> {
        let source = self.reload.as_ref().ok_or(DriveError::NotLoggedIn).or_error()?;
        let source_read = read_source(source).await.or_error()?;
        return source_read.ok_or(DriveError::NotLoggedIn);
    }

    async fn refresh(
        &self,
        credentials: &StoredLogin,
    ) -> Result<auth::TokenResponse, DriveError> {
        return auth::refresh_access_token(
            &credentials.client,
            &self.endpoints,
            &self.http,
            &credentials.refresh_token,
        )
        .await;
    }

    /// Uses the login of a new sign-in, after Google refused `current` with `message`.
    async fn refresh_reloaded(
        &self,
        current: &StoredLogin,
        message: String,
        slot: &mut Option<StoredLogin>,
    ) -> Result<auth::TokenResponse, DriveError> {
        let newer = self
            .reloaded(current)
            .await
            .ok_or(DriveError::LoginRefused(message))
            .or_error()?;
        let fresh = self.refresh(&newer).await.or_error()?;
        tracing::info!("using the new Google login");
        *slot = Some(newer);
        return Ok(fresh);
    }

    /// Stored credentials that differ from `current`, if any.
    async fn reloaded(
        &self,
        current: &StoredLogin,
    ) -> Option<StoredLogin> {
        let source = self.reload.as_ref().or_none()?;
        match read_source(source).await {
            Err(error) => {
                tracing::debug!("cannot read the credentials again: {error}");
                return None;
            }
            Ok(stored) => return stored.filter(|stored| return stored != current),
        }
    }

    /// [`Self::send_once`] without the connectivity. The token request can fail too.
    async fn try_once(
        &self,
        attach: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
        method: reqwest::Method,
        url: Url,
    ) -> Result<reqwest::Response, DriveError> {
        let token = self.access_token().await.or_error()?;
        let request = self.http.request(method, url).bearer_auth(token.as_str());
        return attach(request).send().await.map_err(Into::into);
    }

    #[cfg(test)]
    const fn with_initial_backoff(
        mut self,
        backoff: Duration,
    ) -> Self {
        self.initial_backoff = backoff;
        return self;
    }
}

/// Metadata of a Drive item, as returned by `files.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveFile {
    pub id: FileId,
    pub mime_type: MimeType,
    pub modified_time: Option<String>,
    pub name: DriveName,
    /// Absent for folders and Google Docs.
    pub size: Option<u64>,
}

impl DriveFile {
    #[must_use = "a folder has no content to download"]
    pub fn is_folder(&self) -> bool {
        return self.mime_type == MimeType::FOLDER;
    }

    /// Google Docs/Sheets/Slides… have no binary content.
    #[must_use = "a Google document has no content to download"]
    pub fn is_google_app(&self) -> bool {
        return self.mime_type.google_kind().is_some() && !self.is_folder();
    }
}

impl TryFrom<ListedFile> for DriveFile {
    type Error = InvalidValue;

    fn try_from(file: ListedFile) -> Result<Self, InvalidValue> {
        return Ok(Self {
            id: file.id.check().or_error()?,
            mime_type: MimeType::new(file.mime_type),
            modified_time: file.modified_time,
            name: DriveName::new(file.name),
            size: file.size.map(|size| return size.0),
        });
    }
}

/// An ID as Drive writes it, not checked: a wrong one must not refuse the other items of the answer.
#[derive(Debug, Deserialize)]
pub(crate) struct DriveId(String);

impl DriveId {
    pub(crate) fn check(&self) -> Result<FileId, InvalidValue> {
        return FileId::new(&self.0);
    }
}

/// An integer that Drive writes as a string.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextNumber(pub u64);

impl<'de> Deserialize<'de> for TextNumber {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer).or_error()?;
        return text.parse().map(Self).map_err(de::Error::custom);
    }
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    errors: Vec<ApiErrorDetail>,
    message: String,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    error: ApiError,
}

#[derive(Debug, Deserialize)]
struct ApiErrorDetail {
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    files: Vec<ListedFile>,
    next_page_token: Option<String>,
}

struct KeptToken {
    expires_at: Instant,
    value: AccessToken,
}

/// [`DriveFile`] as Drive writes it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedFile {
    id: DriveId,
    mime_type: String,
    modified_time: Option<String>,
    name: String,
    size: Option<TextNumber>,
}

/// The failure in an error answer of Drive.
pub(crate) async fn api_failure(response: reqwest::Response) -> ApiFailure {
    let status = response.status().as_u16();
    let body: Option<ApiErrorBody> = response.json().await.ok();
    let cause = cause_of(body.as_ref(), status);
    let message = body.map_or_else(
        || format!("HTTP {status}"),
        |answer| return answer.error.message,
    );
    return ApiFailure { cause, message, status };
}

/// What the reasons of Drive mean for the caller.
fn cause_of(
    body: Option<&ApiErrorBody>,
    status: u16,
) -> RemoteCause {
    let by_reason = body.and_then(|answer| {
        return answer.error.errors.iter().find_map(|detail| {
            return cause_of_reason(&detail.reason);
        });
    });
    match (by_reason, status) {
        (Some(cause), _) => return cause,
        (None, 401) => return RemoteCause::LoginFailed,
        (None, 409) => return RemoteCause::AlreadyExists,
        (None, 429) => return RemoteCause::RateLimited,
        (None, _) => return RemoteCause::Other,
    }
}

/// The reasons of <https://developers.google.com/workspace/drive/api/guides/handle-errors>.
fn cause_of_reason(reason: &str) -> Option<RemoteCause> {
    match reason {
        "appNotAuthorizedToFile"
        | "cannotModifyInheritedTeamDrivePermission"
        | "fileOwnerNotMemberOfTeamDrive"
        | "fileWriterTeamDriveMoveInDisabled"
        | "insufficientFilePermissions"
        | "teamDriveMembershipRequired" => return Some(RemoteCause::AccessDenied),
        "dailyLimitExceeded" | "rateLimitExceeded" | "userRateLimitExceeded" => return Some(RemoteCause::RateLimited),
        "myDriveHierarchyDepthLimitExceeded"
        | "numChildrenInNonRootLimitExceeded"
        | "teamDriveFileLimitExceeded"
        | "teamDriveHierarchyTooDeep" => return Some(RemoteCause::FolderLimit),
        "storageQuotaExceeded" => return Some(RemoteCause::DriveFull),
        _ => return None,
    }
}

/// Adds up to 25 % random jitter so concurrent clients do not retry in lockstep.
fn jittered(base: Duration) -> Duration {
    let mut byte = [0_u8; 1];
    match getrandom::fill(&mut byte) {
        Err(error) => {
            tracing::debug!("no random delay before the next try: {error}");
        }
        Ok(()) => {}
    }
    return base.saturating_add(base.mul_f64(f64::from(byte[0]) / 255.0 / 4.0));
}

/// Reads the credentials from `source` on a blocking thread: the keyring blocks on D-Bus.
async fn read_source(source: &CredentialSource) -> Result<Option<StoredLogin>, DriveError> {
    let source = Arc::clone(source);
    let outcome = task::spawn_blocking(move || return source())
        .await
        .map_err(|error| return DriveError::Credentials(error.to_string()))
        .or_error()?;
    return outcome;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::body_string_contains;
    use wiremock::matchers::header;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;
    use wiremock::matchers::query_param_is_missing;

    use super::*;
    use crate::testing;
    use crate::testing::credentials;

    #[tokio::test]
    async fn a_new_login_is_picked_up_after_google_revokes_the_old_one() {
        let server = MockServer::start().await;
        let client = revoked_client(&server, "rt-new").await;
        assert_eq!(
            client.access_token().await.unwrap().as_str(),
            "at-new"
        );
        let credentials = client.credentials.lock().await.clone().unwrap();
        assert_eq!(
            credentials.refresh_token.as_str(),
            "rt-new"
        );
    }

    #[tokio::test]
    async fn a_revoked_login_stays_an_error_until_the_user_signs_in_again() {
        let server = MockServer::start().await;
        let client = revoked_client(&server, "rt-old").await;
        let error = client.access_token().await.unwrap_err().to_string();
        assert!(
            error.contains("invalid_grant"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_token_lifetime_out_of_range_is_capped() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "at", "expires_in": u64::MAX
                })),
            )
            .mount(&server)
            .await;
        let client = DriveClient::with_endpoints(
            testing::api_base(&server),
            credentials("rt"),
            testing::endpoints(&server),
            reqwest::Client::new(),
        );
        // Adding that lifetime to the time of now would overflow (a panic).
        assert_eq!(
            client.access_token().await.unwrap().as_str(),
            "at"
        );
    }

    #[tokio::test]
    async fn an_unreachable_token_server_sets_offline() {
        let server = MockServer::start().await;
        let mut client = client_for(&server).await;
        // Nothing listens on port 9 (discard) of localhost: connection refused at once.
        client.endpoints.token = Url::parse("http://127.0.0.1:9/token").unwrap();
        *client.token.lock().await = None;
        client.list_children(None).await.unwrap_err();
        assert!(!client.connectivity.is_online());
    }

    async fn client_for(server: &MockServer) -> DriveClient {
        return testing::client(server)
            .await
            .with_initial_backoff(Duration::from_millis(1));
    }

    #[tokio::test]
    async fn credentials_are_read_when_first_needed_and_until_they_are_there() {
        let server = MockServer::start().await;
        testing::mount_token(&server).await;
        let ready = Arc::new(AtomicBool::new(false));
        let source_ready = Arc::clone(&ready);
        let client = DriveClient::from_source_with_endpoints(
            testing::api_base(&server),
            testing::endpoints(&server),
            reqwest::Client::new(),
            Arc::new(move || {
                if !source_ready.load(Ordering::SeqCst) {
                    return Err(DriveError::Credentials(
                        "waiting for the keyring".into(),
                    ));
                }
                return Ok(Some(credentials("rt")));
            }),
        );
        let waiting = client.access_token().await.unwrap_err().to_string();
        assert!(
            waiting.contains("waiting for the keyring"),
            "{waiting}"
        );
        ready.store(true, Ordering::SeqCst);
        assert_eq!(
            client.access_token().await.unwrap().as_str(),
            "at"
        );
    }

    #[tokio::test]
    async fn does_not_retry_a_request_that_the_server_does_not_take() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(501))
            .expect(1)
            .mount(&server)
            .await;
        let err = client.list_children(None).await.unwrap_err();
        assert!(matches!(err, DriveError::Api(failure) if failure.is_retryable() && failure.status == 501));
    }

    #[tokio::test]
    async fn does_not_retry_permission_errors() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "error": { "code": 403_i32, "message": "Insufficient permissions",
                               "errors": [{ "reason": "insufficientFilePermissions" }] }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = client.list_children(None).await.unwrap_err();
        assert!(matches!(err, DriveError::Api(failure) if failure.status == 403));
    }

    fn file(
        id_text: &str,
        mime: &str,
        name: &str,
    ) -> serde_json::Value {
        return serde_json::json!({ "id": id_text, "name": name, "mimeType": mime });
    }

    #[tokio::test]
    async fn list_children_follows_pagination_with_bearer_token() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(header("authorization", "Bearer at"))
            .and(query_param(
                "q",
                "'root' in parents and trashed = false",
            ))
            .and(query_param_is_missing("pageToken"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [file("1", MimeType::FOLDER.as_str(), "Documents")], "nextPageToken": "p2"
                })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("pageToken", "p2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [file("2", "text/plain", "notes.txt")]
                })),
            )
            .mount(&server)
            .await;

        let names: Vec<_> = client
            .list_children(None)
            .await
            .unwrap()
            .into_iter()
            .map(|file| return file.name.to_string())
            .collect();
        assert_eq!(names, ["Documents", "notes.txt"]);
    }

    #[test]
    fn parses_string_sizes_and_kinds() {
        let drive_file = |json| {
            let listed: ListedFile = serde_json::from_value(json).unwrap();
            return DriveFile::try_from(listed).unwrap();
        };
        let pdf = drive_file(serde_json::json!({
            "id": "1", "name": "a.pdf", "mimeType": "application/pdf", "size": "1234"
        }));
        assert_eq!(pdf.size, Some(1234));
        assert!(!pdf.is_folder() && !pdf.is_google_app());
        let doc = drive_file(file(
            "2",
            "application/vnd.google-apps.document",
            "Doc",
        ));
        assert!(doc.is_google_app() && doc.size.is_none());
    }

    #[test]
    fn reads_the_cause_in_the_reason_before_the_status() {
        let cause = |reason: &str, status: u16| {
            let body: ApiErrorBody = serde_json::from_value(serde_json::json!({
                "error": { "errors": [{ "reason": reason }], "message": "m" }
            }))
            .unwrap();
            return cause_of(Some(&body), status);
        };
        assert_eq!(
            cause("insufficientFilePermissions", 403),
            RemoteCause::AccessDenied
        );
        assert_eq!(
            cause("numChildrenInNonRootLimitExceeded", 403),
            RemoteCause::FolderLimit
        );
        assert_eq!(
            cause("storageQuotaExceeded", 403),
            RemoteCause::DriveFull
        );
        assert_eq!(
            cause("userRateLimitExceeded", 403),
            RemoteCause::RateLimited
        );
        assert_eq!(
            cause("aNewReason", 403),
            RemoteCause::Other
        );
        assert_eq!(
            cause_of(None, 401),
            RemoteCause::LoginFailed
        );
        assert_eq!(
            cause_of(None, 409),
            RemoteCause::AlreadyExists
        );
        assert_eq!(
            cause_of(None, 429),
            RemoteCause::RateLimited
        );
        assert_eq!(cause_of(None, 500), RemoteCause::Other);
    }

    #[tokio::test]
    async fn resolve_path_walks_folders_and_reports_duplicates() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(query_param(
                "q",
                "'root' in parents and trashed = false",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [file("d1", MimeType::FOLDER.as_str(), "Documents")]
                })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param(
                "q",
                "'d1' in parents and trashed = false",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [file("a", "application/pdf", "rapport.pdf"),
                              file("b", "application/pdf", "rapport.pdf"),
                              file("c", "text/plain", "notes.txt")]
                })),
            )
            .mount(&server)
            .await;

        assert_eq!(
            client.resolve_path("/").await.unwrap(),
            None
        );
        let notes = client.resolve_path("Documents/notes.txt").await.unwrap().unwrap();
        assert_eq!(notes.id.as_str(), "c");
        assert!(matches!(
            client.resolve_path("Documents/rapport.pdf").await,
            Err(DriveError::Ambiguous(duplicates)) if duplicates.count == 2
        ));
        assert!(matches!(
            client.resolve_path("Documents/absent").await,
            Err(DriveError::NotFound(_))
        ));
        assert!(matches!(
            client.resolve_path("Documents/notes.txt/x").await,
            Err(DriveError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn retries_rate_limits_then_succeeds() {
        let server = MockServer::start().await;
        let client = client_for(&server).await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "error": { "code": 403_i32, "message": "Rate Limit Exceeded",
                               "errors": [{ "reason": "userRateLimitExceeded" }] }
                })),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "files": [] })))
            .mount(&server)
            .await;
        assert_eq!(
            client.list_children(None).await.unwrap(),
            Vec::<DriveFile>::new()
        );
    }

    /// A client whose stored refresh token is `rt-old`, revoked by Google; `rt-new` works.
    async fn revoked_client(
        server: &MockServer,
        stored: &'static str,
    ) -> DriveClient {
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains(
                "refresh_token=rt-old",
            ))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": "invalid_grant", "error_description": "Token has been expired or revoked."
                })),
            )
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains(
                "refresh_token=rt-new",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "at-new", "expires_in": 3599_i32
                })),
            )
            .mount(server)
            .await;
        return DriveClient::with_endpoints(
            testing::api_base(server),
            credentials("rt-old"),
            testing::endpoints(server),
            reqwest::Client::new(),
        )
        .reload_credentials_from(Arc::new(move || {
            return Ok(Some(credentials(stored)));
        }));
    }

    #[tokio::test]
    async fn unreachable_servers_fail_fast() {
        let server = MockServer::start().await;
        let mut client = client_for(&server).await;
        // Nothing listens on port 9 (discard) of localhost: connection refused at once.
        client.api_base = Url::parse("http://127.0.0.1:9/drive/v3/").unwrap();
        client.initial_backoff = Duration::from_millis(200);
        let started = Instant::now();
        let err = client.list_children(None).await.unwrap_err();
        assert!(
            matches!(&err, DriveError::Http(failure) if failure.is_connect()),
            "{err}"
        );
        assert!(!client.connectivity.is_online());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
