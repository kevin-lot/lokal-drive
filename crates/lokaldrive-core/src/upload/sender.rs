//! What the changes share to go to Drive: the local content, the item on Drive, and the record of what
//! Drive accepted.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use tokio::task;
use tokio::time;

use super::requests::InUse;
use crate::api::RemoteChange;
use crate::api::RemoteDrive;
use crate::api::RemoteError;
use crate::api::RemoteItem;
use crate::cache::Downloads;
use crate::diagnosis::Failure;
use crate::diagnosis::FailureReason;
use crate::naming;
use crate::naming::LocalName;
use crate::store::Store;
use crate::store::effects::ApplyOutcome;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::pending_change::PendingChange;
use crate::store::values::Inode;
use crate::store::values::WriteNumber;
use crate::values::FileId;
use crate::values::Md5Sum;

/// The waits before the next tries, when the answer of Drive is older than the store. Drive can
/// give an older state for some time.
pub(super) const OUTDATED_WAITS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// Bytes read at once for the md5 of a local content.
const READ_SIZE: usize = 1 << 16;

/// Why a change is not on Drive.
#[derive(Debug, thiserror::Error)]
pub(super) enum SendError {
    #[error("no longer on Drive")]
    GoneFromDrive,
    #[error("another device changes it at the same time")]
    Outdated,
    #[error("waiting for its folder to be created on Drive")]
    ParentPending,
    #[error("cannot read the local content: {0}")]
    ReadContent(io::Error),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StateError),
}

impl SendError {
    /// The failure to count. `None`: the change only waits for another one, or its item is gone.
    pub(super) fn failure(&self) -> Option<Failure> {
        match self {
            Self::GoneFromDrive
            | Self::ParentPending
            | Self::Store(StateError::UnknownItem | StateError::UnknownNode(_)) => return None,
            Self::Outdated => {
                return Some(Failure::new(
                    self,
                    FailureReason::ChangedMeanwhile,
                ));
            }
            Self::ReadContent(_) => {
                return Some(Failure::new(
                    self,
                    FailureReason::LocalFile,
                ));
            }
            Self::Remote(error) => return Some(Failure::of_drive(error)),
            Self::Store(_) => {
                return Some(Failure::new(
                    self,
                    FailureReason::LocalState,
                ));
            }
        }
    }
}

/// The access to Drive, to the store and to the contents.
pub(super) struct Sender<R> {
    /// Name of this device, in conflict copies.
    pub device: String,
    pub downloads: Arc<Downloads<R>>,
    /// Locked after the store, when both are locked.
    pub in_use: Mutex<InUse>,
    pub remote: Arc<R>,
    /// The md5 of the contents not on Drive yet: a retry does not read a large file again.
    pub sending: Mutex<HashMap<Inode, LocalSum>>,
    pub store: Arc<Mutex<Store>>,
}

impl<R: RemoteDrive> Sender<R> {
    /// The item of a creation whose answer was lost.
    pub(super) async fn already_there(
        &self,
        file_id: &FileId,
    ) -> Result<RemoteItem, SendError> {
        let found = self.remote.get_item(file_id).await.or_error()?;
        match found.filter(|item| return !item.trashed) {
            None => {
                locked(&self.store, |store| {
                    return store.forget_drive_id(file_id);
                })
                .or_error()?;
                return Err(SendError::GoneFromDrive);
            }
            Some(item) => return Ok(item),
        }
    }

    /// The Drive ID of a creation, in the store before the request that creates the item.
    pub(super) async fn drive_id(
        &self,
        change: &PendingChange,
    ) -> Result<FileId, SendError> {
        match change.drive_id() {
            None => {}
            Some(reserved) => return Ok(reserved.clone()),
        }
        let id = self.remote.new_id().await.or_error()?;
        locked(&self.store, |store| {
            self.in_use().set_item(&id, change.node.inode);
            return store.reserve_drive_id(&id, change.node.inode);
        })
        .or_error()?;
        return Ok(id);
    }

