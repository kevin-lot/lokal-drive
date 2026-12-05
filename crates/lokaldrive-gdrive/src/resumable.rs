//! Resumable uploads. Drive gives each upload a session address, and keeps the bytes it got
//! there for one week. After a failure, the next try asks Drive where the upload stopped and
//! sends only the rest. The sessions stay in memory only: an address is enough to write the file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use futures_util::stream::{self, StreamExt as _};
use lokaldrive_core::remote::RemoteError;
use reqwest::Method;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio_util::io::ReaderStream;
use url::Url;

use crate::drive::DriveClient;
use crate::{Error, LocalRead};

/// Drive keeps a session for one week: a session older than this is not tried again.
const SESSION_LIFETIME: Duration = Duration::from_hours(6 * 24);

/// The upload sessions that a failure left open, by upload.
#[derive(Default)]
pub(crate) struct Sessions {
    open: Mutex<HashMap<SessionKey, OpenSession>>,
}

impl Sessions {
    /// Keeps `session` for the next try, and forgets the sessions that Drive dropped.
    fn keep(&self, key: SessionKey, session: OpenSession) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|_, kept| kept.opened.elapsed() < SESSION_LIFETIME);
        open.insert(key, session);
    }

    /// Takes the session of `key` out, if a failure left one.
    fn take(&self, key: &SessionKey) -> Option<OpenSession> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }
}

/// A session that a failure left open.
struct OpenSession {
    opened: Instant,
    /// The file when the session started. The rest of a changed file does not fit the start.
    snapshot: Snapshot,
    url: Url,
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

/// The same request on the same file: the method, the URL, the metadata, the source.
#[derive(Debug, Hash, PartialEq, Eq)]
struct SessionKey {
    request: String,
    source: PathBuf,
}

impl SessionKey {
    fn new(metadata: &serde_json::Value, method: &Method, source: &Path, url: &Url) -> Self {
        Self {
            request: format!("{method} {url} {metadata}"),
            source: source.to_owned(),
        }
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
        let metadata = tokio::fs::metadata(source)
            .await
            .map_err(|e| io(&e, source))?;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified().map_err(|e| io(&e, source))?,
        })
    }
}

impl DriveClient {
    /// Sends `source` in one try: on the session that a failure left open for this upload, else
    /// on a new session. A failure worth a new try leaves the session open for the next try.
    /// `fields`: the fields of the made file in the answer.
    pub(crate) async fn resumable_upload<T: DeserializeOwned>(
        &self,
        fields: &str,
        metadata: &serde_json::Value,
        method: Method,
        source: &Path,
        url: Url,
    ) -> Result<T, RemoteError> {
        let key = SessionKey::new(metadata, &method, source, &url);
        // Taken out first: a file that is gone or changed forgets its session.
        let open = self.upload_sessions.take(&key);
        let snapshot = Snapshot::read(source).await?;
        let open = open
            .filter(|open| open.snapshot == snapshot && open.opened.elapsed() < SESSION_LIFETIME);
        let resumed = match open {
            None => None,
            Some(open) => match self.session_status(snapshot.len, &open.url).await {
                Ok(Progress::Done(item)) => return Ok(item),
                Ok(Progress::Expired) => None,
                Ok(Progress::Received(received)) => Some((open, received)),
                other => return self.settle(key, other, open).await,
            },
        };
        let (session, offset) = match resumed {
            None => {
                let url = self.open_session(fields, metadata, method, url).await?;
                let opened = Instant::now();
                (
                    OpenSession {
                        opened,
                        snapshot,
                        url,
                    },
                    0,
                )
            }
            Some(resumed) => resumed,
        };
        let len = session.snapshot.len;
        let result = self.put_from(len, offset, &session.url, source).await;
        self.settle(key, result, session).await
    }

