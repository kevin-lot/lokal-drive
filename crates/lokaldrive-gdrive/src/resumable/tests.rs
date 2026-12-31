use std::fs;
use std::sync::Arc;
use std::sync::Mutex;

use lokaldrive_exit::OrNone as _;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_bytes;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::*;
use crate::testing::client;

const LEN: usize = 1000;

struct DroppingServer {
    base: Url,
    requests: Arc<Mutex<Vec<ReceivedRequest>>>,
}

struct ReceivedRequest {
    body: Vec<u8>,
    head: String,
}

/// A file to upload. Its folder goes away with it.
struct SourceFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

#[tokio::test]
async fn a_changed_file_starts_a_new_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(2, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(308))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes 0-4/5"))
        .and(body_bytes(b"short".to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    fs::write(&source, b"short").unwrap();
    assert_eq!(
        upload(&drive, &server, &source).await.unwrap()["id"],
        "f"
    );
}

#[tokio::test]
async fn a_dropped_connection_is_resumed_by_the_next_try() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    let DroppingServer { base, requests } = dropping_server().await;
    let url = base.join("upload/drive/v3/files").unwrap();
    let first: Result<serde_json::Value, RemoteError> = send(
        &drive,
        "id",
        &metadata(),
        Method::POST,
        &source,
        url.clone(),
    )
    .await;
    assert!(first.unwrap_err().transient);
    assert!(!drive.network().is_online());
    let second: serde_json::Value = send(
        &drive,
        "id",
        &metadata(),
        Method::POST,
        &source,
        url,
    )
    .await
    .unwrap();
    assert_eq!(second["id"], "f");
    assert!(drive.network().is_online());
    let requests = requests.lock().unwrap();
    let ranges: Vec<&str> = requests
        .iter()
        .map(|request| return content_range(&request.head))
        .collect();
    assert_eq!(
        ranges,
        [
            "",
            "bytes 0-999/1000",
            "bytes */1000",
            "bytes 400-999/1000"
        ]
    );
    assert_eq!(requests[3].body, content()[400..]);
}

#[tokio::test]
async fn a_failure_leaves_the_session_for_the_next_try() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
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
        .and(header(
            "Content-Range",
            "bytes 400-999/1000",
        ))
        .and(body_bytes(content()[400..].to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    assert_eq!(open_sessions(&drive), 1);
    assert_eq!(
        upload(&drive, &server, &source).await.unwrap()["id"],
        "f"
    );
    assert_eq!(open_sessions(&drive), 0);
}

#[tokio::test]
async fn a_rate_limit_keeps_the_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "errors": [{"reason": "userRateLimitExceeded"}],
                    "message": "User Rate Limit Exceeded"
                }
            })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = upload(&drive, &server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
    assert!(
        error.message.contains("User Rate Limit Exceeded"),
        "{error}"
    );
    assert_eq!(open_sessions(&drive), 1);
}

#[tokio::test]
async fn a_refused_token_keeps_the_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(ResponseTemplate::new(401))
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
        .and(header(
            "Content-Range",
            "bytes 400-999/1000",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .expect(1)
        .mount(&server)
        .await;
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    assert_eq!(
        upload(&drive, &server, &source).await.unwrap()["id"],
        "f"
    );
    let tokens = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| return request.url.path() == "/token")
        .count();
    assert_eq!(tokens, 2);
}

#[tokio::test]
async fn a_removed_file_forgets_its_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    assert_eq!(open_sessions(&drive), 1);
    fs::remove_file(&source).unwrap();
    let error = upload(&drive, &server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
    assert_eq!(open_sessions(&drive), 0);
}

#[tokio::test]
async fn a_server_error_keeps_the_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    // Not in the usual list of server errors: a proxy can send it.
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(ResponseTemplate::new(507))
        .expect(1)
        .mount(&server)
        .await;
    let error = upload(&drive, &server, &source).await.unwrap_err();
    assert!(error.transient, "{error}");
    assert_eq!(open_sessions(&drive), 1);
}

#[tokio::test]
async fn a_shorter_file_is_not_a_loss_of_the_network() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    // Reads the request until the client stops: wiremock fails on an incomplete body.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = Url::parse(&format!(
        "http://{}/session",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let session = UploadSession::new(&address.origin(), address).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut sink = Vec::new();
        // An error is correct: the client stops in the middle.
        let _read: io::Result<usize> = stream.read_to_end(&mut sink).await;
    });
    // The snapshot says 2000 bytes, but the file has only 1000 now.
    let result: Result<Progress<serde_json::Value>, RemoteError> = put_from(&drive, 2000, 0, &session, &source).await;
    let error = result.err().unwrap();
    assert!(error.transient, "{error}");
    assert!(
        error.message.contains("shorter"),
        "{error}"
    );
    assert!(drive.network().is_online());
}

#[tokio::test]
async fn an_expired_session_starts_a_new_session() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(2, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header("Content-Range", "bytes */1000"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
        .and(body_bytes(content()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    assert_eq!(
        upload(&drive, &server, &source).await.unwrap()["id"],
        "f"
    );
}

/// Bytes that differ at each position, so a wrong offset shows.
fn content() -> Vec<u8> {
    return (0..LEN).map(|i| return u8::try_from(i % 251).unwrap()).collect();
}

/// The `Content-Range` header of a raw request head, empty if it has none.
fn content_range(head: &str) -> &str {
    return head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':').or_none()?;
            return name.eq_ignore_ascii_case("content-range").then_some(value.trim());
        })
        .unwrap_or_default();
}

