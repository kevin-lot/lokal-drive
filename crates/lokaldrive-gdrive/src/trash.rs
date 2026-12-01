//! The Drive trash, for the window's Trash tab: list, restore, delete for good, empty.
//!
//! Items are listed only when they were trashed themselves: the content of a trashed folder
//! comes back (or goes) with it, as on drive.google.com.

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::drive::{DriveClient, FOLDER_MIME, de_opt_u64};
use crate::{Error, Result};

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
struct Page {
    #[serde(default)]
    files: Vec<Entry>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    name: String,
    mime_type: String,
    #[serde(default, deserialize_with = "de_opt_u64")]
    size: Option<u64>,
    modified_time: Option<String>,
    trashed_time: Option<String>,
    #[serde(default)]
    owned_by_me: bool,
    #[serde(default)]
    explicitly_trashed: bool,
}

impl DriveClient {
    /// The items trashed themselves, most recent first (by trashing time when Drive gives it,
    /// else by modification time).
    pub async fn trashed(&self) -> Result<Vec<TrashedItem>> {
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
            if let Some(token) = page_token.as_deref() {
                query.push(("pageToken", token));
            }
            let page: Page = self.get_json("files", &query).await?;
            items.extend(
                page.files
                    .into_iter()
                    .filter(|e| e.explicitly_trashed)
                    .map(|e| TrashedItem {
                        folder: e.mime_type == FOLDER_MIME,
                        id: e.id,
                        modified_time: e.modified_time,
                        name: e.name,
                        owned: e.owned_by_me,
                        size: e.size,
                        trashed_time: e.trashed_time,
                    }),
            );
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
        // RFC 3339 times in UTC sort as text.
        let when = |i: &TrashedItem| i.trashed_time.clone().or_else(|| i.modified_time.clone());
        items.sort_by_key(|i| std::cmp::Reverse(when(i)));
        Ok(items)
    }

    /// Takes an item out of the trash, back to its folder.
    pub async fn restore(&self, file_id: &str) -> Result<()> {
        check_id(file_id)?;
        self.send(
            Method::PATCH,
            self.api_url(&format!("files/{file_id}")),
            &[("fields", "id")],
            Some(&serde_json::json!({ "trashed": false })),
        )
        .await
        .map(drop)
    }

    /// Deletes an item for good, skipping the trash's 30 days. Irreversible.
    pub async fn delete_forever(&self, file_id: &str) -> Result<()> {
        check_id(file_id)?;
        match self
            .send(
                Method::DELETE,
                self.api_url(&format!("files/{file_id}")),
                &[],
                None,
            )
            .await
        {
            Ok(_) | Err(Error::Api { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Deletes everything in the trash for good. Irreversible.
    pub async fn empty_trash(&self) -> Result<()> {
        self.send(Method::DELETE, self.api_url("files/trash"), &[], None)
            .await
            .map(drop)
    }
}

/// Drive IDs only: the ID goes into a URL path.
fn check_id(file_id: &str) -> Result<()> {
    if !file_id.is_empty()
        && file_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(Error::NotFound(file_id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{ClientCredentials, OAuthEndpoints};
    use crate::credentials::StoredCredentials;
    use url::Url;
    use wiremock::matchers::{body_json, method, path, query_param};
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
                    client_id: "id".to_owned(),
                    client_secret: "cs".to_owned(),
                },
                refresh_token: "rt".to_owned(),
            },
            base.join("/drive/v3/").unwrap(),
            OAuthEndpoints {
                authorize: base.join("/auth").unwrap(),
                token: base.join("/token").unwrap(),
                revoke: base.join("/revoke").unwrap(),
            },
        )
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
        let items = client(&server).await.trashed().await.unwrap();
        let ids: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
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
        client.restore("abc").await.unwrap();
        client.delete_forever("abc").await.unwrap();
        client.empty_trash().await.unwrap();
        assert!(client.restore("../x").await.is_err(), "IDs only");
    }
}
