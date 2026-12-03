//! Google Drive access for Lokal Drive: OAuth 2.0 (installed-app flow), credential storage and
//! the Drive v3 REST client.

pub mod auth;
pub mod credentials;
pub mod drive;
pub mod listing;
pub mod remote;
pub mod trash;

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
    Api { message: String, status: u16 },
    #[error("credential store error: {0}")]
    Credentials(String),
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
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

/// HTTP client shared by OAuth and Drive calls. The user agent carries no personal data.
/// `version`: the program's, sent to Google in the `User-Agent`.
pub fn http_client(version: &str) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("lokaldrive/{version}"))
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}
