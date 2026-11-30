//! [`RemoteDrive`] implementation over the Drive v3 REST API.

use std::time::{SystemTime, UNIX_EPOCH};

use lokaldrive_core::remote::{
    ChangesPage, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};
use serde::Deserialize;

use crate::Error;
use crate::drive::{DriveClient, de_opt_u64};

/// Fields the sync engine needs for every item.
const ITEM_FIELDS: &str = "id,name,mimeType,parents,size,modifiedTime,createdTime,md5Checksum,\
                           version,trashed,shortcutDetails(targetId)";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiItem {
    id: String,
    name: String,
    mime_type: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    size: Option<u64>,
    modified_time: Option<String>,
    created_time: Option<String>,
    md5_checksum: Option<String>,
    /// Drive encodes int64 values as strings.
    #[serde(default, deserialize_with = "de_opt_u64")]
    version: Option<u64>,
    #[serde(default)]
    trashed: bool,
    shortcut_details: Option<ShortcutDetails>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortcutDetails {
    target_id: Option<String>,
}

impl From<ApiItem> for RemoteItem {
    fn from(api: ApiItem) -> Self {
        Self {
            id: api.id,
            name: api.name,
            mime_type: api.mime_type,
            parents: api.parents,
            size: api.size,
            modified: parse_time(api.modified_time.as_deref()),
            created: parse_time(api.created_time.as_deref()),
            md5: api.md5_checksum,
            version: api.version.and_then(|v| i64::try_from(v).ok()),
            trashed: api.trashed,
            shortcut_target: api.shortcut_details.and_then(|s| s.target_id),
        }
    }
}

/// Parses Drive's RFC 3339 timestamps (`2026-11-30T14:05:09.123Z`).
fn parse_time(value: Option<&str>) -> SystemTime {
    value
        .and_then(|v| humantime::parse_rfc3339(v).ok())
        .unwrap_or(UNIX_EPOCH)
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
struct ChangeList {
    #[serde(default)]
    changes: Vec<ApiChange>,
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiChange {
    change_type: Option<String>,
    #[serde(default)]
    removed: bool,
    file_id: Option<String>,
    file: Option<ApiItem>,
}

impl From<Error> for RemoteError {
    fn from(error: Error) -> Self {
        let transient = match &error {
            Error::Http(e) => e.is_timeout() || e.is_connect() || e.is_request() || e.is_body(),
            Error::Api { status, .. } => *status == 429 || *status >= 500,
            Error::Io(_) => true,
            _ => false,
        };
        Self {
            message: error.to_string(),
            transient,
        }
    }
}

fn check_file_id(file_id: &str) -> Result<(), RemoteError> {
    if !file_id.is_empty()
        && file_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(RemoteError::permanent(format!(
            "unexpected Drive file ID {file_id:?}"
        )))
    }
}

impl RemoteDrive for DriveClient {
    async fn root_id(&self) -> Result<String, RemoteError> {
        #[derive(Deserialize)]
        struct Root {
            id: String,
        }
        let root: Root = self.get_json("files/root", &[("fields", "id")]).await?;
        Ok(root.id)
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let fields = format!("nextPageToken,files({ITEM_FIELDS})");
        let mut items = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = vec![
                ("q", "trashed = false"),
                ("fields", fields.as_str()),
                ("pageSize", "1000"),
                ("spaces", "drive"),
                ("corpora", "user"),
            ];
            if let Some(token) = page_token.as_deref() {
                query.push(("pageToken", token));
            }
            let page: ItemList = self.get_json("files", &query).await?;
            items.extend(page.files.into_iter().map(RemoteItem::from));
            tracing::debug!(count = items.len(), "listing My Drive");
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => return Ok(items),
            }
        }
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
            // Shared drive changes are out of scope (PLAN.md §1).
            .filter(|c| c.change_type.as_deref().is_none_or(|t| t == "file"))
            .filter_map(|c| match (c.removed, c.file, c.file_id) {
                (false, Some(file), _) => Some(RemoteChange::Changed(file.into())),
                (_, _, Some(file_id)) => Some(RemoteChange::Removed { file_id }),
                _ => None,
            })
            .collect();
        Ok(ChangesPage {
            changes,
            next_page_token: list.next_page_token,
            new_start_page_token: list.new_start_page_token,
        })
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{ClientCredentials, OAuthEndpoints};
    use crate::credentials::StoredCredentials;
    use url::Url;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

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
            reqwest::Client::new(),
            StoredCredentials {
                client: ClientCredentials {
                    client_id: "id".into(),
                    client_secret: "cs".into(),
                },
                refresh_token: "rt".into(),
            },
            base.join("/drive/v3/").unwrap(),
            OAuthEndpoints {
                authorize: base.join("/auth").unwrap(),
                token: base.join("/token").unwrap(),
                revoke: base.join("/revoke").unwrap(),
            },
        )
    }

    #[test]
    fn parses_drive_timestamps() {
        let t = parse_time(Some("2026-11-30T14:05:09.123Z"));
        let since = t.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(since.as_secs(), 1_796_047_509); // date -u -d 2026-11-30T14:05:09Z +%s
        assert_eq!(since.subsec_millis(), 123);
        assert_eq!(parse_time(Some("garbage")), UNIX_EPOCH);
        assert_eq!(parse_time(None), UNIX_EPOCH);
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
    async fn lists_everything_with_pagination() {
        let server = MockServer::start().await;
        let drive = client(&server).await;
        Mock::given(path("/drive/v3/files"))
            .and(query_param("q", "trashed = false"))
            .and(query_param("pageToken", "p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [{"id": "2", "name": "b", "mimeType": "text/plain", "parents": ["r"]}]
            })))
            .mount(&server)
            .await;
        Mock::given(path("/drive/v3/files"))
            .and(query_param("q", "trashed = false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [{"id": "1", "name": "a", "mimeType": "text/plain", "parents": ["r"]}],
                "nextPageToken": "p2"
            })))
            .mount(&server)
            .await;
        let ids: Vec<_> = drive
            .list_all()
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["1", "2"]);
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
}
