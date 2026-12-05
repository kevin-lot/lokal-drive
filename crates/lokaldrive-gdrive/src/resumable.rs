//! The content of a resumable upload session. After a failure, Drive tells how many bytes it has,
//! and only the rest is sent again.

use std::path::Path;
use std::time::SystemTime;

use lokaldrive_core::remote::RemoteError;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use url::Url;

use crate::Error;
use crate::drive::{DriveClient, MAX_ATTEMPTS, jittered};

/// Where a session stands after a request.
enum Progress<T> {
    /// Drive has all the bytes and made the file.
    Done(T),
    /// The session is gone: it lasts one week. Only a new session can send the file.
    Expired,
    /// Drive has this many bytes, from the start of the file.
    Received(u64),
    /// The access token expired or was revoked: a long upload can outlive it.
    Unauthorized,
}

/// The length and the time of the last change of the file. A resume needs the same file.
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
    /// Sends the content of `source` to the upload `session`, and returns the made file. After
    /// a failure that is worth a retry, it asks Drive where the upload stopped and sends the rest.
    pub(crate) async fn send_content<T: DeserializeOwned>(
        &self,
        session: &Url,
        source: &Path,
    ) -> Result<T, RemoteError> {
        let snapshot = Snapshot::read(source).await?;
        let mut attempt = 1;
        let mut backoff = self.initial_backoff();
        let mut renewed = false;
        // `None`: the failed request leaves the position unknown, so ask Drive first.
        let mut position = Some(0);
        loop {
            let result = match position {
                None => self.session_status(snapshot.len, session).await,
                Some(offset) => self.put_from(snapshot.len, offset, session, source).await,
            };
            let error = match result {
                Ok(Progress::Done(item)) => return Ok(item),
                // Worth a retry, but with a new session: the uploader sends the file again.
                Ok(Progress::Expired) => {
                    return Err(RemoteError::transient("the upload session expired"));
                }
                Ok(Progress::Received(received)) if position.is_none_or(|sent| received > sent) => {
                    // The bytes after `received` come from the file again: it must not change.
                    if Snapshot::read(source).await? != snapshot {
                        return Err(RemoteError::transient(format!(
                            "{}: changed during the upload",
                            source.display()
                        )));
                    }
                    position = Some(received);
                    continue;
                }
                Ok(Progress::Received(_)) => {
                    RemoteError::transient("the upload session did not take more bytes")
                }
                // Renew the token once, as `send_with` does. The position is unknown again.
                Ok(Progress::Unauthorized) if !renewed => {
                    self.invalidate_token().await;
                    renewed = true;
                    position = None;
                    continue;
                }
                Ok(Progress::Unauthorized) => {
                    RemoteError::permanent("upload session: the new access token was refused")
                }
                Err(error) => error,
            };
            // Not MAX_CONNECT_ATTEMPTS, as in `send_with`: a Wi-Fi link often comes back after
            // 5 to 30 s. The 6 attempts wait about 15 s, so the upload can continue.
            if !error.transient || attempt >= MAX_ATTEMPTS {
                return Err(error);
            }
            tracing::debug!(attempt, ?backoff, %error, "retrying the upload session");
            tokio::time::sleep(jittered(backoff)).await;
            backoff = backoff.saturating_mul(2);
            attempt += 1;
            position = None;
        }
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
        let rest = file.take(len - offset);
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(rest));
        let range = format!("bytes {offset}-{}/{len}", len - 1);
        let token = self.bearer().await?;
        let response = self
            .http()
            .put(session.clone())
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_LENGTH, len - offset)
            .header(reqwest::header::CONTENT_RANGE, range)
            .body(body)
            .send()
            .await
            .map_err(Error::from)?;
        progress(response).await
    }

    /// Asks Drive how many bytes of the `len` bytes it has, without sending content.
    async fn session_status<T: DeserializeOwned>(
        &self,
        len: u64,
        session: &Url,
    ) -> Result<Progress<T>, RemoteError> {
        let token = self.bearer().await?;
        let response = self
            .http()
            .put(session.clone())
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_LENGTH, 0)
            .header(reqwest::header::CONTENT_RANGE, format!("bytes */{len}"))
            .send()
            .await
            .map_err(Error::from)?;
        progress(response).await
    }
}

fn io(error: &std::io::Error, source: &Path) -> RemoteError {
    RemoteError::permanent(format!("{}: {error}", source.display()))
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
