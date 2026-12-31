//! Resumable uploads. After a failure, the next try asks Drive where the upload stopped, and
//! sends only the rest. The session addresses stay in memory: an address can write the file.

use std::collections::HashMap;
use std::future;
use std::io;
use std::io::ErrorKind;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use futures_util::stream;
use futures_util::stream::StreamExt as _;
use lokaldrive_core::api::RemoteError;
use lokaldrive_exit::OrError as _;
use reqwest::Method;
use reqwest::header;
use serde::de::DeserializeOwned;
use tokio::fs;
use tokio::fs::File;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncSeekExt as _;
use tokio_util::io::ReaderStream;
use url::Origin;
use url::Url;

use crate::DriveError;
use crate::LocalRead;
use crate::files::DriveClient;
use crate::files::api_failure;
use crate::param;

/// Drive keeps a session for one week: a session older than this is not tried again.
const SESSION_LIFETIME: Duration = Duration::from_hours(6 * 24);

/// The upload sessions that a failure left open, by upload.
#[derive(Default)]
pub(crate) struct Sessions {
    open: Mutex<HashMap<SessionKey, OpenSession>>,
}

impl Sessions {
    /// Keeps `session` for the next try, and forgets the sessions that Drive dropped.
    fn keep(
        &self,
        key: SessionKey,
        session: OpenSession,
    ) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|_, kept| return kept.opened.elapsed() < SESSION_LIFETIME);
        open.insert(key, session);
    }

    /// Takes the session of `key` out, if a failure left one.
    fn take(
        &self,
        key: &SessionKey,
    ) -> Option<OpenSession> {
        return self.open.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    }
}

/// Where a session stands after a request.
enum Progress<T> {
    /// Drive has all the bytes and made the file.
    Done(T),
    /// The session is gone: only a new session can send the file.
    Expired,
    /// Drive has this many bytes, from the start of the file.
    Received(u64),
    /// The access token expired or was revoked: a long upload can outlive it.
    Unauthorized,
}

/// A session that a failure left open.
struct OpenSession {
    opened: Instant,
    session: UploadSession,
    /// The file when the session started. The rest of a changed file does not fit the start.
    snapshot: Snapshot,
}

/// The same request on the same file: the method, the URL, the metadata, the source.
#[derive(Debug, Hash, PartialEq, Eq)]
struct SessionKey {
    request: String,
    source: PathBuf,
}

impl SessionKey {
    fn new(
        metadata: &serde_json::Value,
        method: &Method,
        source: &Path,
        url: &Url,
    ) -> Self {
        return Self {
            request: format!("{method} {url} {metadata}"),
            source: source.to_owned(),
        };
    }
}

/// The length and the time of the last change of the file.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    len: u64,
    modified: SystemTime,
}

impl Snapshot {
    async fn read(source: &Path) -> Result<Self, RemoteError> {
        let metadata = fs::metadata(source)
            .await
            .map_err(|error| return io(&error, source))
            .or_error()?;
        return metadata
            .modified()
            .map(|modified| {
                return Self {
                    len: metadata.len(),
                    modified,
                };
            })
            .map_err(|error| return io(&error, source));
    }
}

/// The address of an upload session: a request on it needs no other proof, so it has no `Debug`.
struct UploadSession(Url);

impl UploadSession {
    /// Checks the address that Drive gives for a request to `origin`: the token goes with the
    /// content to the session, so only to the same origin.
    fn new(
        origin: &Origin,
        url: Url,
    ) -> Result<Self, RemoteError> {
        if url.origin() != *origin {
            return Err(RemoteError::permanent(format!(
                "upload session on another server: {}",
                url.host_str().unwrap_or_default()
            )));
        }
        return Ok(Self(url));
    }

    fn url(&self) -> Url {
        return self.0.clone();
    }
}

