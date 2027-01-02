//! Google Drive access for Lokal Drive: OAuth 2.0 (installed-app flow), credential storage and
//! the Drive v3 REST client.

pub mod auth;
pub mod credentials;
pub mod files;
pub mod listing;
pub mod remote;
pub mod trash;

mod resumable;
#[cfg(test)]
mod testing;

use std::error::Error as StdError;
use std::io;
use std::time::Duration;

use lokaldrive_core::api::RemoteCause;
use lokaldrive_core::values::DriveName;
use lokaldrive_core::values::FileId;
use lokaldrive_core::values::InvalidValue;
use lokaldrive_core::values::PageToken;
use reqwest::redirect::Policy;
use serde::Serialize;
use serde::Serializer;

/// Errors raised while talking to Google.
#[derive(Debug, thiserror::Error)]
pub enum DriveError {
    #[error("ambiguous path: {} items named {:?} in the same folder", .0.count, .0.name.as_str())]
    Ambiguous(Duplicates),
    #[error("Google API error {}: {}", .0.status, .0.message)]
    Api(ApiFailure),
    #[error("credential store error: {0}")]
    Credentials(String),
    /// Without the query of its URL (`From<reqwest::Error>`).
    #[error("HTTP request failed: {}", http_text(.0))]
    Http(reqwest::Error),
    #[error("Drive answered an {0}")]
    InvalidValue(#[from] InvalidValue),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// Google refuses the login or its OAuth client: the user must sign in again.
    #[error("OAuth error: {0}")]
    LoginRefused(String),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("not logged in: run `lokaldrive login` first")]
    NotLoggedIn,
    #[error("not in the Drive trash: {0}")]
    NotTrashed(FileId),
    /// The login cannot be read yet, but will be (the session's keyring is starting).
    #[error("{0}")]
    NotYetAvailable(String),
    #[error("OAuth error: {0}")]
    OAuth(String),
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
}

impl DriveError {
    /// The error of the local file that the request sent, if the request failed for it.
    pub(crate) fn local_read(&self) -> Option<&LocalRead> {
        let mut source = match self {
            Self::Ambiguous(_)
            | Self::Api(_)
            | Self::Credentials(_)
            | Self::Io(_)
            | Self::InvalidValue(_)
            | Self::LoginRefused(_)
            | Self::NotFound(_)
            | Self::NotLoggedIn
            | Self::NotTrashed(_)
            | Self::NotYetAvailable(_)
            | Self::OAuth(_)
            | Self::Url(_) => None,
            Self::Http(error) => error.source(),
        };
        while let Some(error) = source {
            match error.downcast_ref::<LocalRead>() {
                None => {}
                Some(local) => return Some(local),
            }
            source = error.source();
        }
        return None;
    }

    /// What the error says about the network. `None`: nothing, as for an error of a local file
    /// that a request sends, or of the login.
    pub(crate) fn reach(&self) -> Option<Reach> {
        match self {
            Self::Api(_) => return Some(Reach::Answer),
            Self::Http(_) if self.local_read().is_some() => return None,
            // The answer came, but it cannot be read.
            Self::Http(error) if error.is_decode() => return Some(Reach::Answer),
            // No answer, or the connection stopped during the answer.
            Self::Http(error) if error.is_body() || error.is_connect() || error.is_request() || error.is_timeout() => {
                return Some(Reach::NoAnswer);
            }
            Self::Ambiguous(_)
            | Self::Credentials(_)
            | Self::Http(_)
            | Self::Io(_)
            | Self::InvalidValue(_)
            | Self::LoginRefused(_)
            | Self::NotFound(_)
            | Self::NotLoggedIn
            | Self::NotTrashed(_)
            | Self::NotYetAvailable(_)
            | Self::OAuth(_)
            | Self::Url(_) => return None,
        }
    }
}

impl From<reqwest::Error> for DriveError {
    /// The message shows the URL without its query: the logs and the status show the message.
    /// The `upload_id` of a resumable upload is enough to upload to its session.
    fn from(mut error: reqwest::Error) -> Self {
        match error.url_mut() {
            None => {}
            Some(url) => {
                url.set_query(None);
            }
        }
        return Self::Http(error);
    }
}