    /// Creates a session for `metadata`, and gives its address.
    async fn open_session(
        &self,
        fields: &str,
        metadata: &serde_json::Value,
        method: Method,
        url: Url,
    ) -> Result<Url, RemoteError> {
        let origin = url.origin();
        let response = self
            .send(
                Some(metadata),
                method,
                &[("uploadType", "resumable"), ("fields", fields)],
                url,
            )
            .await?;
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| Url::parse(v).ok())
            .ok_or_else(|| RemoteError::permanent("upload session without location"))?;
        // The token goes with the content to the session: only on the origin of the request
        // that made it. The address itself is not shown: its `upload_id` is a credential.
        if location.origin() != origin {
            return Err(RemoteError::permanent(format!(
                "upload session on another server: {}",
                location.host_str().unwrap_or_default()
            )));
        }
        Ok(location)
    }

    /// Sends the bytes of `source` from `offset` to the end, `len`.
    async fn put_from<T: DeserializeOwned>(
        &self,
        len: u64,
        offset: u64,
        session: &Url,
        source: &Path,
    ) -> Result<Progress<T>, RemoteError> {
        // Nothing left to send: the status query also closes the session.
        if offset >= len {
            return self.session_status(len, session).await;
        }
        let mut file = tokio::fs::File::open(source)
            .await
            .map_err(|e| io(&e, source))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| io(&e, source))?;
        let range = format!("bytes {offset}-{}/{len}", len - 1);
        let response = self
            .send_once(
                |request| {
                    request
                        .header(reqwest::header::CONTENT_LENGTH, len - offset)
                        .header(reqwest::header::CONTENT_RANGE, range)
                        .body(file_body(file, len - offset))
                },
                Method::PUT,
                session.clone(),
            )
            .await;
        let response = match response {
            Err(error) => match error.local_read() {
                None => return Err(error.into()),
                Some(local) => return Err(io(&local.0, source)),
            },
            Ok(response) => response,
        };
        progress(response).await
    }

    /// Asks Drive how many of the `len` bytes it has, without sending content.
    async fn session_status<T: DeserializeOwned>(
        &self,
        len: u64,
        session: &Url,
    ) -> Result<Progress<T>, RemoteError> {
        let response = self
            .send_once(
                |request| {
                    request
                        .header(reqwest::header::CONTENT_LENGTH, 0)
                        .header(reqwest::header::CONTENT_RANGE, format!("bytes */{len}"))
                },
                Method::PUT,
                session.clone(),
            )
            .await?;
        progress(response).await
    }

    /// The end of a try: the made file, or an error. A failure worth a new try keeps the session.
    async fn settle<T>(
        &self,
        key: SessionKey,
        result: Result<Progress<T>, RemoteError>,
        session: OpenSession,
    ) -> Result<T, RemoteError> {
        let error = match result {
            Ok(Progress::Done(item)) => return Ok(item),
            // The uploader tries again later, with a new session.
            Ok(Progress::Expired) => return Err(RemoteError::transient("upload session expired")),
            Ok(Progress::Received(received)) => RemoteError::transient(format!(
                "upload stopped after {received} of {} bytes",
                session.snapshot.len
            )),
            // The next try gets a new token.
            Ok(Progress::Unauthorized) => {
                self.invalidate_token().await;
                RemoteError::transient("upload session: access token refused")
            }
            Err(error) => error,
        };
        if error.transient {
            self.upload_sessions.keep(key, session);
        }
        Err(error)
    }
}

/// The next `len` bytes of `file`. A read error, or a file shorter than `len`, is a
/// [`LocalRead`]: an error of the file, not of the network.
fn file_body(file: tokio::fs::File, len: u64) -> reqwest::Body {
    let sent = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&sent);
    let content = ReaderStream::new(file.take(len)).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            counted.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        chunk.map_err(LocalRead)
    });
    // Checked after the last byte: the file became shorter after its snapshot.
    let short = stream::once(async move {
        (sent.load(Ordering::Relaxed) < len).then(|| {
            LocalRead(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the file became shorter during its upload",
            ))
        })
    })
    .filter_map(|error| std::future::ready(error.map(Err)));
    reqwest::Body::wrap_stream(content.chain(short))
}

/// A file that is gone or shorter is worth a new try: the uploader then finds out what
/// happened to it.
fn io(error: &std::io::Error, source: &Path) -> RemoteError {
    let message = format!("{}: {error}", source.display());
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
    ) {
        return RemoteError::transient(message);
    }
    RemoteError::permanent(message)
}

/// Reads the answer of Drive to a request on an upload session.
async fn progress<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<Progress<T>, RemoteError> {
    let status = response.status().as_u16();
    match status {
        200 | 201 => Ok(Progress::Done(response.json().await.map_err(Error::from)?)),
        // "Resume Incomplete": the `Range` header gives the bytes that Drive has.
        308 => {
            let range = response.headers().get(reqwest::header::RANGE);
            let range = range.map(|value| value.to_str().unwrap_or_default());
            received_bytes(range).map(Progress::Received)
        }
        401 => Ok(Progress::Unauthorized),
        404 | 410 => Ok(Progress::Expired),
        _ => {
            let message = response.text().await.unwrap_or_default();
            Err(Error::Api { message, status }.into())
        }
    }
}

/// The count of bytes in the `Range` header of a 308 answer: `bytes=0-<last>`. No header: none.
fn received_bytes(range: Option<&str>) -> Result<u64, RemoteError> {
    let range = match range {
        None => return Ok(0),
        Some(range) => range,
    };
    let count = match range.strip_prefix("bytes=0-") {
        None => None,
        Some(last) => last
            .parse::<u64>()
            .ok()
            .and_then(|last| last.checked_add(1)),
    };
    match count {
        None => Err(RemoteError::permanent(format!(
            "upload session: unexpected range {range:?}"
        ))),
        Some(count) => Ok(count),
    }
}

#[cfg(test)]
mod tests;
