//! Remote → local metadata synchronisation.

use std::sync::Mutex;
use std::time::Instant;

use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};

use crate::api::{RemoteChange, RemoteDrive, RemoteError, RemoteItem};
use crate::store::{ApplyOutcome, ResyncDifferences, StateError, Store, locked};

/// Items read at the same time to check the differences of a full resync.
const PARALLEL: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum PullError {
    #[error("Google Drive: {0}")]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StateError),
}

impl PullError {
    /// Worth retrying at the next poll.
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        return matches!(self, Self::Remote(error) if error.transient);
    }
}

/// Compares a full listing with the store, and applies the differences that the change log missed.
/// The listing runs without the store lock, so `confirm` checks each difference with Drive first.
///
/// # Errors
/// Fails when a request to Drive fails, or when the store gives an error.
pub async fn full_resync<R>(remote: &R, store: &Mutex<Store>) -> Result<ApplyOutcome, PullError>
where
    R: RemoteDrive,
{
    let started = Instant::now();
    let token = match remote.start_page_token().await {
        Err(error) => return Err(error.into()),
        Ok(token) => token,
    };
    let root_id = match remote.root_id().await {
        Err(error) => return Err(error.into()),
        Ok(root_id) => root_id,
    };
    let items = match remote.list_all().await {
        Err(error) => return Err(error.into()),
        Ok(items) => items,
    };
    let listed = started.elapsed();
    let count = items.len();
    let differences = match locked(store, |state| {
        return state.resync_differences(items, &root_id);
    }) {
        Err(error) => return Err(error.into()),
        Ok(differences) => differences,
    };
    let changes = match confirm(differences, remote, &root_id).await {
        Err(error) => return Err(error),
        Ok(changes) => changes,
    };
    let outcome = match locked(store, |state| return state.finish_resync(&token, &changes)) {
        Err(error) => return Err(error.into()),
        Ok(outcome) => outcome,
    };
    tracing::info!(
        items = count,
        listing = ?listed,
        reconcile = ?started.elapsed().saturating_sub(listed),
        "full resync done"
    );
    return Ok(outcome);
}

