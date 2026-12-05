use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;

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
async fn a_dropped_connection_is_resumed() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    let (session, requests) = dropping_server().await;
    let drive = client(&server).await;
    let item: serde_json::Value = drive.send_content(&session, &source).await.unwrap();
    assert_eq!(item["id"], "f");
    let requests = requests.lock().unwrap();
    let ranges: Vec<&str> = requests
        .iter()
        .map(|(head, _)| content_range(head))
        .collect();
    assert_eq!(
        ranges,
        ["bytes 0-999/1000", "bytes */1000", "bytes 400-999/1000"]
    );
    assert_eq!(requests[2].1, content()[400..]);
}

#[tokio::test]
async fn a_partial_answer_sends_the_rest() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(308).insert_header("Range", "bytes=0-599"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 600-999/1000"))
        .and(body_bytes(content()[600..].to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(send(&server, &source).await.unwrap()["id"], "f");
}

#[tokio::test]
async fn a_put_that_takes_no_bytes_asks_the_status() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(308))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(send(&server, &source).await.unwrap()["id"], "f");
}

#[tokio::test]
async fn a_refused_token_is_renewed_once() {
    let server = MockServer::start().await;
    let (_dir, source) = source_file();
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-999/1000"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let error = send(&server, &source).await.unwrap_err();
    assert!(!error.transient, "{error}");
    let tokens = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/token")
        .count();
    assert_eq!(tokens, 2);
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

/// The `Content-Range` header of a raw request head.
fn content_range(head: &str) -> &str {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-range")
                .then_some(value.trim())
        })
        .unwrap_or_default()
}

/// A session server that drops the first connection after 100 bytes of content. Then it
/// answers that it has 400 bytes, and takes the rest. It keeps each request it reads.
async fn dropping_server() -> (Url, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, _) = read_request(Some(100), &mut stream).await;
        kept.lock().unwrap().push((head, Vec::new()));
        drop(stream);
        let answers = [
            "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-399\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\n\
             Connection: close\r\n\r\n{\"id\":\"f\"}",
        ];
        for answer in answers {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(None, &mut stream).await;
            kept.lock().unwrap().push(request);
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (
        Url::parse(&format!("http://{address}/session")).unwrap(),
        requests,
    )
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

/// Reads a request head, then its body, or only `limit` bytes of the body.
async fn read_request(limit: Option<usize>, stream: &mut TcpStream) -> (String, Vec<u8>) {
    use tokio::io::AsyncReadExt as _;
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let end = loop {
        let read = stream.read(&mut buffer).await.unwrap();
        assert_ne!(read, 0, "the client closed before the end of the head");
        data.extend_from_slice(&buffer[..read]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or_default();
    let wanted = limit.map_or(length, |limit| limit.min(length));
    while data.len() - end < wanted {
        let read = stream.read(&mut buffer).await.unwrap();
        assert_ne!(read, 0, "the client closed before the end of the body");
        data.extend_from_slice(&buffer[..read]);
    }
    (head, data[end..end + wanted].to_vec())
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
