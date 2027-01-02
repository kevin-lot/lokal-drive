//! The table `sync_state`: one row for the account.

use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;

use super::failure::StateError;
use super::values::from_ns;
use super::values::now_secs;
use crate::values::FileId;
use crate::values::PageToken;

pub(super) struct SyncState<'store> {
    conn: &'store Connection,
}

impl<'store> SyncState<'store> {
    /// A change for the commit of `Store::sync`. SQLite skips the write of a value that is the same.
    pub(super) fn count_sync(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE sync_state SET sync_count = sync_count + 1",
                [],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn last_full_sync(&self) -> Result<Option<SystemTime>, StateError> {
        let stored: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT last_full_sync FROM sync_state",
                [],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        return Ok(stored
            .flatten()
            .map(|secs| return from_ns(secs.saturating_mul(1_000_000_000))));
    }

    pub(super) const fn new(conn: &'store Connection) -> Self {
        return Self { conn };
    }

    /// The position in the change log where the next poll starts.
    pub(super) fn page_token(&self) -> Result<Option<PageToken>, StateError> {
        let stored: Option<Option<PageToken>> = self
            .conn
            .query_row(
                "SELECT changes_page_token FROM sync_state",
                [],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        return Ok(stored.flatten());
    }

    /// The Drive ID of the root, once the listing is loaded.
    pub(super) fn root_id(&self) -> Result<Option<FileId>, StateError> {
        return self
            .conn
            .query_row(
                "SELECT root_drive_id FROM sync_state",
                [],
                |row| return row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    /// The store matches a complete listing now.
    pub(super) fn set_full_sync(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE sync_state SET last_full_sync = ?1",
                [now_secs()],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn set_page_token(
        &self,
        page_token: &PageToken,
    ) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE sync_state SET changes_page_token = ?1",
                [page_token.as_str()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The account of this store. Its Drive entry is there already.
    pub(super) fn start(
        &self,
        root_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .execute(
                "INSERT INTO sync_state (id, root_drive_id) VALUES (1, ?1)",
                [root_id],
            )
            .or_error()?;
        return Ok(());
    }

    /// The number of calls of [`Self::count_sync`].
    pub(super) fn sync_count(&self) -> Result<u64, StateError> {
        let count = self
            .conn
            .query_row(
                "SELECT sync_count FROM sync_state",
                [],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        return Ok(count.unwrap_or(0));
    }
}
