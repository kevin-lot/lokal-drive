//! Remote → local metadata synchronisation.

use std::sync::{Mutex, PoisonError};

use crate::remote::{RemoteDrive, RemoteError};
use crate::store::{ApplyOutcome, Store, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("Google Drive: {0}")]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl SyncError {
    /// Worth retrying at the next poll.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Remote(e) if e.transient)
    }
}

/// Compares a complete listing with the store and applies the differences.
///
/// The change log is reliable but not infallible (missed pages, server-side glitches, a local
/// state restored from a backup); this periodic pass makes any divergence temporary.
pub async fn full_resync<R: RemoteDrive>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<ApplyOutcome, SyncError> {
    let started = std::time::Instant::now();
    let token = remote.start_page_token().await?;
    let root_id = remote.root_id().await?;
    let items = remote.list_all().await?;
    let listed = started.elapsed();
    let count = items.len();
    let outcome = lock(store).reconcile(&token, items, &root_id)?;
    tracing::info!(
        items = count,
        listing = ?listed,
        reconcile = ?started.elapsed().saturating_sub(listed),
        "full resync done"
    );
    Ok(outcome)
}

/// Loads the whole of My Drive into an empty store.
///
/// The change-log position is taken *before* listing, so changes made during the listing are
/// replayed by the next poll instead of being lost.
pub async fn initial_sync<R: RemoteDrive>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<(), SyncError> {
    let token = remote.start_page_token().await?;
    let root_id = remote.root_id().await?;
    let items = remote.list_all().await?;
    tracing::info!(items = items.len(), "initial listing received");
    lock(store).load_initial(&token, items, &root_id)?;
    Ok(())
}

/// Fetches every pending change and applies them in one transaction.
pub async fn poll_changes<R: RemoteDrive>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<ApplyOutcome, SyncError> {
    let mut token = lock(store)
        .change_token()?
        .ok_or(StoreError::NotInitialised)?;
    let mut changes = Vec::new();
    loop {
        let page = remote.changes(&token).await?;
        changes.extend(page.changes);
        match (page.next_page_token, page.new_start_page_token) {
            (Some(next), _) => token = next,
            (None, Some(resume)) => {
                if !changes.is_empty() {
                    tracing::debug!(count = changes.len(), "applying remote changes");
                }
                return Ok(lock(store).apply_changes(&changes, &resume)?);
            }
            (None, None) => {
                return Err(
                    RemoteError::permanent("change page without continuation token").into(),
                );
            }
        }
    }
}

fn lock(store: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Invalidation, ROOT_INODE};
    use crate::testing::{FakeDrive, ROOT_ID};

    #[tokio::test]
    async fn full_resync_drops_detached_leftovers() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_sync(&drive, &store).await.unwrap();
        // An orphan whose parent never showed up (e.g. shared with me, outside My Drive).
        let orphan = crate::testing::item("orphan", "text/plain", "o", "elsewhere", 1);
        lock(&store)
            .apply_changes(&[crate::RemoteChange::Changed(orphan)], "0")
            .unwrap();
        assert!(lock(&store).get_by_file_id("orphan").unwrap().is_some());
        full_resync(&drive, &store).await.unwrap();
        assert!(lock(&store).get_by_file_id("orphan").unwrap().is_none());
    }

    #[tokio::test]
    async fn full_resync_repairs_missed_changes_and_keeps_stable_names() {
        let drive = FakeDrive::default();
        let docs = drive.create_folder("Docs", ROOT_ID);
        let a = drive.create_file(b"a", "r.pdf", &docs);
        let b = drive.create_file(b"b", "r.pdf", &docs);
        let gone = drive.create_file(b"x", "gone.txt", ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_sync(&drive, &store).await.unwrap();
        let before = lock(&store).get_by_file_id(&b).unwrap().unwrap();
        assert_eq!(before.local_name.as_deref(), Some("r (2).pdf"));

        // Changes the log will never deliver: they happen, then the token skips past them.
        drive.delete(&gone);
        drive.rename(&a, "renamed.pdf");
        let new = drive.create_file(b"n", "new.txt", &docs);
        drive.update_content(b"bb", &b);

        let outcome = full_resync(&drive, &store).await.unwrap();
        let docs_inode = lock(&store).get_by_file_id(&docs).unwrap().unwrap().inode;
        assert_eq!(names(ROOT_INODE, &store), ["Docs"]);
        assert_eq!(
            names(docs_inode, &store),
            ["new.txt", "r (2).pdf", "renamed.pdf"]
        );
        let after = lock(&store).get_by_file_id(&b).unwrap().unwrap();
        assert_eq!(after.inode, before.inode, "unchanged identity");
        assert_eq!(after.local_name, before.local_name, "stable name");
        assert!(
            outcome
                .invalidations
                .contains(&Invalidation::Inode(after.inode))
        );
        assert!(lock(&store).get_by_file_id(&new).unwrap().is_some());
        assert!(lock(&store).last_full_sync().unwrap().is_some());

        // Nothing differs any more.
        let outcome = full_resync(&drive, &store).await.unwrap();
        assert_eq!(outcome, ApplyOutcome::default());
        // The change log continues from the resync point.
        let outcome = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(outcome.invalidations, []);
    }

    #[tokio::test]
    async fn initial_sync_then_paginated_changes() {
        let drive = FakeDrive::default();
        let docs = drive.create_folder("Documents", ROOT_ID);
        drive.create_file(b"hello", "a.txt", &docs);
        let store = Mutex::new(Store::open_in_memory().unwrap());

        initial_sync(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), ["Documents"]);
        let docs_inode = lock(&store).get_by_file_id(&docs).unwrap().unwrap().inode;
        assert_eq!(names(docs_inode, &store), ["a.txt"]);

        // Five changes over three pages (page size 2).
        let b = drive.create_file(b"b", "b.txt", &docs);
        drive.create_file(b"dup", "b.txt", &docs);
        drive.rename(&b, "c.txt");
        drive.create_google_doc("Plan", ROOT_ID);
        let sub = drive.create_folder("Sub", &docs);
        let outcome = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), ["Documents", "Plan.gdoc"]);
        // The duplicate keeps its name when the original is renamed away (stability).
        assert_eq!(
            names(docs_inode, &store),
            ["Sub", "a.txt", "b (2).txt", "c.txt"]
        );
        assert!(
            outcome
                .invalidations
                .contains(&Invalidation::Inode(docs_inode))
        );
        assert!(lock(&store).get_by_file_id(&sub).unwrap().is_some());

        // Nothing new: nothing to invalidate.
        let outcome = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(outcome.invalidations, []);
    }

    fn names(parent: u64, store: &Mutex<Store>) -> Vec<String> {
        let mut names: Vec<_> = lock(store)
            .children(parent)
            .unwrap()
            .into_iter()
            .filter_map(|n| n.local_name)
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn polling_before_initial_sync_fails() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let err = poll_changes(&drive, &store).await.unwrap_err();
        assert!(matches!(err, SyncError::Store(StoreError::NotInitialised)));
        assert!(!err.is_transient());
    }

    #[tokio::test]
    async fn trash_and_restore_round_trip() {
        let drive = FakeDrive::default();
        let folder = drive.create_folder("F", ROOT_ID);
        drive.create_file(b"x", "x", &folder);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_sync(&drive, &store).await.unwrap();

        drive.trash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), Vec::<String>::new());

        drive.untrash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        let inode = lock(&store).get_by_file_id(&folder).unwrap().unwrap().inode;
        assert_eq!(names(inode, &store), ["x"]);
    }
}
