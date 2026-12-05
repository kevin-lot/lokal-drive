use std::time::Duration;

use wiremock::matchers::{body_bytes, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::auth::{ClientCredentials, OAuthEndpoints};
use crate::credentials::StoredCredentials;

const LEN: usize = 1000;

#[tokio::test]
async fn a_changed_file_is_not_resumed() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    let changed = source.clone();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(move |_: &Request| {
            // The file changes while its first bytes travel.
            std::fs::write(&changed, b"new content").unwrap();
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(308).insert_header("Range", "bytes=0-399"))
        .expect(1)
        .mount(&server)
        .await;
    let error = send(&server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
    assert!(
        error.message.contains("changed during the upload"),
        "{error}"
    );
}

#[tokio::test]
async fn a_status_without_range_sends_the_file_again() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(308))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .and(body_bytes(content()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(send(&server, &source).await.unwrap()["id"], "f");
}

#[tokio::test]
async fn an_expired_session_is_worth_a_new_session() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    let error = send(&server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
    assert!(error.message.contains("expired"), "{error}");
}

async fn client(server: &MockServer) -> DriveClient {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "at", "expires_in": 3599
        })))
        .mount(server)
        .await;
    let base = Url::parse(&server.uri()).unwrap();
    DriveClient::with_endpoints(
        base.join("/drive/v3/").unwrap(),
        StoredCredentials {
            client: ClientCredentials {
                client_id: "id".into(),
                client_secret: "cs".into(),
            },
            refresh_token: "rt".into(),
        },
        OAuthEndpoints {
            authorize: base.join("/auth").unwrap(),
            revoke: base.join("/revoke").unwrap(),
            token: base.join("/token").unwrap(),
        },
        reqwest::Client::new(),
    )
    .with_initial_backoff(Duration::from_millis(1))
}

/// Bytes that differ at each position, so a wrong offset shows.
fn content() -> Vec<u8> {
    (0..LEN).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

#[tokio::test]
async fn gives_up_after_the_last_attempt() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(503))
        .expect(u64::from(MAX_ATTEMPTS) - 1)
        .mount(&server)
        .await;
    let error = send(&server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
}

#[test]
fn reads_the_received_bytes_of_a_range() {
    assert_eq!(received_bytes(None).unwrap(), 0);
    assert_eq!(received_bytes(Some("bytes=0-0")).unwrap(), 1);
    assert_eq!(received_bytes(Some("bytes=0-399")).unwrap(), 400);
    assert!(received_bytes(Some("bytes=5-9")).is_err());
    assert!(received_bytes(Some("bytes=0-x")).is_err());
    assert!(received_bytes(Some(&format!("bytes=0-{}", u64::MAX))).is_err());
}

#[tokio::test]
async fn resumes_from_the_bytes_that_drive_has() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(308).insert_header("Range", "bytes=0-399"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session"))
        .and(header("Content-Range", "bytes 400-999/1000"))
        .and(body_bytes(content()[400..].to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(send(&server, &source).await.unwrap()["id"], "f");
}

#[tokio::test]
async fn returns_the_file_when_drive_has_all_the_bytes() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    // The answer to the content was lost, but Drive made the file.
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(send(&server, &source).await.unwrap()["id"], "f");
}

async fn send(server: &MockServer, source: &Path) -> Result<serde_json::Value, RemoteError> {
    let drive = client(server).await;
    let session = Url::parse(&format!("{}/session", server.uri())).unwrap();
    drive.send_content(&session, source).await
}

fn source_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("big");
    std::fs::write(&source, content()).unwrap();
    (dir, source)
}
