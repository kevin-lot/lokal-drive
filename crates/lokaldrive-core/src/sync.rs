//! Remote → local metadata synchronisation.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Instant;

use futures_util::stream;
use futures_util::stream::StreamExt as _;
use futures_util::stream::TryStreamExt as _;
use lokaldrive_exit::OrError as _;

use crate::api::RemoteCause;
use crate::api::RemoteChange;
use crate::api::RemoteDrive;
use crate::api::RemoteError;
use crate::api::RemoteItem;
use crate::store::ResyncDifferences;
use crate::store::SettledDoubt;
use crate::store::Store;
use crate::store::effects::ApplyOutcome;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::values::FileId;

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
    #[must_use = "it tells if a new try is worth it"]
    pub const fn is_transient(&self) -> bool {
        return matches!(self, Self::Remote(error) if error.transient);
    }

    #[must_use = "it only reads the cause of the error"]
    pub const fn remote_cause(&self) -> RemoteCause {
        match self {
            Self::Remote(error) => return error.cause,
            Self::Store(_) => return RemoteCause::Other,
        }
    }
}

/// An item as Drive has it now.
enum ItemNow {
    Gone,
    Here(Box<RemoteItem>),
    /// Drive has it, with a value that is not correct: its last known state stays.
    Unreadable,
}

struct FoundItem {
    file_id: FileId,
    now: ItemNow,
}