/// What a failed request says about the network.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Google answered: Drive can be reached.
    Answer,
    /// Google did not answer: Drive cannot be reached.
    NoAnswer,
}

/// An error answer of Drive.
#[derive(Debug)]
pub struct ApiFailure {
    pub cause: RemoteCause,
    pub message: String,
    pub status: u16,
}

impl ApiFailure {
    /// Drive asks for a new try later: a rate limit, or a server error. A proxy in front of Drive can
    /// send any of them.
    #[must_use = "it only reads the failure"]
    pub fn is_retryable(&self) -> bool {
        return self.cause == RemoteCause::RateLimited || matches!(self.status, 500..=599);
    }
}

/// Items with the same name in one folder: a path to them is not clear.
#[derive(Debug)]
pub struct Duplicates {
    pub count: usize,
    pub name: DriveName,
}

/// An error of the local file that a request sends: not an error of the network.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct LocalRead(pub io::Error);

/// A parameter of a request, in its URL or in its form.
#[derive(Clone, Copy)]
pub(crate) struct Param<'text> {
    pub name: &'static str,
    pub value: &'text str,
}

impl Serialize for Param<'_> {
    /// A pair: `serde_urlencoded` takes no other form.
    fn serialize<S>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        return [self.name, self.value].serialize(serializer);
    }
}

/// HTTP client shared by OAuth and Drive calls. The user agent carries no personal data.
/// `version`: the program's, sent to Google in the `User-Agent`.
///
/// # Errors
/// Fails when the HTTP client cannot start, for example without TLS.
pub fn http_client(version: &str) -> Result<reqwest::Client, DriveError> {
    return client_with(Duration::from_secs(60), version);
}

/// The token of the next page in an answer. `None` on the last page.
pub(crate) fn next_page(token: Option<&str>) -> Result<Option<PageToken>, DriveError> {
    return token.map(PageToken::new).transpose().map_err(Into::into);
}

/// `item`, or `None`, with a warning, when Drive gave a value that is not correct: one item must not
/// stop the others.
pub(crate) fn or_left_out<T>(item: Result<T, InvalidValue>) -> Option<T> {
    return item
        .inspect_err(|error| tracing::warn!("an item from Drive is left out: {error}"))
        .ok();
}

pub(crate) const fn param<'text>(
    name: &'static str,
    value: &'text str,
) -> Param<'text> {
    return Param { name, value };
}

/// The text of one cause of a failed request. `serde_json` quotes the value that it refuses, and an
/// answer can hold a token or a file name: only the place is shown.
fn cause_text(cause: &(dyn StdError + 'static)) -> String {
    match cause.downcast_ref::<serde_json::Error>() {
        None => return cause.to_string(),
        Some(json) => {
            return format!(
                "unexpected JSON at line {} column {}",
                json.line(),
                json.column()
            );
        }
    }
}

/// `read_timeout` limits each wait for data, not the whole request: a large download or
/// upload lasts as long as data comes, and a silent server fails.
fn client_with(
    read_timeout: Duration,
    version: &str,
) -> Result<reqwest::Client, DriveError> {
    return reqwest::Client::builder()
        .user_agent(format!("lokaldrive/{version}"))
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(read_timeout)
        .redirect(Policy::custom(
            |attempt| match redirect_refusal(attempt.url(), attempt.previous()) {
                None => return attempt.follow(),
                Some(reason) => return attempt.error(reason),
            },
        ))
        .build()
        .map_err(Into::into);
}

/// The text of `error`, then each of its causes: the text of reqwest alone does not say if the
/// name, the connection or the certificate failed.
fn http_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause_text(cause));
        source = cause.source();
    }
    return text;
}

/// Why a redirect to `next` is refused: `https` to `http` sends the content in clear text.
/// More than 10 redirects is refused too, as in the default policy of reqwest.
fn redirect_refusal(
    next: &url::Url,
    previous: &[url::Url],
) -> Option<&'static str> {
    if previous.len() >= 10 {
        return Some("too many redirects");
    }
    let from_https = previous.last().is_some_and(|url| return url.scheme() == "https");
    if from_https && next.scheme() != "https" {
        return Some("redirect from https to http refused");
    }
    return None;
}