/// Loads the whole of My Drive into an empty store.
/// The change log position comes first, so the next poll gets the changes made during the listing.
///
/// # Errors
/// Fails when a request to Drive fails, or when the store gives an error.
pub async fn initial_load<R>(remote: &R, store: &Mutex<Store>) -> Result<(), PullError>
where
    R: RemoteDrive,
{
    let token = match remote.start_page_token().await {
        Err(error) => return Err(error.into()),
        Ok(token) => token,
    };
    let root_id = match remote.root_id().await {
        Err(error) => return Err(error.into()),
        Ok(root_id) => root_id,
    };
    let items = match remote.list_all().await {
        Err(error) => return Err(error.into()),
        Ok(items) => items,
    };
    tracing::info!(items = items.len(), "initial listing received");
    match locked(store, |state| {
        return state.load_initial(&token, items, &root_id);
    }) {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    return Ok(());
}

/// Fetches every pending change and applies them in one transaction.
///
/// # Errors
/// Fails when the store has no listing yet or gives an error, or when a request to Drive fails.
pub async fn poll_changes<R>(remote: &R, store: &Mutex<Store>) -> Result<ApplyOutcome, PullError>
where
    R: RemoteDrive,
{
    let stored = match locked(store, |state| return state.change_token()) {
        Err(error) => return Err(error.into()),
        Ok(stored) => stored,
    };
    let mut token = match stored.ok_or(StateError::NotInitialised) {
        Err(error) => return Err(error.into()),
        Ok(token) => token,
    };
    let mut changes = Vec::new();
    loop {
        let page = match remote.changes(&token).await {
            Err(error) => return Err(error.into()),
            Ok(page) => page,
        };
        changes.extend(page.changes);
        match (page.next_page_token, page.new_start_page_token) {
            (Some(next), _) => token = next,
            (None, Some(resume)) => {
                if !changes.is_empty() {
                    tracing::debug!(count = changes.len(), "applying remote changes");
                }
                return locked(store, |state| return state.apply_changes(&changes, &resume))
                    .map_err(Into::into);
            }
            (None, None) => {
                return Err(
                    RemoteError::permanent("change page without continuation token").into(),
                );
            }
        }
    }
}

/// The differences of a full resync, as Drive has them now. A changed item is read again.
/// An item that the listing does not have stays only if Drive still has it in My Drive.
async fn confirm<R>(
    differences: ResyncDifferences,
    remote: &R,
    root_id: &str,
) -> Result<Vec<RemoteChange>, PullError>
where
    R: RemoteDrive,
{
    let ResyncDifferences {
        changed,
        listed,
        removed,
    } = differences;
    let found = match read_all(changed.into_iter().map(|i| return i.id), remote).await {
        Err(error) => return Err(error.into()),
        Ok(found) => found,
    };
    let mut changes: Vec<RemoteChange> = found
        .into_iter()
        .map(|(file_id, now)| match now {
            None => return RemoteChange::Removed { file_id },
            Some(item) => return RemoteChange::Changed(item),
        })
        .collect();
    let mut known = listed;
    known.insert(root_id.to_owned());
    let mut pending = match read_all(removed.into_iter(), remote).await {
        Err(error) => return Err(error.into()),
        Ok(pending) => pending,
    };
    // A folder made during the listing comes before its contents: repeat while one is found.
    loop {
        let before = pending.len();
        pending.retain(|(file_id, now)| {
            let in_my_drive = now.as_ref().is_some_and(|item| {
                return !item.trashed
                    && item
                        .parents
                        .first()
                        .is_some_and(|parent| return known.contains(parent));
            });
            if !in_my_drive {
                return true;
            }
            known.insert(file_id.clone());
            changes.extend(now.clone().map(RemoteChange::Changed));
            return false;
        });
        if pending.len() == before {
            break;
        }
    }
    changes.extend(
        pending
            .into_iter()
            .map(|(file_id, _)| return RemoteChange::Removed { file_id }),
    );
    return Ok(changes);
}

/// The items `ids` as Drive has them now, in the same order (`None`: gone).
async fn read_all<I, R>(
    ids: I,
    remote: &R,
) -> Result<Vec<(String, Option<RemoteItem>)>, RemoteError>
where
    I: Iterator<Item = String>,
    R: RemoteDrive,
{
    return stream::iter(ids)
        .map(|id| {
            return async move {
                let item = match remote.get_item(&id).await {
                    Err(error) => return Err(error),
                    Ok(item) => item,
                };
                return Ok((id, item));
            };
        })
        .buffered(PARALLEL)
        .try_collect()
        .await;
}

#[cfg(test)]
mod tests {
    use std::sync::{MutexGuard, PoisonError};

    use super::*;
    use crate::store::{Invalidation, ROOT_INODE};
    use crate::testing::{self, FakeDrive, ROOT_ID};

    #[tokio::test]
    async fn full_resync_drops_detached_leftovers() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        // An orphan whose parent never showed up (e.g. shared with me, outside My Drive).
        let orphan = testing::item("orphan", "text/plain", "o", "elsewhere", 1);
        lock(&store)
            .apply_changes(&[RemoteChange::Changed(orphan)], "0")
            .unwrap();
        assert!(lock(&store).get_by_file_id("orphan").unwrap().is_some());
        full_resync(&drive, &store).await.unwrap();
        assert!(lock(&store).get_by_file_id("orphan").unwrap().is_none());
    }

    #[tokio::test]
    async fn full_resync_keeps_what_changed_during_its_listing() {
        let drive = FakeDrive::default();
        let kept = drive.create_file(b"k", "kept.txt", ROOT_ID);
        let deleted = drive.create_file(b"d", "deleted.txt", ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        // The listing of the full resync starts. These changes happen while it runs, and a
        // poll applies them first.
        drive.freeze_listing();
        let new = drive.create_file(b"n", "new.txt", ROOT_ID);
        let folder = drive.add_folder("Fresh", ROOT_ID);
        drive.create_file(b"i", "inside.txt", &folder);
        drive.rename(&kept, "renamed.txt");
        drive.delete(&deleted);
        poll_changes(&drive, &store).await.unwrap();
        let before = lock(&store).get_by_file_id(&new).unwrap().unwrap();

        full_resync(&drive, &store).await.unwrap();
        assert_eq!(
            names(ROOT_INODE, &store),
            ["Fresh", "new.txt", "renamed.txt"]
        );
        let folder_inode = lock(&store).get_by_file_id(&folder).unwrap().unwrap().inode;
        assert_eq!(names(folder_inode, &store), ["inside.txt"]);
        let after = lock(&store).get_by_file_id(&new).unwrap().unwrap();
        assert_eq!(after.inode, before.inode, "unchanged identity");
    }

    #[tokio::test]
    async fn full_resync_repairs_missed_changes_and_keeps_stable_names() {
        let drive = FakeDrive::default();
        let docs = drive.add_folder("Docs", ROOT_ID);
        let first = drive.create_file(b"a", "r.pdf", &docs);
        let second = drive.create_file(b"b", "r.pdf", &docs);
        let gone = drive.create_file(b"x", "gone.txt", ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        let before = lock(&store).get_by_file_id(&second).unwrap().unwrap();
        assert_eq!(before.local_name.as_deref(), Some("r (2).pdf"));

        // Changes the log will never deliver: they happen, then the token skips past them.
        drive.delete(&gone);
        drive.rename(&first, "renamed.pdf");
        let new = drive.create_file(b"n", "new.txt", &docs);
        drive.update_content(b"bb", &second);

        let outcome = full_resync(&drive, &store).await.unwrap();
        let docs_inode = lock(&store).get_by_file_id(&docs).unwrap().unwrap().inode;
        assert_eq!(names(ROOT_INODE, &store), ["Docs"]);
        assert_eq!(
            names(docs_inode, &store),
            ["new.txt", "r (2).pdf", "renamed.pdf"]
        );
        let after = lock(&store).get_by_file_id(&second).unwrap().unwrap();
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
        let again = full_resync(&drive, &store).await.unwrap();
        assert_eq!(again, ApplyOutcome::default());
        // The change log continues from the resync point.
        let polled = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(polled.invalidations, []);
    }

    #[tokio::test]
    async fn initial_load_then_paginated_changes() {
        let drive = FakeDrive::default();
        let docs = drive.add_folder("Documents", ROOT_ID);
        drive.create_file(b"hello", "a.txt", &docs);
        let store = Mutex::new(Store::open_in_memory().unwrap());

        initial_load(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), ["Documents"]);
        let docs_inode = lock(&store).get_by_file_id(&docs).unwrap().unwrap().inode;
        assert_eq!(names(docs_inode, &store), ["a.txt"]);

        // Five changes over three pages (page size 2).
        let second = drive.create_file(b"b", "b.txt", &docs);
        drive.create_file(b"dup", "b.txt", &docs);
        drive.rename(&second, "c.txt");
        drive.create_google_doc("Plan", ROOT_ID);
        let sub = drive.add_folder("Sub", &docs);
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
        let again = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(again.invalidations, []);
    }

    fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
        return store.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn names(parent: u64, store: &Mutex<Store>) -> Vec<String> {
        let mut names: Vec<_> = lock(store)
            .children(parent)
            .unwrap()
            .into_iter()
            .filter_map(|n| return n.local_name)
            .collect();
        names.sort();
        return names;
    }

    #[tokio::test]
    async fn polling_before_initial_sync_fails() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let err = poll_changes(&drive, &store).await.unwrap_err();
        assert!(matches!(err, PullError::Store(StateError::NotInitialised)));
        assert!(!err.is_transient());
    }

    #[tokio::test]
    async fn trash_and_restore_round_trip() {
        let drive = FakeDrive::default();
        let folder = drive.add_folder("F", ROOT_ID);
        drive.create_file(b"x", "x", &folder);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();

        drive.put_in_trash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), Vec::<String>::new());

        drive.untrash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        let inode = lock(&store).get_by_file_id(&folder).unwrap().unwrap().inode;
        assert_eq!(names(inode, &store), ["x"]);
    }
}
