//! The Drive trash, for the Trash tab of the window: list, restore, delete for ever, empty.
//! Only the items trashed themselves are listed: the content of a folder goes and comes with it.

use std::cmp::Reverse;

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::files::{DriveClient, FOLDER_MIME, TextNumber};
use crate::{DriveError, Result, remote};

/// An item in the Drive trash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashedItem {
    pub folder: bool,
    pub id: String,
    /// RFC 3339. The trashing time itself is only known in shared drives.
    pub modified_time: Option<String>,
    pub name: String,
    /// Only the owner can delete an item for good.
    pub owned: bool,
    pub size: Option<u64>,
    /// RFC 3339; `None` in My Drive (Drive gives it for shared drives only).
    pub trashed_time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    #[serde(default)]
    explicitly_trashed: bool,
    id: String,
    mime_type: String,
    modified_time: Option<String>,
    name: String,
    #[serde(default)]
    owned_by_me: bool,
    size: Option<TextNumber>,
    trashed_time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default)]
    files: Vec<Entry>,
    next_page_token: Option<String>,
}

/// Whether an item is in the trash (`delete_forever`).
#[derive(Deserialize)]
struct TrashState {
    #[serde(default)]
    trashed: bool,
}

/// Deletes an item of the trash for ever, without its 30 days. It cannot be undone.
/// It refuses an item outside the trash (`NotTrashed`): `files.delete` would skip the trash.
///
/// # Errors
/// Fails when a request fails, or when the item is not in the trash.
pub async fn delete_forever(client: &DriveClient, file_id: &str) -> Result<()> {
    match check_id(file_id) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    let state = client
        .get_json::<TrashState>(&format!("files/{file_id}"), &[("fields", "trashed")])
        .await;
    match state {
        Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(()),
        Err(error) => return Err(error),
        Ok(TrashState { trashed: false }) => {
            return Err(DriveError::NotTrashed(file_id.to_owned()));
        }
        Ok(TrashState { trashed: true }) => {}
    }
    let url = match client.api_url(&format!("files/{file_id}")) {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    match client.send(None, Method::DELETE, &[], url).await {
        Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => return Ok(()),
    }
}

/// Deletes everything in the trash for good. Irreversible.
///
/// # Errors
/// Fails when the request fails.
pub async fn empty(client: &DriveClient) -> Result<()> {
    let url = match client.api_url("files/trash") {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    return client.send(None, Method::DELETE, &[], url).await.map(drop);
}

/// The items trashed themselves, most recent first (by trashing time when Drive gives it,
/// else by modification time).
///
/// # Errors
/// Fails when a request fails.
pub async fn list(client: &DriveClient) -> Result<Vec<TrashedItem>> {
    let fields = "nextPageToken,files(id,name,mimeType,size,modifiedTime,trashedTime,\
                      ownedByMe,explicitlyTrashed)";
    let mut items = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut query = vec![
            ("q", "trashed = true"),
            ("fields", fields),
            ("pageSize", "1000"),
            ("spaces", "drive"),
        ];
        match page_token.as_deref() {
            None => {}
            Some(token) => {
                query.push(("pageToken", token));
            }
        }
        let page: Page = match client.get_json("files", &query).await {
            Err(error) => return Err(error),
            Ok(page) => page,
        };
        items.extend(
            page.files
                .into_iter()
                .filter(|file| return file.explicitly_trashed)
                .map(|file| {
                    return TrashedItem {
                        folder: file.mime_type == FOLDER_MIME,
                        id: file.id,
                        modified_time: file.modified_time,
                        name: file.name,
                        owned: file.owned_by_me,
                        size: file.size.map(|size| return size.0),
                        trashed_time: file.trashed_time,
                    };
                }),
        );
        page_token = page.next_page_token;
        if page_token.is_none() {
            break;
        }
    }
    // RFC 3339 times in UTC sort as text.
    let when = |i: &TrashedItem| {
        return i
            .trashed_time
            .clone()
            .or_else(|| return i.modified_time.clone());
    };
    items.sort_by_key(|i| return Reverse(when(i)));
    return Ok(items);
}

/// Takes an item out of the trash, back to its folder.
///
/// # Errors
/// Fails when the request fails, or when `file_id` is not an ID of Drive.
pub async fn restore(client: &DriveClient, file_id: &str) -> Result<()> {
    match check_id(file_id) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    let url = match client.api_url(&format!("files/{file_id}")) {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    return client
        .send(
            Some(&serde_json::json!({ "trashed": false })),
            Method::PATCH,
            &[("fields", "id")],
            url,
        )
        .await
        .map(drop);
}

/// Drive IDs only: the ID goes into a URL path.
fn check_id(file_id: &str) -> Result<()> {
    if !remote::is_drive_id(file_id) {
        return Err(DriveError::NotFound(file_id.to_owned()));
    }
    return Ok(());
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::client;

    #[tokio::test]
    async fn only_items_in_the_trash_are_deleted_for_good() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/kept"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"trashed": false})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let client = client(&server).await;
        // An item outside the trash: files.delete would erase it, skipping the trash.
        assert!(matches!(
            delete_forever(&client, "kept").await,
            Err(DriveError::NotTrashed(_))
        ));
        // Already gone: nothing to do.
        delete_forever(&client, "gone").await.unwrap();
    }

    #[tokio::test]
    async fn only_items_trashed_themselves_are_listed_newest_first() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "trashed = true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [
                    { "id": "old", "name": "old.txt", "mimeType": "text/plain", "size": "3",
                      "trashedTime": "2026-11-01T10:00:00.000Z", "ownedByMe": true,
                      "explicitlyTrashed": true },
                    { "id": "inside", "name": "a.txt", "mimeType": "text/plain",
                      "trashedTime": "2026-11-20T10:00:00.000Z", "explicitlyTrashed": false },
                    { "id": "dir", "name": "Projet", "mimeType": FOLDER_MIME,
                      "trashedTime": "2026-11-20T10:00:00.000Z", "ownedByMe": false,
                      "explicitlyTrashed": true },
                    { "id": "mine", "name": "b.txt", "mimeType": "text/plain",
                      "modifiedTime": "2026-11-10T10:00:00.000Z", "ownedByMe": true,
                      "explicitlyTrashed": true }
                ]
            })))
            .mount(&server)
            .await;
        let items = list(&client(&server).await).await.unwrap();
        let ids: Vec<_> = items.iter().map(|i| return i.id.as_str()).collect();
        // My Drive gives no trashing time: the modification time orders those items.
        assert_eq!(ids, ["dir", "mine", "old"]);
        assert!(items[0].folder && !items[0].owned);
        assert_eq!(items[2].size, Some(3));
    }

    #[tokio::test]
    async fn restoring_untrashes_and_deleting_is_a_delete() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/abc"))
            .and(body_json(serde_json::json!({ "trashed": false })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "abc"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/abc"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"trashed": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/abc"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/trash"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server).await;
        restore(&client, "abc").await.unwrap();
        delete_forever(&client, "abc").await.unwrap();
        empty(&client).await.unwrap();
        assert!(restore(&client, "../x").await.is_err(), "IDs only");
    }
}