/// Sends `source` in one try, on the session that a failure left open or on a new one.
/// `fields`: the fields of the made file in the answer.
pub(crate) async fn send<T>(
    client: &DriveClient,
    fields: &str,
    metadata: &serde_json::Value,
    method: Method,
    source: &Path,
    url: Url,
) -> Result<T, RemoteError>
where
    T: DeserializeOwned,
{
    let key = SessionKey::new(metadata, &method, source, &url);
    // Taken out first: a file that is gone or changed forgets its session.
    let open = client.sessions().take(&key);
    let snapshot = Snapshot::read(source).await.or_error()?;
    let open = open.filter(|open| {
        return open.snapshot == snapshot && open.opened.elapsed() < SESSION_LIFETIME;
    });
    // Without an open session, the upload starts a new one, as after an expired session.
    let status = match &open {
        None => Ok(Progress::Expired),
        Some(open) => session_status(client, snapshot.len, &open.session).await,
    };
    let resumed = match (open, status) {
        (_, Ok(Progress::Done(item))) => return Ok(item),
        (None, _) | (_, Ok(Progress::Expired)) => None,
        (Some(open), Ok(Progress::Received(received))) => Some((open, received)),
        (Some(open), other) => return settle(client, key, other, open).await,
    };
    let (session, offset) = match resumed {
        None => {
            let address = open_session(client, fields, metadata, method, url).await.or_error()?;
            let session = OpenSession {
                opened: Instant::now(),
                session: address,
                snapshot,
            };
            (session, 0)
        }
        Some(resumed) => resumed,
    };
    let len = session.snapshot.len;
    let result = put_from(
        client,
        len,
        offset,
        &session.session,
        source,
    )
    .await;
    return settle(client, key, result, session).await;
}

/// The next `len` bytes of `file`. A read error, or a file shorter than `len`, is a
/// [`LocalRead`]: an error of the file, not of the network.
fn file_body(
    file: File,
    len: u64,
) -> reqwest::Body {
    let sent = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&sent);
    let content = ReaderStream::new(file.take(len)).map(move |chunk| {
        let bytes = match chunk {
            Err(error) => return Err(LocalRead(error)),
            Ok(bytes) => bytes,
        };
        match u64::try_from(bytes.len()) {
            Err(error) => return Err(LocalRead(io::Error::other(error))),
            Ok(count) => counted.fetch_add(count, Ordering::Relaxed),
        };
        return Ok(bytes);
    });
    // Checked after the last byte: the file became shorter after its snapshot.
    let short = stream::once(async move {
        return (sent.load(Ordering::Relaxed) < len).then(|| {
            return LocalRead(io::Error::new(
                ErrorKind::UnexpectedEof,
                "the file became shorter during its upload",
            ));
        });
    })
    .filter_map(|error| return future::ready(error.map(Err)));
    return reqwest::Body::wrap_stream(content.chain(short));
}

/// A file that is gone or shorter is worth a new try: the uploader then finds out what
/// happened to it.
fn io(
    error: &io::Error,
    source: &Path,
) -> RemoteError {
    let message = format!("{}: {error}", source.display());
    if matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::UnexpectedEof
    ) {
        return RemoteError::transient(message);
    }
    return RemoteError::permanent(message);
}

/// Creates a session for `metadata`, and gives its address.
async fn open_session(
    client: &DriveClient,
    fields: &str,
    metadata: &serde_json::Value,
    method: Method,
    url: Url,
) -> Result<UploadSession, RemoteError> {
    let origin = url.origin();
    let response = client
        .send(
            Some(metadata),
            method,
            &[
                param("uploadType", "resumable"),
                param("fields", fields),
            ],
            url,
        )
        .await
        .or_error()?;
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| return value.to_str().ok())
        .and_then(|address| return Url::parse(address).ok())
        .ok_or_else(|| return RemoteError::permanent("upload session without location"))
        .or_error()?;
    return UploadSession::new(&origin, location);
}