    pub(super) fn in_use(&self) -> MutexGuard<'_, InUse> {
        return self.in_use.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// The md5 of the local content of `file`, of the write `write_number`.
    pub(super) async fn local_md5(
        &self,
        file: &Node,
        write_number: Option<WriteNumber>,
    ) -> Result<Md5Sum, SendError> {
        let known = self.sending().get(&file.inode).cloned();
        match known.filter(|sum| return sum.write_number == write_number) {
            None => {}
            Some(sum) => return Ok(sum.md5),
        }
        let source = self.downloads.blob_path(file.inode);
        let md5 = task::spawn_blocking(move || return md5_of(&source))
            .await
            .map_err(|error| return SendError::ReadContent(error.into()))
            .or_error()?
            .map_err(SendError::ReadContent)
            .or_error()?;
        let sum = LocalSum { md5, write_number };
        self.sending().insert(file.inode, sum);
        return Ok(md5);
    }

    /// Notes the content of `file` in the store, before its upload to the item `file_id`.
    /// `replaced`: the item on Drive, if it exists.
    pub(super) async fn note_upload(
        &self,
        file: &Node,
        file_id: &FileId,
        replaced: Option<&RemoteItem>,
        write_number: Option<WriteNumber>,
    ) -> Result<(), SendError> {
        let local_md5 = self.local_md5(file, write_number).await.or_error()?;
        let base_key = replaced.and_then(RemoteItem::content_key);
        locked(&self.store, |store| {
            return store.note_upload(base_key.as_ref(), file_id, local_md5);
        })
        .or_error()?;
        return Ok(());
    }

    /// The item `file_id` on Drive, not in the trash.
    pub(super) async fn on_drive(
        &self,
        file_id: Option<&FileId>,
    ) -> Result<Option<RemoteItem>, SendError> {
        match file_id {
            None => return Ok(None),
            Some(known) => {
                let found = self.remote.get_item(known).await.or_error()?;
                return Ok(found.filter(|item| return !item.trashed));
            }
        }
    }

    /// The folder of `inode` on Drive, for a request that puts the item into it.
    pub(super) fn parent_of(
        &self,
        inode: Inode,
    ) -> Result<FileId, SendError> {
        let parent_id = locked(&self.store, |store| {
            // With the lock of the store: a deletion of this folder starts before, or sees it.
            return store
                .remote_parent(inode)
                .inspect(|found| found.iter().for_each(|folder| self.in_use().add_folder(folder, inode)));
        })
        .or_error()?;
        return parent_id.ok_or(SendError::ParentPending);
    }

    /// Records in the store that Drive has `node`. When another device changed it since, its state
    /// of now comes on top.
    pub(super) async fn record_sent(
        &self,
        item: &RemoteItem,
        node: &Node,
        write_number: Option<WriteNumber>,
    ) -> Result<ApplyOutcome, SendError> {
        let mut now = None;
        let mut waits = OUTDATED_WAITS.into_iter();
        let outcome = loop {
            let recorded = locked(&self.store, |store| {
                return store.finish_upload(
                    node.inode,
                    item,
                    now.as_ref(),
                    write_number,
                );
            })
            .or_error()?;
            match recorded {
                None => {}
                Some(outcome) => break outcome,
            }
            time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
            let found = self.remote.get_item(&item.id).await.or_error()?;
            now = Some(found.map_or_else(
                || {
                    return RemoteChange::Removed {
                        file_id: item.id.clone(),
                    };
                },
                RemoteChange::Changed,
            ));
        };
        self.sending().remove(&node.inode);
        return Ok(outcome);
    }

