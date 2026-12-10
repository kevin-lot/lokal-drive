//! Google Drive access for Lokal Drive: OAuth 2.0 (installed-app flow), credential storage and
//! the Drive v3 REST client.

pub mod auth;
pub mod credentials;
pub mod drive;
pub mod listing;
pub mod remote;
pub mod trash;

mod resumable;
#[cfg(test)]
mod testing;

pub use auth::{ClientCredentials, OAuthEndpoints};
pub use credentials::{CredentialStore, StoredCredentials};
pub use drive::{CredentialSource, DriveClient, DriveFile};
pub use trash::TrashedItem;

pub type Result<T> = std::result::Result<T, Error>;

/// Errors raised while talking to Google.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ambiguous path: {count} items named {name:?} in the same folder")]
    Ambiguous { count: usize, name: String },
    #[error("Google API error {status}: {message}")]
    Api {
        message: String,
        /// Drive asks for a new try later: a rate limit or a server error.
        retryable: bool,
        status: u16,
    },
    #[error("credential store error: {0}")]
    Credentials(String),
    /// Without the query of its URL (`From<reqwest::Error>`).
    #[error("HTTP request failed: {0}")]
    Http(reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("not logged in: run `lokaldrive login` first")]
    NotLoggedIn,
    #[error("not in the Drive trash: {0}")]
    NotTrashed(String),
    /// The login cannot be read yet, but will be (the session's keyring is starting).
    #[error("{0}")]
    NotYetAvailable(String),
    #[error("OAuth error: {0}")]
    OAuth(String),
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
}

impl Error {
    /// The error of the local file that the request sent, if the request failed for it.
    pub(crate) fn local_read(&self) -> Option<&LocalRead> {
        let mut source = match self {
            Self::Http(e) => std::error::Error::source(e),
            _ => None,
        };
        while let Some(error) = source {
            if let Some(local) = error.downcast_ref::<LocalRead>() {
                return Some(local);
            }
            source = error.source();
        }
        None
    }

    /// What the error says about the network. `None`: nothing, as for an error of a local file
    /// that a request sends, or of the login.
    pub(crate) fn reach(&self) -> Option<Reach> {
        match self {
            Self::Api { .. } => Some(Reach::Answer),
            Self::Http(_) if self.local_read().is_some() => None,
            // The answer came, but it cannot be read.
            Self::Http(e) if e.is_decode() => Some(Reach::Answer),
            // No answer, or the connection stopped during the answer.
            Self::Http(e) if e.is_body() || e.is_connect() || e.is_request() || e.is_timeout() => {
                Some(Reach::NoAnswer)
            }
            _ => None,
        }
    }
}

impl From<reqwest::Error> for Error {
    /// The message shows the URL without its query: the logs and the status show the message.
    /// The `upload_id` of a resumable upload is enough to upload to its session.
    fn from(mut error: reqwest::Error) -> Self {
        if let Some(url) = error.url_mut() {
            url.set_query(None);
        }
        Self::Http(error)
    }
}

/// An error of the local file that a request sends: not an error of the network.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct LocalRead(pub(crate) std::io::Error);

/// What a failed request says about the network.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Google answered: Drive can be reached.
    Answer,
    /// Google did not answer: Drive cannot be reached.
    NoAnswer,
}

/// HTTP client shared by OAuth and Drive calls. The user agent carries no personal data.
/// `version`: the program's, sent to Google in the `User-Agent`.
pub fn http_client(version: &str) -> Result<reqwest::Client> {
    client_with(std::time::Duration::from_secs(60), version)
}

/// `read_timeout` limits each wait for data, not the whole request: a large download or
/// upload lasts as long as data comes, and a silent server fails.
fn client_with(read_timeout: std::time::Duration, version: &str) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("lokaldrive/{version}"))
        .connect_timeout(std::time::Duration::from_secs(8))
        .read_timeout(read_timeout)
        .redirect(reqwest::redirect::Policy::custom(
            |attempt| match redirect_refusal(attempt.url(), attempt.previous()) {
                None => attempt.follow(),
                Some(reason) => attempt.error(reason),
            },
        ))
        .build()?)
}

/// Why a redirect to `next` is refused: `https` to `http` sends the content in clear text.
/// More than 10 redirects is refused too, as in the default policy of reqwest.
fn redirect_refusal(next: &url::Url, previous: &[url::Url]) -> Option<&'static str> {
    if previous.len() >= 10 {
        return Some("too many redirects");
    }
    let from_https = previous.last().is_some_and(|url| url.scheme() == "https");
    if from_https && next.scheme() != "https" {
        return Some("redirect from https to http refused");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_transfer_lasts_while_data_comes() {
        let gap = std::time::Duration::from_millis(300);
        let client = client_with(std::time::Duration::from_secs(1), "test").unwrap();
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
        let stalled = std::time::Duration::from_secs(5);
        let body = client
            .get(slow_server(1, stalled).await)
            .send()
            .await
            .unwrap()
            .bytes()
            .await;
        assert!(body.unwrap_err().is_timeout());
    }

    #[test]
    fn a_redirect_from_https_to_http_is_refused() {
        let url = |text: &str| url::Url::parse(text).unwrap();
        let secure = url("https://www.googleapis.com/drive/v3/files/x");
        assert_eq!(
            redirect_refusal(
                &url("http://www.googleapis.com/x"),
                std::slice::from_ref(&secure)
            ),
            Some("redirect from https to http refused")
        );
        assert_eq!(
            redirect_refusal(
                &url("https://content.googleapis.com/x"),
                std::slice::from_ref(&secure)
            ),
            None
        );
        // Local test servers have no TLS.
        assert_eq!(
            redirect_refusal(&url("http://127.0.0.1:1/b"), &[url("http://127.0.0.1:1/a")]),
            None
        );
        let ten = vec![secure; 10];
        assert_eq!(
            redirect_refusal(&url("https://www.googleapis.com/y"), &ten),
            Some("too many redirects")
        );
    }

    #[tokio::test]
    async fn http_errors_do_not_show_the_query_of_the_url() {
        // The URI of a resumable upload session is enough to upload to it, without the token.
        let url =
            "http://127.0.0.1:1/upload/drive/v3/files/x?uploadType=resumable&upload_id=SECRET";
        let error = reqwest::Client::new().get(url).send().await.unwrap_err();
        let shown = Error::from(error).to_string();
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("/upload/drive/v3/files/x"), "{shown}");
    }

    /// A local server that sends `chunks` bytes, one every `gap`, after the headers.
    async fn slow_server(chunks: usize, gap: std::time::Duration) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {chunks}\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..chunks {
                tokio::time::sleep(gap).await;
                if stream.write_all(b"x").await.is_err() {
                    return;
                }
            }
        });
        format!("http://{address}/")
    }
}