/// A Drive server on one port. It opens a session, drops the connection after 100 bytes of
/// content, answers that it has 400 bytes, and takes the rest. It keeps each request it reads.
async fn dropping_server() -> DroppingServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!(
        "http://{}/",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let session = base.join("session").unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    tokio::spawn(async move {
        let answers = [
            Some(format!(
                "HTTP/1.1 200 OK\r\nLocation: {session}\r\nContent-Length: 0\r\n\
                 Connection: close\r\n\r\n"
            )),
            None,
            Some(
                "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-399\r\nContent-Length: 0\r\n\
                 Connection: close\r\n\r\n"
                    .to_owned(),
            ),
            Some(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\n\
                 Connection: close\r\n\r\n{\"id\":\"f\"}"
                    .to_owned(),
            ),
        ];
        for answer in answers {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = match answer {
                None => read_request(Some(100), &mut stream).await,
                Some(_) => read_request(None, &mut stream).await,
            };
            kept.lock().unwrap().push(request);
            match answer {
                // The connection drops in the middle of the content.
                None => drop(stream),
                Some(answer) => stream.write_all(answer.as_bytes()).await.unwrap(),
            }
        }
    });
    return DroppingServer { base, requests };
}

fn metadata() -> serde_json::Value {
    return serde_json::json!({ "name": "big", "parents": ["p"] });
}

/// A session at `/session` for each new upload: `count` sessions.
async fn mount_session(
    count: u64,
    server: &MockServer,
) {
    let session = format!("{}/session", server.uri());
    Mock::given(method("POST"))
        .and(path("/upload/drive/v3/files"))
        .respond_with(ResponseTemplate::new(200).insert_header("Location", session.as_str()))
        .expect(count)
        .mount(server)
        .await;
}

fn open_sessions(drive: &DriveClient) -> usize {
    return drive.sessions().open.lock().unwrap().len();
}

/// Reads a request head, then its body, or only `limit` bytes of the body.
async fn read_request(
    limit: Option<usize>,
    stream: &mut TcpStream,
) -> ReceivedRequest {
    let mut data = Vec::new();
    let mut buffer = [0_u8; 4096];
    let end = loop {
        let read = stream.read(&mut buffer).await.unwrap();
        assert_ne!(
            read, 0,
            "the client closed before the end of the head"
        );
        data.extend_from_slice(&buffer[..read]);
        match data.windows(4).position(|w| return w == b"\r\n\r\n") {
            None => {}
            Some(end) => {
                break end.checked_add(4).unwrap();
            }
        }
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':').or_none()?;
            return name
                .eq_ignore_ascii_case("content-length")
                .then(|| return value.trim().parse().unwrap());
        })
        .unwrap_or_default();
    let wanted = limit.map_or(length, |limit| return limit.min(length));
    let whole = end.checked_add(wanted).unwrap();
    while data.len() < whole {
        let read = stream.read(&mut buffer).await.unwrap();
        assert_ne!(
            read, 0,
            "the client closed before the end of the body"
        );
        data.extend_from_slice(&buffer[..read]);
    }
    return ReceivedRequest {
        body: data[end..whole].to_vec(),
        head,
    };
}

#[test]
fn reads_the_received_bytes_of_a_range() {
    assert_eq!(received_bytes(None).unwrap(), 0);
    assert_eq!(
        received_bytes(Some("bytes=0-0")).unwrap(),
        1
    );
    assert_eq!(
        received_bytes(Some("bytes=0-399")).unwrap(),
        400
    );
    received_bytes(Some("bytes=5-9")).unwrap_err();
    received_bytes(Some("bytes=0-x")).unwrap_err();
    received_bytes(Some(&format!("bytes=0-{}", u64::MAX))).unwrap_err();
}

#[tokio::test]
async fn returns_the_file_when_drive_has_all_the_bytes() {
    let server = MockServer::start().await;
    let SourceFile { _dir, path: source } = source_file();
    let drive = client(&server).await;
    mount_session(1, &server).await;
    Mock::given(method("PUT"))
        .and(header(
            "Content-Range",
            "bytes 0-999/1000",
        ))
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
    assert!(upload(&drive, &server, &source).await.unwrap_err().transient);
    assert_eq!(
        upload(&drive, &server, &source).await.unwrap()["id"],
        "f"
    );
}

fn source_file() -> SourceFile {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("big");
    fs::write(&source, content()).unwrap();
    return SourceFile {
        _dir: dir,
        path: source,
    };
}

/// One try to upload `source` as a new file.
async fn upload(
    drive: &DriveClient,
    server: &MockServer,
    source: &Path,
) -> Result<serde_json::Value, RemoteError> {
    let url = Url::parse(&format!(
        "{}/upload/drive/v3/files",
        server.uri()
    ))
    .unwrap();
    return send(
        drive,
        "id",
        &metadata(),
        Method::POST,
        source,
        url,
    )
    .await;
}