    /// Sends the content of `change` to its item `remote`. When another device changed the item too,
    /// the local version becomes a conflict copy.
    pub(super) async fn replace(
        &self,
        change: &PendingChange,
        remote: RemoteItem,
    ) -> Result<Sent, SendError> {
        let file = &change.node;
        let write_number = self.write_number(file).or_error()?;
        // Without a base, any item is new for a creation, and is accepted for the other files.
        let is_known = match &file.drive_key {
            None => !file.edits.is_new,
            Some(_) => remote.content_key() == file.drive_key,
        };
        if !is_known {
            let local_md5 = self.local_md5(file, write_number).await.or_error()?;
            if remote.md5 == Some(local_md5) {
                let outcome = self.record_sent(&remote, file, write_number).await.or_error()?;
                tracing::info!(
                    file = file.name.as_str(),
                    "already on Drive"
                );
                return Ok(Sent::plain(outcome));
            }
            // The content of an upload without an answer is not a change of another device.
            if remote.md5.is_none() || remote.md5 != change.sent_md5 {
                return self.split_conflict(file, remote).await;
            }
        }
        self.note_upload(
            file,
            &remote.id,
            Some(&remote),
            write_number,
        )
        .await
        .or_error()?;
        let source = self.downloads.blob_path(file.inode);
        let item = self.remote.upload_content(&remote.id, &source).await.or_error()?;
        let outcome = self.record_sent(&item, file, write_number).await.or_error()?;
        tracing::info!(file = file.name.as_str(), "uploaded");
        return Ok(Sent::plain(outcome));
    }

    /// The number of the last write of `file`: another one later tells of a write during the upload.
    pub(super) fn write_number(
        &self,
        file: &Node,
    ) -> Result<Option<WriteNumber>, SendError> {
        return locked(&self.store, |store| {
            return store.write_number(file.inode);
        })
        .map_err(Into::into);
    }

    fn sending(&self) -> MutexGuard<'_, HashMap<Inode, LocalSum>> {
        return self.sending.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// Both sides changed: the local version becomes a conflict copy next to the original,
    /// which keeps the remote content. Nothing is overwritten. The copy is then a new file to send.
    async fn split_conflict(
        &self,
        file: &Node,
        mut remote: RemoteItem,
    ) -> Result<Sent, SendError> {
        let date = jiff::ZonedDateTime::now().strftime("%Y-%m-%d %Hh%M").to_string();
        let local_name = file
            .local_name
            .clone()
            .unwrap_or_else(|| return file.plain_name.clone());
        let label = format!("conflict {} {date}", self.device);
        let conflict_name = naming::with_label(&label, &local_name);
        tracing::warn!(
            file = local_name.as_str(),
            copy = conflict_name.as_str(),
            "edited on both sides"
        );
        let mut waits = OUTDATED_WAITS.into_iter();
        let outcome = loop {
            let split = locked(&self.store, |store| {
                return store.split_conflict(&conflict_name, file.inode, &remote);
            })
            .or_error()?;
            match split {
                // A poll recorded a newer state of the original.
                None => {}
                Some(outcome) => break outcome,
            }
            time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
            let found = self.on_drive(Some(&remote.id)).await.or_error()?;
            remote = found.ok_or(SendError::Outdated).or_error()?;
        };
        // Another file can have the name already: the copy then has another one.
        let copy = locked(&self.store, |store| {
            return store.get(file.inode);
        })
        .or_error()?;
        let copy_name = copy.and_then(|node| return node.local_name);
        return Ok(Sent {
            conflict: Some(copy_name.unwrap_or(conflict_name)),
            outcome,
        });
    }
}

/// What sending one change did.
pub(super) struct Sent {
    /// Both sides had changed: the conflict copy that has the local version.
    pub conflict: Option<LocalName>,
    pub outcome: ApplyOutcome,
}

impl Sent {
    pub(super) const fn plain(outcome: ApplyOutcome) -> Self {
        return Self {
            conflict: None,
            outcome,
        };
    }
}

/// The md5 of a local content, of the write `write_number`.
#[derive(Clone)]
pub(super) struct LocalSum {
    md5: Md5Sum,
    write_number: Option<WriteNumber>,
}

fn md5_of(source: &Path) -> io::Result<Md5Sum> {
    let mut file = File::open(source).or_error()?;
    let mut hasher = Md5::new();
    let mut buffer = vec![0; READ_SIZE];
    loop {
        let read = file.read(&mut buffer).or_error()?;
        if read == 0 {
            return Ok(Md5Sum::from_bytes(
                hasher.finalize().into(),
            ));
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
    }
}
