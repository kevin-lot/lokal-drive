//! [`RemoteDrive`] implementation over the Drive v3 REST API.

use std::io;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use lokaldrive_core::api::ChangesPage;
use lokaldrive_core::api::FolderMove;
use lokaldrive_core::api::Quota;
use lokaldrive_core::api::RemoteCause;
use lokaldrive_core::api::RemoteChange;
use lokaldrive_core::api::RemoteDrive;
use lokaldrive_core::api::RemoteError;
use lokaldrive_core::api::RemoteItem;
use lokaldrive_core::api::Sink;
use lokaldrive_core::connectivity::Connectivity;
use lokaldrive_core::values::DriveName;
use lokaldrive_core::values::DriveVersion;
use lokaldrive_core::values::FileId;
use lokaldrive_core::values::InvalidValue;
use lokaldrive_core::values::Md5Sum;
use lokaldrive_core::values::MimeType;
use lokaldrive_core::values::PageToken;
use lokaldrive_exit::OrError as _;
use reqwest::Method;
use reqwest::header;
use serde::Deserialize;
use tokio::fs;
use url::Url;

use crate::DriveError;
use crate::Reach;
use crate::auth;
use crate::files::DriveClient;
use crate::files::DriveId;
use crate::files::TextNumber;
use crate::listing;
use crate::listing::Page;
use crate::listing::Window;
use crate::next_page;
use crate::or_left_out;
use crate::param;
use crate::resumable;

/// Fields the sync engine needs for every item.
const ITEM_FIELDS: &str = "id,name,mimeType,parents,size,modifiedTime,createdTime,md5Checksum,\
                           version,trashed,shortcutDetails(targetId)";

/// Listing requests in flight when listing the whole Drive.
const LISTING_PARALLEL: usize = 8;

/// Files up to this size are sent in one multipart request; larger ones use a resumable
/// session that streams them from disk.
const MULTIPART_MAX: u64 = 5 << 20;

