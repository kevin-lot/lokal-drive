//! [`RemoteDrive`] implementation over the Drive v3 REST API.

use std::time::{SystemTime, UNIX_EPOCH};

use std::path::Path;

use lokaldrive_core::remote::{
    ChangesPage, FOLDER_MIME, Quota, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};
use reqwest::Method;
use serde::Deserialize;
use url::Url;

use crate::Error;
use crate::drive::{DriveClient, de_opt_u64};

/// Fields the sync engine needs for every item.
const ITEM_FIELDS: &str = "id,name,mimeType,parents,size,modifiedTime,createdTime,md5Checksum,\
                           version,trashed,shortcutDetails(targetId)";

/// Listing requests in flight when listing the whole Drive.
const LISTING_PARALLEL: usize = 8;

/// Files up to this size are sent in one multipart request; larger ones use a resumable
/// session that streams them from disk.
const MULTIPART_MAX: u64 = 5 << 20;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiChange {
    change_type: Option<String>,
    file: Option<ApiItem>,
    file_id: Option<String>,
    #[serde(default)]
    removed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiItem {
    created_time: Option<String>,
    id: String,
    md5_checksum: Option<String>,
    mime_type: String,
    modified_time: Option<String>,
    name: String,
    #[serde(default)]
    parents: Vec<String>,
    shortcut_details: Option<ShortcutDetails>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    size: Option<u64>,
    #[serde(default)]
    trashed: bool,
    /// Drive encodes int64 values as strings.
    #[serde(default, deserialize_with = "de_opt_u64")]
    version: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeList {
    /// Read one at a time (`read_change`): one change that cannot be read must not stop the
    /// others, since the poll would get the same page again.
    #[serde(default)]
    changes: Vec<serde_json::Value>,
    new_start_page_token: Option<String>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemList {
    #[serde(default)]
    files: Vec<ApiItem>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortcutDetails {
    target_id: Option<String>,
}

impl DriveClient {
    /// Resumable upload: one request creates the session with the metadata, a second streams
    /// the content (never loaded in memory).
    async fn resumable_upload(
        &self,
        metadata: &serde_json::Value,
        method: Method,
        source: &Path,
        url: Url,
    ) -> Result<RemoteItem, RemoteError> {
        let io = |e: std::io::Error| RemoteError::permanent(format!("{}: {e}", source.display()));
        let size = tokio::fs::metadata(source).await.map_err(io)?.len();
        let origin = url.origin();
        let session = self
            .send(
                Some(metadata),
                method,
                &[("uploadType", "resumable"), ("fields", ITEM_FIELDS)],
                url,
            )
            .await?;
        let location = session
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
        let file = tokio::fs::File::open(source).await.map_err(io)?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let token = self.bearer().await?;
        let response = self
            .http()
            .put(location)
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(body)
            .send()
            .await
            .map_err(Error::from)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let message = response.text().await.unwrap_or_default();
            return Err(Error::Api { message, status }.into());
        }
        let item: ApiItem = response.json().await.map_err(Error::from)?;
        Ok(item.into())
    }

    /// Picks the cheapest upload: one multipart request for small files, a resumable session
    /// otherwise.
    async fn upload(
        &self,
        metadata: &serde_json::Value,
        method: Method,
        source: &Path,
        url: Url,
    ) -> Result<RemoteItem, RemoteError> {
        let io = |e: std::io::Error| RemoteError::permanent(format!("{}: {e}", source.display()));
        let size = tokio::fs::metadata(source).await.map_err(io)?.len();
        if size > MULTIPART_MAX {
            return self.resumable_upload(metadata, method, source, url).await;
        }
        let content = tokio::fs::read(source).await.map_err(io)?;
        let boundary = format!("lokaldrive-{}", crate::auth::random_token()?);
        let mut body = format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
             --{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(&content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let item: ApiItem = self
            .send_bytes(
                &body,
                &format!("multipart/related; boundary={boundary}"),
                method,
                &[("uploadType", "multipart"), ("fields", ITEM_FIELDS)],
                url,
            )
            .await?
            .json()
            .await
            .map_err(Error::from)?;
        Ok(item.into())
    }
}

impl RemoteDrive for DriveClient {
    async fn changes(&self, page_token: &str) -> Result<ChangesPage, RemoteError> {
        let fields = format!(
            "nextPageToken,newStartPageToken,changes(changeType,removed,fileId,file({ITEM_FIELDS}))"
        );
        let list: ChangeList = self
            .get_json(
                "changes",
                &[
                    ("pageToken", page_token),
                    ("pageSize", "1000"),
                    ("includeRemoved", "true"),
                    ("restrictToMyDrive", "true"),
                    ("spaces", "drive"),
                    ("fields", fields.as_str()),
                ],
            )
            .await?;
        let changes = list
            .changes
            .into_iter()
            .filter_map(read_change)
            // Shared drive changes are out of scope.
            .filter(|c| c.change_type.as_deref().is_none_or(|t| t == "file"))
            .filter_map(|c| match (c.removed, c.file, c.file_id) {
                (false, Some(file), _) => Some(RemoteChange::Changed(file.into())),
                (_, _, Some(file_id)) => Some(RemoteChange::Removed { file_id }),
                _ => None,
            })
            .collect();
        Ok(ChangesPage {
            changes,
            new_start_page_token: list.new_start_page_token,
            next_page_token: list.next_page_token,
        })
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({
            "name": name, "mimeType": FOLDER_MIME, "parents": [parent_id]
        });
        let item: ApiItem = self
            .send(
                Some(&metadata),
                Method::POST,
                &[("fields", ITEM_FIELDS)],
                self.api_url("files")?,
            )
            .await?
            .json()
            .await
            .map_err(Error::from)?;
        Ok(item.into())
    }

    async fn download(&self, file_id: &str, sink: Sink<'_>) -> Result<(), RemoteError> {
        check_file_id(file_id)?;
        let mut response = self
            .get(&format!("files/{file_id}"), &[("alt", "media")])
            .await?;
        while let Some(chunk) = response.chunk().await.map_err(Error::from)? {
            sink(&chunk).map_err(|e| RemoteError::permanent(format!("cache write: {e}")))?;
        }
        Ok(())
    }

    async fn get_item(&self, file_id: &str) -> Result<Option<RemoteItem>, RemoteError> {
        check_file_id(file_id)?;
        match self
            .get_json::<ApiItem>(&format!("files/{file_id}"), &[("fields", ITEM_FIELDS)])
            .await
        {
            Ok(item) => Ok(Some(item.into())),
            Err(Error::Api { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let fields = format!("nextPageToken,files({ITEM_FIELDS})");
        let listed = crate::listing::list_parallel(
            |window| {
                let fields = fields.clone();
                async move {
                    let q = format!(
                        "trashed = false and modifiedTime >= '{}' and modifiedTime < '{}'",
                        rfc3339_millis(window.from),
                        rfc3339_millis(window.to),
                    );
                    let mut query = vec![
                        ("q", q.as_str()),
                        ("fields", fields.as_str()),
                        ("pageSize", "1000"),
                        ("orderBy", "modifiedTime"),
                        ("spaces", "drive"),
                        ("corpora", "user"),
                    ];
                    if let Some(token) = window.page_token.as_deref() {
                        query.push(("pageToken", token));
                    }
                    let page: ItemList = self.get_json("files", &query).await?;
                    Ok::<_, RemoteError>(crate::listing::Page {
                        items: page.files.into_iter().map(RemoteItem::from).collect(),
                        next_page_token: page.next_page_token,
                    })
                }
            },
            SystemTime::now(),
            LISTING_PARALLEL,
        )
        .await?;
        tracing::info!(count = listed.len(), "My Drive listed");
        Ok(listed)
    }

    async fn quota(&self) -> Result<Quota, RemoteError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct About {
            storage_quota: StorageQuota,
        }
        #[derive(Deserialize)]
        struct StorageQuota {
            #[serde(default, deserialize_with = "de_opt_u64")]
            limit: Option<u64>,
            #[serde(default, deserialize_with = "de_opt_u64")]
            usage: Option<u64>,
        }
        let about: About = self
            .get_json("about", &[("fields", "storageQuota(limit,usage)")])
            .await?;
        Ok(Quota {
            limit: about.storage_quota.limit,
            used: about.storage_quota.usage.unwrap_or(0),
        })
    }

    async fn read_range(
        &self,
        file_id: &str,
        len: u64,
        offset: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        check_file_id(file_id)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let range = format!("bytes={offset}-{}", offset + len - 1);
        let response = self
            .send_with(
                |request| request.header(reqwest::header::RANGE, range.as_str()),
                Method::GET,
                &[("alt", "media")],
                self.api_url(&format!("files/{file_id}"))?,
            )
            .await;
        let mut response = match response {
            Ok(response) => response,
            // Past the end of the file.
            Err(Error::Api { status: 416, .. }) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        // A server that ignores the range sends the whole file from its first byte: these are
        // the bytes asked for only when the range starts there.
        match (response.status().as_u16(), offset) {
            (206, _) | (200, 0) => {}
            (status, _) => {
                return Err(RemoteError::permanent(format!(
                    "byte range not served (HTTP {status})"
                )));
            }
        }
        // Never more than asked: the whole file may come.
        let limit = usize::try_from(len).unwrap_or(usize::MAX);
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(Error::from)? {
            let room = limit - data.len();
            data.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if data.len() == limit {
                break;
            }
        }
        Ok(data)
    }

    async fn root_id(&self) -> Result<String, RemoteError> {
        #[derive(Deserialize)]
        struct Root {
            id: String,
        }
        let root: Root = self.get_json("files/root", &[("fields", "id")]).await?;
        Ok(root.id)
    }

    async fn start_page_token(&self) -> Result<String, RemoteError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Start {
            start_page_token: String,
        }
        let start: Start = self.get_json("changes/startPageToken", &[]).await?;
        Ok(start.start_page_token)
    }

    async fn trash(&self, file_id: &str) -> Result<(), RemoteError> {
        check_file_id(file_id)?;
        match self
            .send(
                Some(&serde_json::json!({ "trashed": true })),
                Method::PATCH,
                &[("fields", "id")],
                self.api_url(&format!("files/{file_id}"))?,
            )
            .await
        {
            Ok(_) | Err(Error::Api { status: 404, .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn update_metadata(
        &self,
        file_id: &str,
        move_from_to: Option<(&str, &str)>,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        check_file_id(file_id)?;
        let mut query = vec![("fields", ITEM_FIELDS)];
        if let Some((from, to)) = move_from_to {
            query.push(("removeParents", from));
            query.push(("addParents", to));
        }
        let item: ApiItem = self
            .send(
                Some(&serde_json::json!({ "name": name })),
                Method::PATCH,
                &query,
                self.api_url(&format!("files/{file_id}"))?,
            )
            .await?
            .json()
            .await
            .map_err(Error::from)?;
        Ok(item.into())
    }

    async fn upload_content(
        &self,
        file_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        check_file_id(file_id)?;
        let url = self
            .upload_base()?
            .join(&format!("files/{file_id}"))
            .map_err(Error::from)?;
        self.upload(&serde_json::json!({}), Method::PATCH, source, url)
            .await
    }

    async fn upload_new(
        &self,
        name: &str,
        parent_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({ "name": name, "parents": [parent_id] });
        let url = self.upload_base()?.join("files").map_err(Error::from)?;
        self.upload(&metadata, Method::POST, source, url).await
    }
}

impl From<Error> for RemoteError {
    fn from(error: Error) -> Self {
        let transient = match &error {
            Error::Api { status, .. } => *status == 429 || *status >= 500,
            Error::Http(e) => e.is_timeout() || e.is_connect() || e.is_request() || e.is_body(),
            Error::Io(_) | Error::NotYetAvailable(_) => true,
            _ => false,
        };
        Self {
            message: error.to_string(),
            transient,
        }
    }
}

impl From<ApiItem> for RemoteItem {
    fn from(api: ApiItem) -> Self {
        Self {
            created: parse_time(api.created_time.as_deref()),
            id: api.id,
            md5: api.md5_checksum,
            mime_type: api.mime_type,
            modified: parse_time(api.modified_time.as_deref()),
            name: api.name,
            parents: api.parents,
            shortcut_target: api.shortcut_details.and_then(|s| s.target_id),
            size: api.size,
            trashed: api.trashed,
            version: api.version.and_then(|v| i64::try_from(v).ok()),
        }
    }
}

/// Drive IDs are letters, digits, `-` and `_`: safe in a URL path.
pub(crate) fn is_drive_id(file_id: &str) -> bool {
    !file_id.is_empty()
        && file_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_file_id(file_id: &str) -> Result<(), RemoteError> {
    if !is_drive_id(file_id) {
        return Err(RemoteError::permanent(format!(
            "unexpected Drive file ID {file_id:?}"
        )));
    }
    Ok(())
}

/// Parses Drive's RFC 3339 timestamps (`2026-11-30T14:05:09.123Z`).
fn parse_time(value: Option<&str>) -> SystemTime {
    value
        .and_then(|v| v.parse::<jiff::Timestamp>().ok())
        .and_then(|t| SystemTime::try_from(t).ok())
        .unwrap_or(UNIX_EPOCH)
}

/// One change of a page, or `None`, with a warning, when it cannot be read. The next full
/// resync reads the item again.
fn read_change(value: serde_json::Value) -> Option<ApiChange> {
    let file_id = value
        .get("fileId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match serde_json::from_value(value) {
        Err(e) => {
            tracing::warn!(file_id, "a change from Drive cannot be read, left out: {e}");
            None
        }
        Ok(change) => Some(change),
    }
}

/// `time` as Drive's queries write it: RFC 3339 in UTC, with milliseconds.
fn rfc3339_millis(time: SystemTime) -> String {
    let timestamp = jiff::Timestamp::try_from(time).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    format!("{timestamp:.3}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{ClientCredentials, OAuthEndpoints};
    use crate::credentials::StoredCredentials;
    use url::Url;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_change_that_cannot_be_read_does_not_stop_the_page() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/changes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "changes": [
                    {"changeType": "file", "removed": false, "fileId": "bad",
                     "file": {"id": "bad", "name": "b", "mimeType": "text/plain",
                              "size": "not a number"}},
                    {"changeType": "file", "removed": false, "fileId": "good",
                     "file": {"id": "good", "name": "g", "mimeType": "text/plain", "size": "3"}}
                ],
                "newStartPageToken": "43"
            })))
            .mount(&server)
            .await;
        // The poll would get the same page again: the other changes of the page must come.
        let page = drive.changes("42").await.unwrap();
        assert_eq!(page.changes.len(), 1);
        assert!(matches!(&page.changes[0], RemoteChange::Changed(i) if i.id == "good"));
        assert_eq!(page.new_start_page_token.as_deref(), Some("43"));
    }

    #[tokio::test]
    async fn a_range_answered_with_the_whole_file_is_not_served() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        // The Range header ignored: 200 and the whole file, from its first byte.
        Mock::given(path("/drive/v3/files/big"))
            .and(query_param("alt", "media"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(b"0123456789abcdefghij".to_vec()),
            )
            .mount(&server)
            .await;
        // Not the bytes at offset 10: an error, so that the reader waits for the download.
        assert!(drive.read_range("big", 4, 10).await.is_err());
        // From the start, the whole file holds the range: only its first bytes.
        assert_eq!(drive.read_range("big", 4, 0).await.unwrap(), b"0123");
    }

    #[tokio::test]
    async fn an_upload_session_on_another_server_gets_no_token() {
        let server = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        let drive = client(&server).await;
        let session = format!("{}/session/1", elsewhere.uri());
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).insert_header("Location", session.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.txt");
        std::fs::write(
            &source,
            vec![b'x'; usize::try_from(MULTIPART_MAX).unwrap() + 1],
        )
        .unwrap();
        // The client adds the token itself to the request to the session: only to Google.
        assert!(drive.upload_new("a.txt", "p", &source).await.is_err());
    }

    #[tokio::test]
    async fn classifies_errors() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/gone"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404, "message": "File not found: gone."}
            })))
            .mount(&server)
            .await;
        let err = drive
            .download("gone", &mut |_: &[u8]| Ok(()))
            .await
            .unwrap_err();
        assert!(!err.transient);
        assert!(err.message.contains("File not found"));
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
    }

    #[test]
    fn converts_items() {
        let api: ApiItem = serde_json::from_value(serde_json::json!({
            "id": "1", "name": "a.pdf", "mimeType": "application/pdf", "parents": ["p"],
            "size": "42", "version": "17", "md5Checksum": "abc",
            "createdTime": "2026-01-01T00:00:00Z", "modifiedTime": "2026-01-02T00:00:00Z"
        }))
        .unwrap();
        let item = RemoteItem::from(api);
        assert_eq!(item.size, Some(42));
        assert_eq!(item.version, Some(17));
        assert_eq!(item.parents, ["p"]);
        assert!(item.modified > item.created);
        assert!(!item.trashed);
    }

    #[tokio::test]
    async fn downloads_content_in_chunks() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/abc"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 100_000]))
            .mount(&server)
            .await;
        let mut received = Vec::new();
        drive
            .download("abc", &mut |chunk: &[u8]| {
                received.extend_from_slice(chunk);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(received.len(), 100_000);
        assert!(
            drive
                .download("../x", &mut |_: &[u8]| Ok(()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn get_item_and_quota() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404, "message": "File not found"}
            })))
            .mount(&server)
            .await;
        Mock::given(path("/drive/v3/about"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "storageQuota": {"limit": "16106127360", "usage": "1024"}
            })))
            .mount(&server)
            .await;
        assert_eq!(drive.get_item("missing").await.unwrap(), None);
        let quota = drive.quota().await.unwrap();
        assert_eq!(
            quota,
            Quota {
                used: 1024,
                limit: Some(16_106_127_360)
            }
        );
    }

    #[tokio::test]
    async fn lists_everything_in_time_windows() {
        use wiremock::matchers::query_param_contains;
        let server = MockServer::start().await;
        let drive = client(&server).await;
        // Whatever the window, the server answers with the same item: it must appear once.
        Mock::given(path("/drive/v3/files"))
            .and(query_param_contains(
                "q",
                "trashed = false and modifiedTime >= '",
            ))
            .and(query_param("orderBy", "modifiedTime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [{"id": "1", "name": "a", "mimeType": "text/plain", "parents": ["r"],
                           "modifiedTime": "2026-01-01T00:00:00Z"}]
            })))
            .mount(&server)
            .await;
        let items = drive.list_all().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "1");
        assert!(server.received_requests().await.unwrap().len() >= LISTING_PARALLEL);
    }

    #[tokio::test]
    async fn maps_changes_and_skips_shared_drives() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/changes"))
            .and(query_param("pageToken", "42"))
            .and(query_param("restrictToMyDrive", "true"))
            .and(query_param("includeRemoved", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "changes": [
                    {"changeType": "file", "removed": false, "fileId": "1",
                     "file": {"id": "1", "name": "a", "mimeType": "text/plain", "trashed": true}},
                    {"changeType": "file", "removed": true, "fileId": "2"},
                    {"changeType": "drive", "driveId": "shared"}
                ],
                "newStartPageToken": "43"
            })))
            .mount(&server)
            .await;
        let page = drive.changes("42").await.unwrap();
        assert_eq!(page.new_start_page_token.as_deref(), Some("43"));
        assert_eq!(page.changes.len(), 2);
        assert!(matches!(&page.changes[0], RemoteChange::Changed(i) if i.trashed));
        assert!(matches!(&page.changes[1], RemoteChange::Removed { file_id } if file_id == "2"));
    }

    #[test]
    fn parses_drive_timestamps() {
        let t = parse_time(Some("2026-11-30T14:05:09.123Z"));
        let since = t.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(since.as_secs(), 1_796_047_509); // date -u -d 2026-11-30T14:05:09Z +%s
        assert_eq!(since.subsec_millis(), 123);
        assert_eq!(parse_time(Some("garbage")), UNIX_EPOCH);
        assert_eq!(parse_time(None), UNIX_EPOCH);
        // The format of the queries, as humantime wrote it: always 3 decimals, `Z`.
        assert_eq!(rfc3339_millis(t), "2026-11-30T14:05:09.123Z");
        assert_eq!(rfc3339_millis(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
    }

    #[tokio::test]
    async fn reads_byte_ranges() {
        use wiremock::matchers::header;
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/big"))
            .and(query_param("alt", "media"))
            .and(header("range", "bytes=1000-1009"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"0123456789".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            drive.read_range("big", 10, 1000).await.unwrap(),
            b"0123456789"
        );
        assert_eq!(
            drive.read_range("big", 0, 5).await.unwrap(),
            Vec::<u8>::new()
        );
    }

    #[tokio::test]
    async fn small_files_are_sent_in_one_multipart_request() {
        use wiremock::matchers::header_regex;
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "multipart"))
            .and(header_regex(
                "content-type",
                "^multipart/related; boundary=lokaldrive-",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "small", "name": "s.txt", "mimeType": "text/plain"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("s.txt");
        std::fs::write(&source, b"tiny content").unwrap();
        let item = drive.upload_new("s.txt", "p", &source).await.unwrap();
        assert_eq!(item.id, "small");
        let requests = server.received_requests().await.unwrap();
        let upload = requests
            .iter()
            .find(|r| r.url.path() == "/upload/drive/v3/files")
            .unwrap();
        let body = String::from_utf8_lossy(&upload.body);
        assert!(
            body.contains(r#"{"name":"s.txt","parents":["p"]}"#),
            "{body}"
        );
        assert!(body.contains("tiny content"));
        assert!(body.trim_end().ends_with("--"));
    }

    #[tokio::test]
    async fn updates_content_metadata_and_trashes() {
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        let drive = client(&server).await;
        let session = format!("{}/session/2", server.uri());
        let item = serde_json::json!({"id": "f", "name": "b.txt", "mimeType": "text/plain"});
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/f"))
            .respond_with(ResponseTemplate::new(200).insert_header("Location", session.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(item.clone()))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f"))
            .and(query_param("addParents", "new-parent"))
            .and(query_param("removeParents", "old-parent"))
            .and(body_json(serde_json::json!({ "name": "b.txt" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(item.clone()))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f"))
            .and(body_json(serde_json::json!({ "trashed": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/gone"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404, "message": "File not found"}
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("b");
        std::fs::write(
            &source,
            vec![0u8; usize::try_from(MULTIPART_MAX).unwrap() + 1],
        )
        .unwrap();
        assert_eq!(drive.upload_content("f", &source).await.unwrap().id, "f");
        let moved = drive
            .update_metadata("f", Some(("old-parent", "new-parent")), "b.txt")
            .await
            .unwrap();
        assert_eq!(moved.name, "b.txt");
        drive.trash("f").await.unwrap();
        drive.trash("gone").await.unwrap();
    }

    #[tokio::test]
    async fn uploads_new_files_through_a_resumable_session() {
        use wiremock::matchers::{body_bytes, body_json};
        let server = MockServer::start().await;
        let drive = client(&server).await;
        let session = format!("{}/session/1", server.uri());
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "resumable"))
            .and(body_json(
                serde_json::json!({ "name": "a.txt", "parents": ["p"] }),
            ))
            .respond_with(ResponseTemplate::new(200).insert_header("Location", session.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(body_bytes(vec![
                b'x';
                usize::try_from(MULTIPART_MAX).unwrap() + 1
            ]))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "new", "name": "a.txt", "mimeType": "text/plain", "parents": ["p"],
                "size": "5", "md5Checksum": "5d41402abc4b2a76b9719d911017c592", "version": "1"
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.txt");
        let big = vec![b'x'; usize::try_from(MULTIPART_MAX).unwrap() + 1];
        std::fs::write(&source, &big).unwrap();
        let item = drive.upload_new("a.txt", "p", &source).await.unwrap();
        assert_eq!(item.id, "new");
        assert_eq!(item.size, Some(5));
    }
}
