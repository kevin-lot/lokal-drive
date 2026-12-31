//! Test helpers shared by the modules of the crate: a client on a local mock of Google.

use lokaldrive_login::ClientId;
use lokaldrive_login::ClientSecret;
use lokaldrive_login::RefreshToken;
use url::Url;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use crate::auth::ClientCredentials;
use crate::auth::OAuthEndpoints;
use crate::credentials::StoredLogin;
use crate::files::DriveClient;

/// The Drive API of `server`.
pub(crate) fn api_base(server: &MockServer) -> Url {
    return Url::parse(&server.uri()).unwrap().join("/drive/v3/").unwrap();
}

/// A client of `server`, whose token endpoint gives the access token `at`.
pub(crate) async fn client(server: &MockServer) -> DriveClient {
    mount_token(server).await;
    return DriveClient::with_endpoints(
        api_base(server),
        credentials("rt"),
        endpoints(server),
        reqwest::Client::new(),
    );
}

pub(crate) fn client_credentials() -> ClientCredentials {
    return ClientCredentials {
        client_id: ClientId::new("id.apps.googleusercontent.com").unwrap(),
        client_secret: ClientSecret::new("cs").unwrap(),
    };
}

pub(crate) fn credentials(refresh_token: &str) -> StoredLogin {
    return StoredLogin {
        client: client_credentials(),
        refresh_token: RefreshToken::new(refresh_token).unwrap(),
    };
}

/// The OAuth endpoints of `server`.
pub(crate) fn endpoints(server: &MockServer) -> OAuthEndpoints {
    let base = Url::parse(&server.uri()).unwrap();
    return OAuthEndpoints {
        authorize: base.join("/auth").unwrap(),
        revoke: base.join("/revoke").unwrap(),
        token: base.join("/token").unwrap(),
    };
}

/// Makes the token endpoint of `server` give the access token `at`.
pub(crate) async fn mount_token(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at", "expires_in": 3599_i32
            })),
        )
        .mount(server)
        .await;
}