/// Compares a full listing with the store, and applies the differences that the change log missed.
/// The listing runs without the store lock, so `confirm` checks each difference with Drive first.
///
/// # Errors
/// Fails when a request to Drive fails, or when the store gives an error.
pub async fn full_resync<R>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<ApplyOutcome, PullError>
where
    R: RemoteDrive,
{
    let started = Instant::now();
    let token = remote.start_page_token().await.or_error()?;
    let root_id = remote.root_id().await.or_error()?;
    let items = remote.list_all().await.or_error()?;
    let listed = started.elapsed();
    let count = items.len();
    let differences = locked(store, |state| {
        return state.resync_differences(items, &root_id);
    })
    .or_error()?;
    let changes = confirm(differences, remote, &root_id).await.or_error()?;
    let mut outcome = locked(store, |state| {
        return state.finish_resync(&token, &changes);
    })
    .or_error()?;
    outcome.merge(settle_doubts(remote, store).await);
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
pub async fn initial_load<R>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<(), PullError>
where
    R: RemoteDrive,
{
    let token = remote.start_page_token().await.or_error()?;
    let root_id = remote.root_id().await.or_error()?;
    let items = remote.list_all().await.or_error()?;
    tracing::info!(
        items = items.len(),
        "initial listing received"
    );
    locked(store, |state| {
        return state.load_initial(&token, items, &root_id);
    })
    .or_error()?;
    return Ok(());
}

/// Fetches every pending change and applies them in one transaction.
///
/// # Errors
/// Fails when the store has no listing yet or gives an error, or when a request to Drive fails.
pub async fn poll_changes<R>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<ApplyOutcome, PullError>
where
    R: RemoteDrive,
{
    let stored = locked(store, |state| {
        return state.change_token();
    })
    .or_error()?;
    let mut token = stored.ok_or(StateError::NotInitialised).or_error()?;
    let mut changes = Vec::new();
    loop {
        let page = remote.changes(&token).await.or_error()?;
        changes.extend(page.changes);
        match (
            page.next_page_token,
            page.new_start_page_token,
        ) {
            (Some(next), _) => token = next,
            (None, Some(resume)) => {
                if !changes.is_empty() {
                    tracing::debug!(
                        count = changes.len(),
                        "applying remote changes"
                    );
                }
                let mut outcome = locked(store, |state| {
                    return state.apply_changes(&changes, &resume);
                })
                .or_error()?;
                outcome.merge(settle_doubts(remote, store).await);
                return Ok(outcome);
            }
            (None, None) => {
                return Err(RemoteError::permanent("change page without continuation token").into());
            }
        }
    }
}

/// The differences of a full resync, as Drive has them now. A changed item is read again.
/// An item that the listing does not have stays only if Drive still has it in My Drive.
async fn confirm<R>(
    differences: ResyncDifferences,
    remote: &R,
    root_id: &FileId,
) -> Result<Vec<RemoteChange>, PullError>
where
    R: RemoteDrive,
{
    let ResyncDifferences {
        changed,
        listed,
        removed,
    } = differences;
    let found = read_all(
        changed.into_iter().map(|i| return i.id),
        remote,
    )
    .await
    .or_error()?;
    let mut changes: Vec<RemoteChange> = found
        .into_iter()
        .filter_map(|FoundItem { file_id, now }| match now {
            ItemNow::Gone => return Some(RemoteChange::Removed { file_id }),
            ItemNow::Here(item) => return Some(RemoteChange::Changed(*item)),
            ItemNow::Unreadable => return None,
        })
        .collect();
    let mut known = listed;
    known.insert(root_id.clone());
    let mut pending = read_all(removed.into_iter(), remote).await.or_error()?;
    // A folder made during the listing comes before its contents: repeat while one is found.
    loop {
        let before = pending.len();
        pending.retain(|FoundItem { file_id, now }| {
            let change = match now {
                ItemNow::Gone => return true,
                ItemNow::Here(item) if !is_in_my_drive(item, &known) => return true,
                ItemNow::Here(item) => Some(RemoteChange::Changed(
                    RemoteItem::clone(item),
                )),
                ItemNow::Unreadable => None,
            };
            known.insert(file_id.clone());
            changes.extend(change);
            return false;
        });
        if pending.len() == before {
            break;
        }
    }
    changes.extend(pending.into_iter().map(|item| {
        return RemoteChange::Removed { file_id: item.file_id };
    }));
    return Ok(changes);
}

/// Whether the folder of `item` is one of `known`, the items of My Drive.
fn is_in_my_drive(
    item: &RemoteItem,
    known: &HashSet<FileId>,
) -> bool {
    return !item.trashed && item.parents.first().is_some_and(|parent| return known.contains(parent));
}

/// The items `ids` as Drive has them now, in the same order.
async fn read_all<I, R>(
    ids: I,
    remote: &R,
) -> Result<Vec<FoundItem>, RemoteError>
where
    I: Iterator<Item = FileId>,
    R: RemoteDrive,
{
    return stream::iter(ids)
        .map(|id| {
            return async move {
                let now = match remote.get_item(&id).await {
                    Err(error) if error.cause == RemoteCause::InvalidValue => {
                        tracing::warn!(file_id = %id, "an item stays as it is: {error}");
                        ItemNow::Unreadable
                    }
                    Err(error) => return Err(error),
                    Ok(None) => ItemNow::Gone,
                    Ok(Some(item)) => ItemNow::Here(Box::new(item)),
                };
                return Ok(FoundItem { file_id: id, now });
            };
        })
        .buffered(PARALLEL)
        .try_collect()
        .await;
}

/// Reads the states in doubt again, and applies them. An error leaves them for the next poll: the
/// changes that are applied already must reach the kernel. Only the task of the polls calls it: a
/// state read by another task could come between a page of changes and its application.
async fn settle_doubts<R>(
    remote: &R,
    store: &Mutex<Store>,
) -> ApplyOutcome
where
    R: RemoteDrive,
{
    match try_settle_doubts(remote, store).await {
        Err(error) => {
            tracing::warn!("some restored items wait for the next poll: {error}");
            return ApplyOutcome::default();
        }
        Ok(outcome) => return outcome,
    }
}

async fn try_settle_doubts<R>(
    remote: &R,
    store: &Mutex<Store>,
) -> Result<ApplyOutcome, PullError>
where
    R: RemoteDrive,
{
    let doubts = locked(store, |state| {
        return state.doubts();
    })
    .or_error()?;
    if doubts.is_empty() {
        return Ok(ApplyOutcome::default());
    }
    let found = read_all(doubts.into_iter(), remote).await.or_error()?;
    let settled: Vec<SettledDoubt> = found
        .into_iter()
        .map(|FoundItem { file_id, now }| {
            let change = match now {
                ItemNow::Gone => Some(RemoteChange::Removed {
                    file_id: file_id.clone(),
                }),
                ItemNow::Here(item) => Some(RemoteChange::Changed(*item)),
                ItemNow::Unreadable => None,
            };
            return SettledDoubt { change, file_id };
        })
        .collect();
    return locked(store, |state| {
        return state.settle_doubts(&settled);
    })
    .map_err(Into::into);
}

#[cfg(test)]
mod tests {
    use std::sync::MutexGuard;
    use std::sync::PoisonError;

    use super::*;
    use crate::naming::LocalName;
    use crate::store::effects::Invalidation;
    use crate::store::values::Inode;
    use crate::store::values::ROOT_INODE;
    use crate::testing;
    use crate::testing::FakeDrive;
    use crate::testing::ROOT_ID;
    use crate::testing::file_id;
    use crate::values::PageToken;

    #[tokio::test]
    async fn full_resync_drops_detached_leftovers() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        // An orphan whose parent never showed up (e.g. shared with me, outside My Drive).
        let orphan = testing::item(
            "orphan",
            "text/plain",
            "o",
            "elsewhere",
            1,
        );
        lock(&store)
            .apply_changes(
                &[RemoteChange::Changed(orphan)],
                &PageToken::at(0_u8),
            )
            .unwrap();
        assert!(lock(&store).get_by_file_id(&file_id("orphan")).unwrap().is_some());
        full_resync(&drive, &store).await.unwrap();
        assert!(lock(&store).get_by_file_id(&file_id("orphan")).unwrap().is_none());
    }

    #[tokio::test]
    async fn full_resync_keeps_an_unreadable_folder_and_repairs_the_others() {
        let drive = FakeDrive::default();
        let docs = drive.add_folder("Docs", &ROOT_ID);
        drive.create_file(b"a", "a.txt", &docs);
        let gone = drive.create_file(b"x", "gone.txt", &ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        drive.make_unreadable(&docs);
        drive.delete(&gone);
        full_resync(&drive, &store).await.unwrap();
        assert_eq!(names(ROOT_INODE, &store), ["Docs"]);
        let folder = lock(&store).get_by_file_id(&docs).unwrap().unwrap().inode;
        assert_eq!(names(folder, &store), ["a.txt"]);
    }

    #[tokio::test]
    async fn full_resync_keeps_what_changed_during_its_listing() {
        let drive = FakeDrive::default();
        let kept = drive.create_file(b"k", "kept.txt", &ROOT_ID);
        let deleted = drive.create_file(b"d", "deleted.txt", &ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        // The listing of the full resync starts. These changes happen while it runs, and a
        // poll applies them first.
        drive.freeze_listing();
        let new = drive.create_file(b"n", "new.txt", &ROOT_ID);
        let folder = drive.add_folder("Fresh", &ROOT_ID);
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
        assert_eq!(
            names(folder_inode, &store),
            ["inside.txt"]
        );
        let after = lock(&store).get_by_file_id(&new).unwrap().unwrap();
        assert_eq!(
            after.inode, before.inode,
            "unchanged identity"
        );
    }

    #[tokio::test]
    async fn full_resync_repairs_missed_changes_and_keeps_stable_names() {
        let drive = FakeDrive::default();
        let docs = drive.add_folder("Docs", &ROOT_ID);
        let first = drive.create_file(b"a", "r.pdf", &docs);
        let second = drive.create_file(b"b", "r.pdf", &docs);
        let gone = drive.create_file(b"x", "gone.txt", &ROOT_ID);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();
        let before = lock(&store).get_by_file_id(&second).unwrap().unwrap();
        assert_eq!(
            before.local_name,
            Some(LocalName::new("r (2).pdf"))
        );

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
        assert_eq!(
            after.inode, before.inode,
            "unchanged identity"
        );
        assert_eq!(
            after.local_name, before.local_name,
            "stable name"
        );
        assert!(outcome.invalidations.contains(&Invalidation::Inode(after.inode)));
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
        let docs = drive.add_folder("Documents", &ROOT_ID);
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
        drive.create_google_doc("Plan", &ROOT_ID);
        let sub = drive.add_folder("Sub", &docs);
        let outcome = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(
            names(ROOT_INODE, &store),
            ["Documents", "Plan.gdoc"]
        );
        // The duplicate keeps its name when the original is renamed away (stability).
        assert_eq!(
            names(docs_inode, &store),
            ["Sub", "a.txt", "b (2).txt", "c.txt"]
        );
        assert!(outcome.invalidations.contains(&Invalidation::Inode(docs_inode)));
        assert!(lock(&store).get_by_file_id(&sub).unwrap().is_some());

        // Nothing new: nothing to invalidate.
        let again = poll_changes(&drive, &store).await.unwrap();
        assert_eq!(again.invalidations, []);
    }

    fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
        return store.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn names(
        parent: Inode,
        store: &Mutex<Store>,
    ) -> Vec<String> {
        let mut names: Vec<_> = lock(store)
            .children(parent)
            .unwrap()
            .into_iter()
            .filter_map(|n| return n.local_name)
            .map(|name| return name.to_string())
            .collect();
        names.sort();
        return names;
    }

    #[tokio::test]
    async fn polling_before_initial_sync_fails() {
        let drive = FakeDrive::default();
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let err = poll_changes(&drive, &store).await.unwrap_err();
        assert!(matches!(
            err,
            PullError::Store(StateError::NotInitialised)
        ));
        assert!(!err.is_transient());
    }

    #[tokio::test]
    async fn trash_and_restore_round_trip() {
        let drive = FakeDrive::default();
        let folder = drive.add_folder("F", &ROOT_ID);
        drive.create_file(b"x", "x", &folder);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        initial_load(&drive, &store).await.unwrap();

        drive.put_in_trash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        assert_eq!(
            names(ROOT_INODE, &store),
            Vec::<String>::new()
        );

        drive.untrash(&folder);
        poll_changes(&drive, &store).await.unwrap();
        let inode = lock(&store).get_by_file_id(&folder).unwrap().unwrap().inode;
        assert_eq!(names(inode, &store), ["x"]);
    }
}
