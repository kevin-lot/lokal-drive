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

/// Errors raised while talking to Google.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Google API error {status}: {message}")]
    Api { status: u16, message: String },
    #[error("OAuth error: {0}")]
    OAuth(String),
    #[error("credential store error: {0}")]
    Credentials(String),
    /// The login cannot be read yet, but will be (the session's keyring is starting).
    #[error("{0}")]
    NotYetAvailable(String),
    #[error("not logged in: run `lokaldrive login` first")]
    NotLoggedIn,
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("ambiguous path: {count} items named {name:?} in the same folder")]
    Ambiguous { name: String, count: usize },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// HTTP client shared by OAuth and Drive calls. The user agent carries no personal data.
pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        // The package version (`mise run package`), from the last git tag.
        .user_agent(format!(
            "lokaldrive/{}",
            option_env!("LOKALDRIVE_BUILD").unwrap_or("0.0.0")
        ))
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}