/// Reads the answer of Drive to a request on an upload session.
async fn progress<T>(response: reqwest::Response) -> Result<Progress<T>, RemoteError>
where
    T: DeserializeOwned,
{
    let status = response.status().as_u16();
    match status {
        200 | 201 => {
            let item = response.json().await.map_err(DriveError::from).or_error()?;
            return Ok(Progress::Done(item));
        }
        // "Resume Incomplete": the `Range` header gives the bytes that Drive has.
        308 => {
            let range = response.headers().get(header::RANGE);
            let range = range.map(|value| return value.to_str().unwrap_or_default());
            return received_bytes(range).map(Progress::Received);
        }
        401 => return Ok(Progress::Unauthorized),
        404 | 410 => return Ok(Progress::Expired),
        _ => return Err(DriveError::Api(api_failure(response).await).into()),
    }
}

/// Sends the bytes of `source` from `offset` to the end, `len`.
async fn put_from<T>(
    client: &DriveClient,
    len: u64,
    offset: u64,
    session: &UploadSession,
    source: &Path,
) -> Result<Progress<T>, RemoteError>
where
    T: DeserializeOwned,
{
    let (last, left) = match (
        len.checked_sub(1),
        len.checked_sub(offset),
    ) {
        (Some(last), Some(left)) if left > 0 => (last, left),
        // Nothing left to send: the status query also closes the session.
        _ => return session_status(client, len, session).await,
    };
    let mut file = File::open(source)
        .await
        .map_err(|error| return io(&error, source))
        .or_error()?;
    file.seek(SeekFrom::Start(offset))
        .await
        .map_err(|error| return io(&error, source))
        .or_error()?;
    let range = format!("bytes {offset}-{last}/{len}");
    let response = client
        .send_once(
            |request| {
                return request
                    .header(header::CONTENT_LENGTH, left)
                    .header(header::CONTENT_RANGE, range)
                    .body(file_body(file, left));
            },
            Method::PUT,
            session.url(),
        )
        .await
        .map_err(|error| match error.local_read() {
            None => return error.into(),
            Some(local) => return io(&local.0, source),
        })
        .or_error()?;
    return progress(response).await;
}

/// The count of bytes in the `Range` header of a 308 answer: `bytes=0-<last>`. No header: none.
fn received_bytes(range: Option<&str>) -> Result<u64, RemoteError> {
    let range = match range {
        None => return Ok(0),
        Some(range) => range,
    };
    return range
        .strip_prefix("bytes=0-")
        .and_then(|last| return last.parse::<u64>().ok())
        .and_then(|last| return last.checked_add(1))
        .ok_or_else(|| {
            return RemoteError::permanent(format!(
                "upload session: unexpected range {range:?}"
            ));
        });
}

/// Asks Drive how many of the `len` bytes it has, without sending content.
async fn session_status<T>(
    client: &DriveClient,
    len: u64,
    session: &UploadSession,
) -> Result<Progress<T>, RemoteError>
where
    T: DeserializeOwned,
{
    let response = client
        .send_once(
            |request| {
                return request.header(header::CONTENT_LENGTH, 0).header(
                    header::CONTENT_RANGE,
                    format!("bytes */{len}"),
                );
            },
            Method::PUT,
            session.url(),
        )
        .await
        .or_error()?;
    return progress(response).await;
}

/// The end of a try: the made file, or an error. A failure worth a new try keeps the session.
async fn settle<T>(
    client: &DriveClient,
    key: SessionKey,
    result: Result<Progress<T>, RemoteError>,
    session: OpenSession,
) -> Result<T, RemoteError> {
    let error = match result {
        Ok(Progress::Done(item)) => return Ok(item),
        // The uploader tries again later, with a new session.
        Ok(Progress::Expired) => {
            return Err(RemoteError::transient(
                "upload session expired",
            ));
        }
        Ok(Progress::Received(received)) => RemoteError::transient(format!(
            "upload stopped after {received} of {} bytes",
            session.snapshot.len
        )),
        // The next try gets a new token.
        Ok(Progress::Unauthorized) => {
            client.invalidate_token().await;
            RemoteError::transient("upload session: access token refused")
        }
        Err(error) => error,
    };
    if error.transient {
        client.sessions().keep(key, session);
    }
    return Err(error);
}

#[cfg(test)]
mod tests;