/// The IDs asked at once for the items to create.
const NEW_IDS: &str = "100";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiChange {
    change_type: Option<String>,
    file: Option<ApiItem>,
    file_id: Option<DriveId>,
    #[serde(default)]
    removed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiItem {
    created_time: Option<String>,
    id: DriveId,
    md5_checksum: Option<String>,
    mime_type: String,
    modified_time: Option<String>,
    name: String,
    #[serde(default)]
    parents: Vec<DriveId>,
    shortcut_details: Option<ShortcutDetails>,
    size: Option<TextNumber>,
    #[serde(default)]
    trashed: bool,
    /// Drive encodes int64 values as strings.
    version: Option<TextNumber>,
}

/// The answer to a move to the trash.
#[derive(Debug, Deserialize)]
struct Trashed {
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
struct IdList {
    ids: Vec<DriveId>,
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
    target_id: Option<DriveId>,
}

impl RemoteDrive for DriveClient {
    async fn changes(
        &self,
        page_token: &PageToken,
    ) -> Result<ChangesPage, RemoteError> {
        let fields = format!("nextPageToken,newStartPageToken,changes(changeType,removed,fileId,file({ITEM_FIELDS}))");
        let list: ChangeList = self
            .get_json(
                "changes",
                &[
                    param("pageToken", page_token.as_str()),
                    param("pageSize", "1000"),
                    param("includeRemoved", "true"),
                    param("restrictToMyDrive", "true"),
                    param("spaces", "drive"),
                    param("fields", fields.as_str()),
                ],
            )
            .await
            .or_error()?;
        let changes = list
            .changes
            .into_iter()
            .filter_map(read_change)
            // Shared drive changes are out of scope.
            .filter(|change| {
                return change.change_type.as_deref().is_none_or(|kind| return kind == "file");
            })
            .filter_map(remote_change)
            .collect();
        return Ok(ChangesPage {
            changes,
            new_start_page_token: next_page(list.new_start_page_token.as_deref()).or_error()?,
            next_page_token: next_page(list.next_page_token.as_deref()).or_error()?,
        });
    }

    fn connectivity(&self) -> &Connectivity {
        return self.network();
    }

    async fn create_folder(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
    ) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({
            "id": file_id.as_str(), "name": name.as_str(), "mimeType": MimeType::FOLDER.as_str(),
            "parents": [parent_id.as_str()]
        });
        let url = self.api_url("files").or_error()?;
        let response = self
            .send(
                Some(&metadata),
                Method::POST,
                &[param("fields", ITEM_FIELDS)],
                url,
            )
            .await
            .or_error()?;
        return read_item(response).await;
    }

    async fn download(
        &self,
        file_id: &FileId,
        sink: Sink<'_>,
    ) -> Result<(), RemoteError> {
        let mut response = self
            .get(
                &format!("files/{file_id}"),
                &[param("alt", "media")],
            )
            .await
            .or_error()?;
        loop {
            let received = self
                .observe(response.chunk().await.map_err(DriveError::from))
                .or_error()?;
            let chunk = match received {
                None => return Ok(()),
                Some(chunk) => chunk,
            };
            sink(&chunk)
                .map_err(|error| return RemoteError::permanent(format!("cache write: {error}")))
                .or_error()?;
        }
    }

    async fn get_item(
        &self,
        file_id: &FileId,
    ) -> Result<Option<RemoteItem>, RemoteError> {
        match self
            .get_json::<ApiItem>(
                &format!("files/{file_id}"),
                &[param("fields", ITEM_FIELDS)],
            )
            .await
        {
            Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(item) => return Ok(Some(item.try_into().or_error()?)),
        }
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let fields = format!("nextPageToken,files({ITEM_FIELDS})");
        let listed = listing::list_parallel(
            |window| {
                let fields = fields.clone();
                return async move {
                    let filter = window_filter(&window);
                    let mut query = vec![
                        param("q", filter.as_str()),
                        param("fields", fields.as_str()),
                        param("pageSize", "1000"),
                        param("orderBy", "modifiedTime"),
                        param("spaces", "drive"),
                        param("corpora", "user"),
                    ];
                    match &window.page_token {
                        None => {}
                        Some(token) => {
                            query.push(param("pageToken", token.as_str()));
                        }
                    }
                    let page: ItemList = self.get_json("files", &query).await.or_error()?;
                    return Ok::<_, RemoteError>(Page {
                        items: page
                            .files
                            .into_iter()
                            .filter_map(|file| return or_left_out(file.try_into()))
                            .collect(),
                        next_page_token: next_page(page.next_page_token.as_deref()).or_error()?,
                    });
                };
            },
            SystemTime::now(),
            LISTING_PARALLEL,
        )
        .await
        .or_error()?;
        tracing::info!(count = listed.len(), "My Drive listed");
        return Ok(listed);
    }

    async fn new_id(&self) -> Result<FileId, RemoteError> {
        // Locked during the request: the uploads that start together share one batch.
        let mut ids = self.new_ids().lock().await;
        if ids.is_empty() {
            let query = [
                param("count", NEW_IDS),
                param("space", "drive"),
                param("type", "files"),
            ];
            let list: IdList = self.get_json("files/generateIds", &query).await.or_error()?;
            *ids = list
                .ids
                .iter()
                .map(DriveId::check)
                .collect::<Result<_, _>>()
                .or_error()?;
        }
        let id = ids
            .pop()
            .ok_or_else(|| return RemoteError::transient("Drive gave no ID for a new item"))
            .or_error()?;
        drop(ids);
        return Ok(id);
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
        let about: About = self
            .get_json(
                "about",
                &[param(
                    "fields",
                    "storageQuota(limit,usage)",
                )],
            )
            .await
            .or_error()?;
        return Ok(Quota {
            limit: about.storage_quota.limit.map(|limit| return limit.0),
            used: about.storage_quota.usage.map_or(0, |usage| return usage.0),
        });
    }

    async fn read_range(
        &self,
        file_id: &FileId,
        len: u64,
        offset: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        let wanted = match len.checked_sub(1) {
            None => return Ok(Vec::new()),
            Some(wanted) => wanted,
        };
        let last = match offset.checked_add(wanted) {
            None => {
                return Err(RemoteError::permanent(
                    "byte range out of the file",
                ));
            }
            Some(last) => last,
        };
        let range = format!("bytes={offset}-{last}");
        let url = self.api_url(&format!("files/{file_id}")).or_error()?;
        let response = self
            .send_with(
                |request| return request.header(header::RANGE, range.as_str()),
                Method::GET,
                &[param("alt", "media")],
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
            let received = self
                .observe(response.chunk().await.map_err(DriveError::from))
                .or_error()?;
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

    async fn root_id(&self) -> Result<FileId, RemoteError> {
        #[derive(Deserialize)]
        struct Root {
            id: DriveId,
        }
        let root: Root = self.get_json("files/root", &[param("fields", "id")]).await.or_error()?;
        return root.id.check().map_err(Into::into);
    }

    async fn start_page_token(&self) -> Result<PageToken, RemoteError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Start {
            start_page_token: String,
        }
        let start: Start = self.get_json("changes/startPageToken", &[]).await.or_error()?;
        return PageToken::new(&start.start_page_token).map_err(Into::into);
    }

    async fn trash(
        &self,
        file_id: &FileId,
    ) -> Result<Option<DriveVersion>, RemoteError> {
        let url = self.api_url(&format!("files/{file_id}")).or_error()?;
        let response = match self
            .send(
                Some(&serde_json::json!({ "trashed": true })),
                Method::PATCH,
                &[param("fields", "version")],
                url,
            )
            .await
        {
            Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(response) => response,
        };
        let trashed: Trashed = response.json().await.map_err(DriveError::from).or_error()?;
        return Ok(drive_version(trashed.version));
    }

    async fn update_metadata(
        &self,
        file_id: &FileId,
        moving: Option<FolderMove<'_>>,
        name: &DriveName,
    ) -> Result<RemoteItem, RemoteError> {
        let mut query = vec![param("fields", ITEM_FIELDS)];
        match moving {
            None => {}
            Some(FolderMove { from, to }) => {
                query.extend(from.map(|folder| return param("removeParents", folder.as_str())));
                query.push(param("addParents", to.as_str()));
            }
        }
        let url = self.api_url(&format!("files/{file_id}")).or_error()?;
        let response = self
            .send(
                Some(&serde_json::json!({ "name": name.as_str() })),
                Method::PATCH,
                &query,
                url,
            )
            .await
            .or_error()?;
        return read_item(response).await;
    }

    async fn upload_content(
        &self,
        file_id: &FileId,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        let base = self.upload_base().or_error()?;
        let url = base
            .join(&format!("files/{file_id}"))
            .map_err(DriveError::from)
            .or_error()?;
        return upload(
            self,
            &serde_json::json!({}),
            Method::PATCH,
            source,
            url,
        )
        .await;
    }

    async fn upload_new(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        let metadata = serde_json::json!({
            "id": file_id.as_str(), "name": name.as_str(), "parents": [parent_id.as_str()]
        });
        let base = self.upload_base().or_error()?;
        let url = base.join("files").map_err(DriveError::from).or_error()?;
        return upload(
            self,
            &metadata,
            Method::POST,
            source,
            url,
        )
        .await;
    }
}

impl From<DriveError> for RemoteError {
    fn from(error: DriveError) -> Self {
        let transient = match &error {
            DriveError::Ambiguous(_)
            | DriveError::Credentials(_)
            | DriveError::InvalidValue(_)
            | DriveError::LoginRefused(_)
            | DriveError::NotFound(_)
            | DriveError::NotLoggedIn
            | DriveError::NotTrashed(_)
            | DriveError::OAuth(_)
            | DriveError::Url(_) => false,
            DriveError::Api(failure) => failure.is_retryable(),
            DriveError::Http(failure) => {
                failure.is_timeout() || failure.is_connect() || failure.is_request() || failure.is_body()
            }
            DriveError::Io(_) | DriveError::NotYetAvailable(_) => true,
        };
        return Self {
            cause: cause(&error),
            message: error.to_string(),
            no_answer: error.reach() == Some(Reach::NoAnswer),
            transient,
        };
    }
}

impl TryFrom<ApiItem> for RemoteItem {
    type Error = InvalidValue;

    fn try_from(api: ApiItem) -> Result<Self, InvalidValue> {
        return Ok(Self {
            created: parse_time(api.created_time.as_deref()),
            id: api.id.check().or_error()?,
            md5: api
                .md5_checksum
                .map(|sum| return Md5Sum::new(&sum))
                .transpose()
                .or_error()?,
            mime_type: MimeType::new(api.mime_type),
            modified: parse_time(api.modified_time.as_deref()),
            name: DriveName::new(api.name),
            parents: api
                .parents
                .iter()
                .map(DriveId::check)
                .collect::<Result<_, _>>()
                .or_error()?,
            shortcut_target: api
                .shortcut_details
                .and_then(|shortcut| return shortcut.target_id)
                .map(|id| return id.check())
                .transpose()
                .or_error()?,
            size: api.size.map(|size| return size.0),
            trashed: api.trashed,
            version: drive_version(api.version),
        });
    }
}

fn cause(error: &DriveError) -> RemoteCause {
    match error {
        DriveError::Api(failure) => return failure.cause,
        DriveError::Credentials(_) | DriveError::NotLoggedIn | DriveError::OAuth(_) => return RemoteCause::LoginFailed,
        DriveError::Http(_) if error.local_read().is_some() => return RemoteCause::LocalFile,
        DriveError::Ambiguous(_)
        | DriveError::Http(_)
        | DriveError::NotFound(_)
        | DriveError::NotTrashed(_)
        | DriveError::Url(_) => return RemoteCause::Other,
        DriveError::InvalidValue(_) => return RemoteCause::InvalidValue,
        DriveError::Io(_) => return RemoteCause::LocalFile,
        DriveError::LoginRefused(_) => return RemoteCause::LoginRefused,
        DriveError::NotYetAvailable(_) => return RemoteCause::LoginNotReady,
    }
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

fn drive_version(number: Option<TextNumber>) -> Option<DriveVersion> {
    return number
        .and_then(|version| return i64::try_from(version.0).ok())
        .map(DriveVersion::new);
}

/// The item in the JSON body of a successful answer.
async fn read_item(response: reqwest::Response) -> Result<RemoteItem, RemoteError> {
    let item: ApiItem = response.json().await.map_err(DriveError::from).or_error()?;
    return item.try_into().map_err(Into::into);
}

/// The change for the engine, or `None`, with a warning, when it has a value that is not correct.
fn remote_change(change: ApiChange) -> Option<RemoteChange> {
    match (
        change.removed,
        change.file,
        change.file_id,
    ) {
        (false, Some(file), _) => {
            return or_left_out(file.try_into()).map(RemoteChange::Changed);
        }
        (_, _, Some(id)) => {
            return or_left_out(id.check()).map(|file_id| return RemoteChange::Removed { file_id });
        }
        _ => return None,
    }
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
    let io = |error: io::Error| return RemoteError::permanent(format!("{}: {error}", source.display()));
    let source_info = fs::metadata(source).await.map_err(io).or_error()?;
    let size = source_info.len();
    if size > MULTIPART_MAX {
        let item: ApiItem = resumable::send(
            client,
            ITEM_FIELDS,
            metadata,
            method,
            source,
            url,
        )
        .await
        .or_error()?;
        return item.try_into().map_err(Into::into);
    }
    let content = fs::read(source).await.map_err(io).or_error()?;
    let token = auth::random_token().or_error()?;
    let boundary = format!("lokaldrive-{token}");
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
             --{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = client
        .send_bytes(
            &body,
            &format!("multipart/related; boundary={boundary}"),
            method,
            &[
                param("uploadType", "multipart"),
                param("fields", ITEM_FIELDS),
            ],
            url,
        )
        .await
        .or_error()?;
    return read_item(response).await;
}

/// The items of `window` in the search language of Drive.
fn window_filter(window: &Window) -> String {
    let from = window.from.map(|from| {
        return format!(
            " and modifiedTime >= '{}'",
            rfc3339_millis(from)
        );
    });
    let to = window.to.map(|to| {
        return format!(
            " and modifiedTime < '{}'",
            rfc3339_millis(to)
        );
    });
    return format!(
        "trashed = false{}{}",
        from.unwrap_or_default(),
        to.unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lokaldrive_core::testing::file_id;
    use lokaldrive_core::testing::md5_sum;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;

    use super::*;
    use crate::testing::client;

    #[tokio::test]
    async fn a_change_that_cannot_be_read_does_not_stop_the_page() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/changes"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "changes": [
                        {"changeType": "file", "removed": false, "fileId": "bad",
                         "file": {"id": "bad", "name": "b", "mimeType": "text/plain",
                                  "size": "not a number"}},
                        {"changeType": "file", "removed": false, "fileId": "good",
                         "file": {"id": "good", "name": "g", "mimeType": "text/plain", "size": "3"}}
                    ],
                    "newStartPageToken": "43"
                })),
            )
            .mount(&server)
            .await;
        // The poll would get the same page again: the other changes of the page must come.
        let page = drive.changes(&PageToken::at(42_u8)).await.unwrap();
        assert_eq!(page.changes.len(), 1);
        assert!(matches!(&page.changes[0], RemoteChange::Changed(i) if i.id.as_str() == "good"));
        assert_eq!(
            page.new_start_page_token,
            Some(PageToken::at(43_u8))
        );
    }

    #[tokio::test]
    async fn a_range_answered_with_the_whole_file_is_not_served() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        // The Range header ignored: 200 and the whole file, from its first byte.
        Mock::given(path("/drive/v3/files/big"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"0123456789abcdefghij".to_vec()))
            .mount(&server)
            .await;
        // Not the bytes at offset 10: an error, so that the reader waits for the download.
        drive.read_range(&file_id("big"), 4, 10).await.unwrap_err();
        // From the start, the whole file holds the range: only its first bytes.
        assert_eq!(
            drive.read_range(&file_id("big"), 4, 0).await.unwrap(),
            b"0123"
        );
    }

    #[tokio::test]
    async fn a_second_creation_with_the_same_id_tells_that_the_item_exists() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        let conflict = ResponseTemplate::new(409).set_body_json(serde_json::json!({
            "error": {"code": 409_i32, "message": "A file already exists with the provided ID."}
        }));
        for address in [
            "/drive/v3/files",
            "/upload/drive/v3/files",
        ] {
            Mock::given(method("POST"))
                .and(path(address))
                .respond_with(conflict.clone())
                .expect(1..)
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small");
        fs::write(&small, b"x").unwrap();
        let big = dir.path().join("big");
        let len = usize::try_from(MULTIPART_MAX).unwrap() + 1;
        fs::write(&big, vec![b'x'; len]).unwrap();
        let folder = drive
            .create_folder(
                &file_id("i"),
                &DriveName::new("n"),
                &file_id("p"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            folder.cause,
            RemoteCause::AlreadyExists,
            "{folder}"
        );
        for source in [&small, &big] {
            let file = drive
                .upload_new(
                    &file_id("i"),
                    &DriveName::new("n"),
                    &file_id("p"),
                    source,
                )
                .await
                .unwrap_err();
            assert_eq!(
                file.cause,
                RemoteCause::AlreadyExists,
                "{file}"
            );
        }
    }

    #[tokio::test]
    async fn an_item_with_an_invalid_id_does_not_stop_the_others() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        let file = |id: &str| {
            return serde_json::json!({ "id": id, "name": "a", "mimeType": "text/plain" });
        };
        Mock::given(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [file("../about"), file("good")]
                })),
            )
            .mount(&server)
            .await;
        Mock::given(path("/drive/v3/changes"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "changes": [
                        { "fileId": "../about", "file": file("../about") },
                        { "fileId": "../about", "removed": true },
                        { "fileId": "good", "removed": true }
                    ],
                    "newStartPageToken": "43"
                })),
            )
            .mount(&server)
            .await;
        let listed = drive.list_all().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, file_id("good"));
        let removed = RemoteChange::Removed {
            file_id: file_id("good"),
        };
        assert_eq!(
            drive.changes(&PageToken::at(42_u8)).await.unwrap().changes,
            [removed]
        );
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
        drive
            .upload_new(
                &file_id("new"),
                &DriveName::new("a.txt"),
                &file_id("p"),
                &source,
            )
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn classifies_errors() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/gone"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "error": {"code": 404_i32, "message": "File not found: gone."}
                })),
            )
            .mount(&server)
            .await;
        let err = drive
            .download(&file_id("gone"), &mut |_: &[u8]| {
                return Ok(());
            })
            .await
            .unwrap_err();
        assert!(!err.transient);
        assert!(err.message.contains("File not found"));
    }

    #[test]
    fn converts_items() {
        let api: ApiItem = serde_json::from_value(serde_json::json!({
            "id": "1", "name": "a.pdf", "mimeType": "application/pdf", "parents": ["p"],
            "size": "42", "version": "17", "md5Checksum": "900150983cd24fb0d6963f7d28e17f72",
            "createdTime": "2026-01-01T00:00:00Z", "modifiedTime": "2026-01-02T00:00:00Z"
        }))
        .unwrap();
        let item = RemoteItem::try_from(api).unwrap();
        assert_eq!(item.size, Some(42));
        assert_eq!(
            item.version,
            Some(DriveVersion::new(17))
        );
        assert_eq!(item.md5, Some(md5_sum(b"abc")));
        assert_eq!(item.parents, [file_id("p")]);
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
            .download(
                &file_id("abc"),
                &mut |chunk: &[u8]| {
                    received.extend_from_slice(chunk);
                    return Ok(());
                },
            )
            .await
            .unwrap();
        assert_eq!(received.len(), 100_000);
    }

    #[tokio::test]
    async fn get_item_and_quota() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/missing"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "error": {"code": 404_i32, "message": "File not found"}
                })),
            )
            .mount(&server)
            .await;
        Mock::given(path("/drive/v3/about"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "storageQuota": {"limit": "16106127360", "usage": "1024"}
                })),
            )
            .mount(&server)
            .await;
        assert_eq!(
            drive.get_item(&file_id("missing")).await.unwrap(),
            None
        );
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
                "trashed = false and modifiedTime ",
            ))
            .and(query_param("orderBy", "modifiedTime"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [{"id": "1", "name": "a", "mimeType": "text/plain", "parents": ["r"],
                               "modifiedTime": "2026-01-01T00:00:00Z"}]
                })),
            )
            .mount(&server)
            .await;
        let items = drive.list_all().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id.as_str(), "1");
        let requests = server.received_requests().await.unwrap();
        assert!(requests.len() >= LISTING_PARALLEL);
        let has_filter = |start: &str, limits: usize| {
            return requests.iter().any(|request| {
                return request.url.query_pairs().any(|(key, value)| {
                    return key == "q" && value.starts_with(start) && value.matches("modifiedTime").count() == limits;
                });
            });
        };
        assert!(has_filter(
            "trashed = false and modifiedTime < '",
            1
        ));
        assert!(has_filter(
            "trashed = false and modifiedTime >= '",
            1
        ));
        assert!(has_filter(
            "trashed = false and modifiedTime >= '",
            2
        ));
    }

    #[tokio::test]
    async fn maps_changes_and_skips_shared_drives() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/changes"))
            .and(query_param("pageToken", "42"))
            .and(query_param("restrictToMyDrive", "true"))
            .and(query_param("includeRemoved", "true"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "changes": [
                        {"changeType": "file", "removed": false, "fileId": "1",
                         "file": {"id": "1", "name": "a", "mimeType": "text/plain", "trashed": true}},
                        {"changeType": "file", "removed": true, "fileId": "2"},
                        {"changeType": "drive", "driveId": "shared"}
                    ],
                    "newStartPageToken": "43"
                })),
            )
            .mount(&server)
            .await;
        let page = drive.changes(&PageToken::at(42_u8)).await.unwrap();
        assert_eq!(
            page.new_start_page_token,
            Some(PageToken::at(43_u8))
        );
        assert_eq!(page.changes.len(), 2);
        assert!(matches!(&page.changes[0], RemoteChange::Changed(i) if i.trashed));
        assert!(matches!(&page.changes[1], RemoteChange::Removed { file_id } if file_id.as_str() == "2"));
    }

    #[tokio::test]
    async fn one_request_gives_the_ids_of_many_new_items() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files/generateIds"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ids": ["one", "two"], "kind": "drive#generatedIds", "space": "drive"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (first, second) = futures_util::join!(drive.new_id(), drive.new_id());
        let mut ids = [first.unwrap(), second.unwrap()];
        ids.sort();
        assert_eq!(ids, ["one", "two"].map(file_id));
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
        assert_eq!(
            rfc3339_millis(parsed),
            "2026-11-30T14:05:09.123Z"
        );
        assert_eq!(
            rfc3339_millis(UNIX_EPOCH),
            "1970-01-01T00:00:00.000Z"
        );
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
            drive.read_range(&file_id("big"), 10, 1000).await.unwrap(),
            b"0123456789"
        );
        assert_eq!(
            drive.read_range(&file_id("big"), 0, 5).await.unwrap(),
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
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "small", "name": "s.txt", "mimeType": "text/plain"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("s.txt");
        fs::write(&source, b"tiny content").unwrap();
        let item = drive
            .upload_new(
                &file_id("small"),
                &DriveName::new("s.txt"),
                &file_id("p"),
                &source,
            )
            .await
            .unwrap();
        assert_eq!(item.id.as_str(), "small");
        let requests = server.received_requests().await.unwrap();
        let upload = requests
            .iter()
            .find(|row| return row.url.path() == "/upload/drive/v3/files")
            .unwrap();
        let body = String::from_utf8_lossy(&upload.body);
        assert!(
            body.contains(r#"{"id":"small","name":"s.txt","parents":["p"]}"#),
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
            .and(query_param(
                "removeParents",
                "old-parent",
            ))
            .and(body_json(
                serde_json::json!({ "name": "b.txt" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(item.clone()))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f"))
            .and(body_json(
                serde_json::json!({ "trashed": true }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": "9"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/gone"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "error": {"code": 404_i32, "message": "File not found"}
                })),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("b");
        fs::write(
            &source,
            vec![0_u8; usize::try_from(MULTIPART_MAX).unwrap() + 1],
        )
        .unwrap();
        let uploaded = drive.upload_content(&file_id("f"), &source).await.unwrap();
        assert_eq!(uploaded.id.as_str(), "f");
        let moved = drive
            .update_metadata(
                &file_id("f"),
                Some(FolderMove {
                    from: Some(&file_id("old-parent")),
                    to: &file_id("new-parent"),
                }),
                &DriveName::new("b.txt"),
            )
            .await
            .unwrap();
        assert_eq!(moved.name, DriveName::new("b.txt"));
        assert_eq!(
            drive.trash(&file_id("f")).await.unwrap(),
            Some(DriveVersion::new(9))
        );
        assert_eq!(
            drive.trash(&file_id("gone")).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn uploads_new_files_through_a_resumable_session() {
        use wiremock::matchers::body_bytes;
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        let drive = client(&server).await;
        let session = format!("{}/session/1", server.uri());
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "resumable"))
            .and(body_json(
                serde_json::json!({ "id": "new", "name": "a.txt", "parents": ["p"] }),
            ))
            .respond_with(ResponseTemplate::new(200).insert_header("Location", session.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(body_bytes(vec![
                b'x';
                usize::try_from(
                    MULTIPART_MAX
                )
                .unwrap()
                    + 1
            ]))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "new", "name": "a.txt", "mimeType": "text/plain", "parents": ["p"],
                    "size": "5", "md5Checksum": "5d41402abc4b2a76b9719d911017c592", "version": "1"
                })),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.txt");
        let big = vec![b'x'; usize::try_from(MULTIPART_MAX).unwrap() + 1];
        fs::write(&source, &big).unwrap();
        let item = drive
            .upload_new(
                &file_id("new"),
                &DriveName::new("a.txt"),
                &file_id("p"),
                &source,
            )
            .await
            .unwrap();
        assert_eq!(item.id.as_str(), "new");
        assert_eq!(item.size, Some(5));
    }
}