#[cfg(test)]
mod tests {
    use std::slice;

    use tokio::net::TcpListener;
    use tokio::time;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    use super::*;
    use crate::auth::TokenResponse;

    #[tokio::test]
    async fn a_long_transfer_lasts_while_data_comes() {
        let gap = Duration::from_millis(300);
        let client = client_with(Duration::from_secs(1), "test").unwrap();
        // 3 s in all, longer than the limit, but data comes every 300 ms.
        let body = client
            .get(slow_server(10, gap).await)
            .send()
            .await
            .unwrap()
            .bytes()
            .await;
        assert_eq!(body.unwrap().len(), 10);
        // A server that stops sending fails after the limit.
        let stalled = Duration::from_secs(5);
        let cut = client
            .get(slow_server(1, stalled).await)
            .send()
            .await
            .unwrap()
            .bytes()
            .await;
        assert!(cut.unwrap_err().is_timeout());
    }

    #[test]
    fn a_redirect_from_https_to_http_is_refused() {
        let url = |text: &str| return url::Url::parse(text).unwrap();
        let secure = url("https://www.googleapis.com/drive/v3/files/x");
        assert_eq!(
            redirect_refusal(
                &url("http://www.googleapis.com/x"),
                slice::from_ref(&secure)
            ),
            Some("redirect from https to http refused")
        );
        assert_eq!(
            redirect_refusal(
                &url("https://content.googleapis.com/x"),
                slice::from_ref(&secure)
            ),
            None
        );
        // Local test servers have no TLS.
        assert_eq!(
            redirect_refusal(
                &url("http://127.0.0.1:1/b"),
                &[url("http://127.0.0.1:1/a")]
            ),
            None
        );
        let ten = vec![secure; 10];
        assert_eq!(
            redirect_refusal(
                &url("https://www.googleapis.com/y"),
                &ten
            ),
            Some("too many redirects")
        );
    }

    #[tokio::test]
    async fn http_errors_do_not_show_the_content_of_the_answer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("\"SECRET\""))
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        let error = response.json::<TokenResponse>().await.unwrap_err();
        let shown = DriveError::from(error).to_string();
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(
            shown.ends_with(": unexpected JSON at line 1 column 8"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn http_errors_do_not_show_the_query_of_the_url() {
        // The URI of a resumable upload session is enough to upload to it, without the token.
        let url = "http://127.0.0.1:1/upload/drive/v3/files/x?uploadType=resumable&upload_id=SECRET";
        let error = reqwest::Client::new().get(url).send().await.unwrap_err();
        let shown = DriveError::from(error).to_string();
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(
            shown.contains("/upload/drive/v3/files/x"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn http_errors_show_their_cause() {
        // Nothing listens on port 1 of localhost.
        let client = http_client("test").unwrap();
        let refused = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        let shown = DriveError::from(refused).to_string();
        assert!(
            shown.ends_with(": Connection refused (os error 111)"),
            "{shown}"
        );
        // The answer starts, then no data comes.
        let cut = client_with(Duration::from_millis(500), "test")
            .unwrap()
            .get(slow_server(1, Duration::from_secs(5)).await)
            .send()
            .await
            .unwrap()
            .bytes()
            .await;
        let late = DriveError::from(cut.unwrap_err()).to_string();
        assert!(
            late.ends_with(": operation timed out"),
            "{late}"
        );
    }

    /// A local server that sends `chunks` bytes, one every `gap`, after the headers.
    async fn slow_server(
        chunks: usize,
        gap: Duration,
    ) -> String {
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            assert_ne!(
                stream.read(&mut request).await.unwrap(),
                0
            );
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {chunks}\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..chunks {
                time::sleep(gap).await;
                if stream.write_all(b"x").await.is_err() {
                    return;
                }
            }
        });
        return format!("http://{address}/");
    }
}
