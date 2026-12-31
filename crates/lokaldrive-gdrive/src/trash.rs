//! The Drive trash, for the Trash tab of the window: list, restore, delete for ever, empty.
//! Only the items trashed themselves are listed: the content of a folder goes and comes with it.

use std::cmp::Reverse;

use std::fmt::Display;

use lokaldrive_core::values::DriveName;
use lokaldrive_core::values::FileId;
use lokaldrive_core::values::InvalidValue;
use lokaldrive_core::values::MimeType;
use lokaldrive_core::values::PageToken;
use lokaldrive_exit::OrError as _;
use reqwest::Method;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;

use crate::DriveError;
use crate::files::DriveClient;
use crate::files::DriveId;
use crate::files::TextNumber;
use crate::next_page;
use crate::or_left_out;
use crate::param;

/// An item in the Drive trash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrashedItem {
    pub folder: bool,
    #[serde(serialize_with = "as_text")]
    pub id: FileId,
    /// RFC 3339. The trashing time itself is only known in shared drives.
    pub modified_time: Option<String>,
    #[serde(serialize_with = "as_text")]
    pub name: DriveName,
    /// Only the owner can delete an item for good.
    pub owned: bool,
    pub size: Option<u64>,
    /// RFC 3339; `None` in My Drive (Drive gives it for shared drives only).
    pub trashed_time: Option<String>,
}

impl TryFrom<Entry> for TrashedItem {
    type Error = InvalidValue;

    fn try_from(entry: Entry) -> Result<Self, InvalidValue> {
        return Ok(Self {
            folder: entry.mime_type == MimeType::FOLDER.as_str(),
            id: entry.id.check().or_error()?,
            modified_time: entry.modified_time,
            name: DriveName::new(entry.name),
            owned: entry.owned_by_me,
            size: entry.size.map(|size| return size.0),
            trashed_time: entry.trashed_time,
        });
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    #[serde(default)]
    explicitly_trashed: bool,
    id: DriveId,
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
pub async fn delete_forever(
    client: &DriveClient,
    file_id: &FileId,
) -> Result<(), DriveError> {
    let state = client
        .get_json::<TrashState>(
            &format!("files/{file_id}"),
            &[param("fields", "trashed")],
        )
        .await;
    match state {
        Err(DriveError::Api(failure)) if failure.status == 404 => return Ok(()),
        Err(error) => return Err(error),
        Ok(TrashState { trashed: false }) => {
            return Err(DriveError::NotTrashed(file_id.clone()));
        }
        Ok(TrashState { trashed: true }) => {}
    }
    let url = client.api_url(&format!("files/{file_id}")).or_error()?;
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
pub async fn empty(client: &DriveClient) -> Result<(), DriveError> {
    let url = client.api_url("files/trash").or_error()?;
    return client.send(None, Method::DELETE, &[], url).await.map(drop);
}

/// The items trashed themselves, most recent first (by trashing time when Drive gives it,
/// else by modification time).
///
/// # Errors
/// Fails when a request fails.
pub async fn list(client: &DriveClient) -> Result<Vec<TrashedItem>, DriveError> {
    let fields = "nextPageToken,files(id,name,mimeType,size,modifiedTime,trashedTime,\
                      ownedByMe,explicitlyTrashed)";
    let mut items = Vec::new();
    let mut page_token: Option<PageToken> = None;
    loop {
        let mut query = vec![
            param("q", "trashed = true"),
            param("fields", fields),
            param("pageSize", "1000"),
            param("spaces", "drive"),
        ];
        match &page_token {
            None => {}
            Some(token) => {
                query.push(param("pageToken", token.as_str()));
            }
        }
        let page: Page = client.get_json("files", &query).await.or_error()?;
        items.extend(
            page.files
                .into_iter()
                .filter(|file| return file.explicitly_trashed)
                .filter_map(|file| return or_left_out(file.try_into())),
        );
        page_token = next_page(page.next_page_token.as_deref()).or_error()?;
        if page_token.is_none() {
            break;
        }
    }
    // RFC 3339 times in UTC sort as text.
    let when = |i: &TrashedItem| {
        return i.trashed_time.clone().or_else(|| return i.modified_time.clone());
    };
    items.sort_by_key(|i| return Reverse(when(i)));
    return Ok(items);
}

/// Takes an item out of the trash, back to its folder.
///
/// # Errors
/// Fails when the request fails.
pub async fn restore(
    client: &DriveClient,
    file_id: &FileId,
) -> Result<(), DriveError> {
    let url = client.api_url(&format!("files/{file_id}")).or_error()?;
    return client
        .send(
            Some(&serde_json::json!({ "trashed": false })),
            Method::PATCH,
            &[param("fields", "id")],
            url,
        )
        .await
        .map(drop);
}

fn as_text<S, T>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    T: Display,
{
    return serializer.collect_str(value);
}

#[cfg(test)]
mod tests {
    use lokaldrive_core::testing::file_id;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::body_json;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;

    use super::*;
    use crate::testing::client;

    #[tokio::test]
    async fn only_items_in_the_trash_are_deleted_for_good() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/kept"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"trashed": false})))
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
            delete_forever(&client, &file_id("kept")).await,
            Err(DriveError::NotTrashed(_))
        ));
        // Already gone: nothing to do.
        delete_forever(&client, &file_id("gone")).await.unwrap();
    }

    #[tokio::test]
    async fn only_items_trashed_themselves_are_listed_newest_first() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "trashed = true"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "files": [
                        { "id": "old", "name": "old.txt", "mimeType": "text/plain", "size": "3",
                          "trashedTime": "2026-11-01T10:00:00.000Z", "ownedByMe": true,
                          "explicitlyTrashed": true },
                        { "id": "inside", "name": "a.txt", "mimeType": "text/plain",
                          "trashedTime": "2026-11-20T10:00:00.000Z", "explicitlyTrashed": false },
                        { "id": "dir", "name": "Projet", "mimeType": MimeType::FOLDER.as_str(),
                          "trashedTime": "2026-11-20T10:00:00.000Z", "ownedByMe": false,
                          "explicitlyTrashed": true },
                        { "id": "mine", "name": "b.txt", "mimeType": "text/plain",
                          "modifiedTime": "2026-11-10T10:00:00.000Z", "ownedByMe": true,
                          "explicitlyTrashed": true }
                    ]
                })),
            )
            .mount(&server)
            .await;
        let items = list(&client(&server).await).await.unwrap();
        let ids: Vec<_> = items.iter().map(|i| return i.id.as_str()).collect();
        // My Drive gives no trashing time: the modification time orders those items.
        assert_eq!(ids, ["dir", "mine", "old"]);
        assert!(items[0].folder && !items[0].owned);
        assert_eq!(items[2].size, Some(3));
        // The window reads the ID as a text.
        assert_eq!(
            serde_json::to_value(&items[0]).unwrap()["id"],
            "dir"
        );
    }

    #[tokio::test]
    async fn restoring_untrashes_and_deleting_is_a_delete() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/abc"))
            .and(body_json(
                serde_json::json!({ "trashed": false }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "abc"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"trashed": true})))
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
        restore(&client, &file_id("abc")).await.unwrap();
        delete_forever(&client, &file_id("abc")).await.unwrap();
        empty(&client).await.unwrap();
    }
}
