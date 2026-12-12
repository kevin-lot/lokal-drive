//! [`RemoteDrive`] implementation over the Drive v3 REST API.

use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use lokaldrive_core::api::{
    ChangesPage, FOLDER_MIME, Quota, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};
use lokaldrive_core::connectivity::Connectivity;
use reqwest::{Method, header};
use serde::Deserialize;
use tokio::fs;
use url::Url;

use crate::files::{DriveClient, TextNumber};
use crate::listing::Page;
use crate::{DriveError, Reach, auth, listing, resumable};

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
    size: Option<TextNumber>,
    #[serde(default)]
    trashed: bool,
    /// Drive encodes int64 values as strings.
    version: Option<TextNumber>,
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

impl RemoteDrive for DriveClient {
    async fn changes(&self, page_token: &str) -> Result<ChangesPage, RemoteError> {
        let fields = format!(
            "nextPageToken,newStartPageToken,changes(changeType,removed,fileId,file({ITEM_FIELDS}))"
        );
        let list: ChangeList = match self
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
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(list) => list,
        };
        let changes = list
            .changes
            .into_iter()
            .filter_map(read_change)
            // Shared drive changes are out of scope.
            .filter(|change| {
                return change
                    .change_type
                    .as_deref()
                    .is_none_or(|kind| return kind == "file");
            })
            .filter_map(
                |change| match (change.removed, change.file, change.file_id) {
                    (false, Some(file), _) => return Some(RemoteChange::Changed(file.into())),
                    (_, _, Some(file_id)) => return Some(RemoteChange::Removed { file_id }),
                    _ => return None,
                },
            )
            .collect();
        return Ok(ChangesPage {
            changes,
            new_start_page_token: list.new_start_page_token,
            next_page_token: list.next_page_token,
        });
    }

    fn connectivity(&self) -> &Connectivity {
        return self.network();
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({
            "name": name, "mimeType": FOLDER_MIME, "parents": [parent_id]
        });
        let url = match self.api_url("files") {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        let response = match self
            .send(
                Some(&metadata),
                Method::POST,
                &[("fields", ITEM_FIELDS)],
                url,
            )
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(response) => response,
        };
        return read_item(response).await;
    }

    async fn download(&self, file_id: &str, sink: Sink<'_>) -> Result<(), RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let mut response = match self
            .get(&format!("files/{file_id}"), &[("alt", "media")])
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(response) => response,
        };
        loop {
            let received = match self.observe(response.chunk().await.map_err(DriveError::from)) {
                Err(error) => return Err(error.into()),
                Ok(received) => received,
            };
            let chunk = match received {
                None => return Ok(()),
                Some(chunk) => chunk,
            };
            match sink(&chunk)
                .map_err(|error| return RemoteError::permanent(format!("cache write: {error}")))
            {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
    }

    async fn get_item(&self, file_id: &str) -> Result<Option<RemoteItem>, RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        match self
            .get_json::<ApiItem>(&format!("files/{file_id}"), &[("fields", ITEM_FIELDS)])
            .await
        {
            Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(item) => return Ok(Some(item.into())),
        }
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let fields = format!("nextPageToken,files({ITEM_FIELDS})");
        let listed = match listing::list_parallel(
            |window| {
                let fields = fields.clone();
                return async move {
                    let filter = format!(
                        "trashed = false and modifiedTime >= '{}' and modifiedTime < '{}'",
                        rfc3339_millis(window.from),
                        rfc3339_millis(window.to),
                    );
                    let mut query = vec![
                        ("q", filter.as_str()),
                        ("fields", fields.as_str()),
                        ("pageSize", "1000"),
                        ("orderBy", "modifiedTime"),
                        ("spaces", "drive"),
                        ("corpora", "user"),
                    ];
                    match window.page_token.as_deref() {
                        None => {}
                        Some(token) => {
                            query.push(("pageToken", token));
                        }
                    }
                    let page: ItemList = match self.get_json("files", &query).await {
                        Err(error) => return Err(error.into()),
                        Ok(page) => page,
                    };
                    return Ok::<_, RemoteError>(Page {
                        items: page.files.into_iter().map(RemoteItem::from).collect(),
                        next_page_token: page.next_page_token,
                    });
                };
            },
            SystemTime::now(),
            LISTING_PARALLEL,
        )
        .await
        {
            Err(error) => return Err(error),
            Ok(listed) => listed,
        };
        tracing::info!(count = listed.len(), "My Drive listed");
        return Ok(listed);
    }

    async fn quota(&self) -> Result<Quota, RemoteError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct About {
            storage_quota: StorageQuota,
        }

        #[derive(Deserialize)]
        struct StorageQuota {
            limit: Option<TextNumber>,
            usage: Option<TextNumber>,
        }
        let about: About = match self
            .get_json("about", &[("fields", "storageQuota(limit,usage)")])
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(about) => about,
        };
        return Ok(Quota {
            limit: about.storage_quota.limit.map(|limit| return limit.0),
            used: about.storage_quota.usage.map_or(0, |usage| return usage.0),
        });
    }

    async fn read_range(
        &self,
        file_id: &str,
        len: u64,
        offset: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let wanted = match len.checked_sub(1) {
            None => return Ok(Vec::new()),
            Some(wanted) => wanted,
        };
        let last = match offset.checked_add(wanted) {
            None => return Err(RemoteError::permanent("byte range out of the file")),
            Some(last) => last,
        };
        let range = format!("bytes={offset}-{last}");
        let url = match self.api_url(&format!("files/{file_id}")) {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        let response = self
            .send_with(
                |request| return request.header(header::RANGE, range.as_str()),
                Method::GET,
                &[("alt", "media")],
                url,
            )
            .await;
        let mut response = match response {
            // Past the end of the file.
            Err(DriveError::Api(failure)) if failure.status == 416 => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
            Ok(response) => response,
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
        loop {
            let received = match self.observe(response.chunk().await.map_err(DriveError::from)) {
                Err(error) => return Err(error.into()),
                Ok(received) => received,
            };
            let chunk = match received {
                None => return Ok(data),
                Some(chunk) => chunk,
            };
            let room = limit.saturating_sub(data.len());
            data.extend_from_slice(chunk.get(..room).unwrap_or(&chunk));
            if data.len() == limit {
                return Ok(data);
            }
        }
    }

    async fn root_id(&self) -> Result<String, RemoteError> {
        #[derive(Deserialize)]
        struct Root {
            id: String,
        }
        let root: Root = match self.get_json("files/root", &[("fields", "id")]).await {
            Err(error) => return Err(error.into()),
            Ok(root) => root,
        };
        return Ok(root.id);
    }

    async fn start_page_token(&self) -> Result<String, RemoteError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Start {
            start_page_token: String,
        }
        let start: Start = match self.get_json("changes/startPageToken", &[]).await {
            Err(error) => return Err(error.into()),
            Ok(start) => start,
        };
        return Ok(start.start_page_token);
    }

    async fn trash(&self, file_id: &str) -> Result<(), RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let url = match self.api_url(&format!("files/{file_id}")) {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        match self
            .send(
                Some(&serde_json::json!({ "trashed": true })),
                Method::PATCH,
                &[("fields", "id")],
                url,
            )
            .await
        {
            Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(_) => return Ok(()),
        }
    }

    async fn update_metadata(
        &self,
        file_id: &str,
        move_from_to: Option<(&str, &str)>,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let mut query = vec![("fields", ITEM_FIELDS)];
        match move_from_to {
            None => {}
            Some((from, to)) => {
                query.push(("removeParents", from));
                query.push(("addParents", to));
            }
        }
        let url = match self.api_url(&format!("files/{file_id}")) {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        let response = match self
            .send(
                Some(&serde_json::json!({ "name": name })),
                Method::PATCH,
                &query,
                url,
            )
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(response) => response,
        };
        return read_item(response).await;
    }

    async fn upload_content(
        &self,
        file_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        match check_file_id(file_id) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let base = match self.upload_base() {
            Err(error) => return Err(error.into()),
            Ok(base) => base,
        };
        let url = match base
            .join(&format!("files/{file_id}"))
            .map_err(DriveError::from)
        {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        return upload(self, &serde_json::json!({}), Method::PATCH, source, url).await;
    }

    async fn upload_new(
        &self,
        name: &str,
        parent_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({ "name": name, "parents": [parent_id] });
        let base = match self.upload_base() {
            Err(error) => return Err(error.into()),
            Ok(base) => base,
        };
        let url = match base.join("files").map_err(DriveError::from) {
            Err(error) => return Err(error.into()),
            Ok(url) => url,
        };
        return upload(self, &metadata, Method::POST, source, url).await;
    }
}

impl From<DriveError> for RemoteError {
    fn from(error: DriveError) -> Self {
        let transient = match &error {
            DriveError::Ambiguous(_)
            | DriveError::Credentials(_)
            | DriveError::NotFound(_)
            | DriveError::NotLoggedIn
            | DriveError::NotTrashed(_)
            | DriveError::OAuth(_)
            | DriveError::Url(_) => false,
            DriveError::Api(failure) => failure.retryable,
            DriveError::Http(failure) => {
                failure.is_timeout()
                    || failure.is_connect()
                    || failure.is_request()
                    || failure.is_body()
            }
            DriveError::Io(_) | DriveError::NotYetAvailable(_) => true,
        };
        return Self {
            message: error.to_string(),
            no_answer: error.reach() == Some(Reach::NoAnswer),
            transient,
        };
    }
}

impl From<ApiItem> for RemoteItem {
    fn from(api: ApiItem) -> Self {
        return Self {
            created: parse_time(api.created_time.as_deref()),
            id: api.id,
            md5: api.md5_checksum,
            mime_type: api.mime_type,
            modified: parse_time(api.modified_time.as_deref()),
            name: api.name,
            parents: api.parents,
            shortcut_target: api
                .shortcut_details
                .and_then(|shortcut| return shortcut.target_id),
            size: api.size.map(|size| return size.0),
            trashed: api.trashed,
            version: api
                .version
                .and_then(|version| return i64::try_from(version.0).ok()),
        };
    }
}

/// Drive IDs are letters, digits, `-` and `_`: safe in a URL path.
pub(crate) fn is_drive_id(file_id: &str) -> bool {
    return !file_id.is_empty()
        && file_id
            .bytes()
            .all(|byte| return byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
}

fn check_file_id(file_id: &str) -> Result<(), RemoteError> {
    if !is_drive_id(file_id) {
        return Err(RemoteError::permanent(format!(
            "unexpected Drive file ID {file_id:?}"
        )));
    }
    return Ok(());
}

/// Parses Drive's RFC 3339 timestamps (`2026-11-30T14:05:09.123Z`).
fn parse_time(value: Option<&str>) -> SystemTime {
    return value
        .and_then(|text| return text.parse::<jiff::Timestamp>().ok())
        .and_then(|timestamp| return SystemTime::try_from(timestamp).ok())
        .unwrap_or(UNIX_EPOCH);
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
        Err(error) => {
            tracing::warn!(
                file_id,
                "a change from Drive cannot be read, left out: {error}"
            );
            return None;
        }
        Ok(change) => return Some(change),
    }
}

/// The item in the JSON body of a successful answer.
async fn read_item(response: reqwest::Response) -> Result<RemoteItem, RemoteError> {
    let item: ApiItem = match response.json().await.map_err(DriveError::from) {
        Err(error) => return Err(error.into()),
        Ok(item) => item,
    };
    return Ok(item.into());
}

/// `time` as Drive's queries write it: RFC 3339 in UTC, with milliseconds.
fn rfc3339_millis(time: SystemTime) -> String {
    let timestamp = jiff::Timestamp::try_from(time).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    return format!("{timestamp:.3}");
}

/// Picks the cheapest upload: one multipart request for small files, a resumable session
/// otherwise.
async fn upload(
    client: &DriveClient,
    metadata: &serde_json::Value,
    method: Method,
    source: &Path,
    url: Url,
) -> Result<RemoteItem, RemoteError> {
    let io =
        |error: io::Error| return RemoteError::permanent(format!("{}: {error}", source.display()));
    let source_info = match fs::metadata(source).await.map_err(io) {
        Err(error) => return Err(error),
        Ok(source_info) => source_info,
    };
    let size = source_info.len();
    if size > MULTIPART_MAX {
        let item: ApiItem =
            match resumable::send(client, ITEM_FIELDS, metadata, method, source, url).await {
                Err(error) => return Err(error),
                Ok(item) => item,
            };
        return Ok(item.into());
    }
    let content = match fs::read(source).await.map_err(io) {
        Err(error) => return Err(error),
        Ok(content) => content,
    };
    let token = match auth::random_token() {
        Err(error) => return Err(error.into()),
        Ok(token) => token,
    };
    let boundary = format!("lokaldrive-{token}");
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
             --{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = match client
        .send_bytes(
            &body,
            &format!("multipart/related; boundary={boundary}"),
            method,
            &[("uploadType", "multipart"), ("fields", ITEM_FIELDS)],
            url,
        )
        .await
    {
        Err(error) => return Err(error.into()),
        Ok(response) => response,
    };
    return read_item(response).await;
}

#[cfg(test)]
mod tests {
    use std::fs;

    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::client;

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
        drive.read_range("big", 4, 10).await.unwrap_err();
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
        fs::write(
            &source,
            vec![b'x'; usize::try_from(MULTIPART_MAX).unwrap() + 1],
        )
        .unwrap();
        // The client adds the token itself to the request to the session: only to Google.
        drive.upload_new("a.txt", "p", &source).await.unwrap_err();
    }

    #[tokio::test]
    async fn classifies_errors() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/gone"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404_i32, "message": "File not found: gone."}
            })))
            .mount(&server)
            .await;
        let err = drive
            .download("gone", &mut |_: &[u8]| return Ok(()))
            .await
            .unwrap_err();
        assert!(!err.transient);
        assert!(err.message.contains("File not found"));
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
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7_u8; 100_000]))
            .mount(&server)
            .await;
        let mut received = Vec::new();
        drive
            .download("abc", &mut |chunk: &[u8]| {
                received.extend_from_slice(chunk);
                return Ok(());
            })
            .await
            .unwrap();
        assert_eq!(received.len(), 100_000);
        assert!(
            drive
                .download("../x", &mut |_: &[u8]| return Ok(()))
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
                "error": {"code": 404_i32, "message": "File not found"}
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
        let parsed = parse_time(Some("2026-11-30T14:05:09.123Z"));
        let since = parsed.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(since.as_secs(), 1_796_047_509); // date -u -d 2026-11-30T14:05:09Z +%s
        assert_eq!(since.subsec_millis(), 123);
        assert_eq!(parse_time(Some("garbage")), UNIX_EPOCH);
        assert_eq!(parse_time(None), UNIX_EPOCH);
        // The format of the queries, as humantime wrote it: always 3 decimals, `Z`.
        assert_eq!(rfc3339_millis(parsed), "2026-11-30T14:05:09.123Z");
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
        fs::write(&source, b"tiny content").unwrap();
        let item = drive.upload_new("s.txt", "p", &source).await.unwrap();
        assert_eq!(item.id, "small");
        let requests = server.received_requests().await.unwrap();
        let upload = requests
            .iter()
            .find(|row| return row.url.path() == "/upload/drive/v3/files")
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
                "error": {"code": 404_i32, "message": "File not found"}
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("b");
        fs::write(
            &source,
            vec![0_u8; usize::try_from(MULTIPART_MAX).unwrap() + 1],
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
        fs::write(&source, &big).unwrap();
        let item = drive.upload_new("a.txt", "p", &source).await.unwrap();
        assert_eq!(item.id, "new");
        assert_eq!(item.size, Some(5));
    }
}
