//! The changes that go to Drive. Each one is a type, and sends itself.

use std::path::Path;

use futures_util::future::BoxFuture;
use lokaldrive_exit::OrError as _;
use tokio::time;

use super::sender::OUTDATED_WAITS;
use super::sender::SendError;
use super::sender::Sender;
use super::sender::Sent;
use crate::api::FolderMove;
use crate::api::NodeKind;
use crate::api::RemoteCause;
use crate::api::RemoteDrive;
use crate::api::RemoteItem;
use crate::store::effects::ApplyOutcome;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::pending_change::PendingChange;
use crate::store::values::WriteNumber;
use crate::values::FileId;

/// One change of the user, ready to go.
pub(super) trait Change<R: RemoteDrive>: Send + Sync {
    /// Sends the change, and records in the store what Drive accepted.
    fn send<'run>(
        &'run self,
        sender: &'run Sender<R>,
    ) -> BoxFuture<'run, Result<Sent, SendError>>;
}

/// The new content of a file of Drive.
pub(super) struct ContentUpload {
    pub change: PendingChange,
}

impl<R: RemoteDrive> Change<R> for ContentUpload {
    fn send<'run>(
        &'run self,
        sender: &'run Sender<R>,
    ) -> BoxFuture<'run, Result<Sent, SendError>> {
        return Box::pin(async move {
            let file = &self.change.node;
            let file_id = file.file_id.as_ref().ok_or(StateError::UnknownItem).or_error()?;
            match sender.on_drive(Some(file_id)).await.or_error()? {
                None => {
                    // The local version becomes a new file, and its creation takes its turn.
                    locked(&sender.store, |store| {
                        return store.forget_drive_id(file_id);
                    })
                    .or_error()?;
                    tracing::warn!(
                        file = file.name.as_str(),
                        "deleted on Drive: sent again as new"
                    );
                    return Ok(Sent::plain(ApplyOutcome::default()));
                }
                Some(remote) => return sender.replace(&self.change, remote).await,
            }
        });
    }
}

/// An item that Drive does not have.
pub(super) struct Creation {
    pub change: PendingChange,
}

impl Creation {
    async fn create_file<R>(
        &self,
        sender: &Sender<R>,
    ) -> Result<Sent, SendError>
    where
        R: RemoteDrive,
    {
        let file = &self.change.node;
        match sender.on_drive(self.change.drive_id()).await.or_error()? {
            None => {}
            // The answer of the last try was lost.
            Some(remote) => return sender.replace(&self.change, remote).await,
        }
        let parent = sender.parent_of(file.inode).or_error()?;
        let write_number = sender.write_number(file).or_error()?;
        let id = sender.drive_id(&self.change).await.or_error()?;
        sender.note_upload(file, &id, None, write_number).await.or_error()?;
        let source = sender.downloads.blob_path(file.inode);
        let created = sender.remote.upload_new(&id, &file.name, &parent, &source).await;
        let item = match created {
            Err(error) if error.cause == RemoteCause::AlreadyExists => {
                upload_again(file, &id, sender, &source, write_number)
                    .await
                    .or_error()?
            }
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        let outcome = sender.record_sent(&item, file, write_number).await.or_error()?;
        tracing::info!(
            file = file.name.as_str(),
            "created on Drive"
        );
        return Ok(Sent::plain(outcome));
    }

    async fn create_folder<R>(
        &self,
        sender: &Sender<R>,
    ) -> Result<Sent, SendError>
    where
        R: RemoteDrive,
    {
        let folder = &self.change.node;
        let parent = sender.parent_of(folder.inode).or_error()?;
        let id = sender.drive_id(&self.change).await.or_error()?;
        let created = sender.remote.create_folder(&id, &folder.name, &parent).await;
        let item = match created {
            Err(error) if error.cause == RemoteCause::AlreadyExists => sender.already_there(&id).await.or_error()?,
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        let outcome = sender.record_sent(&item, folder, None).await.or_error()?;
        tracing::info!(
            folder = folder.name.as_str(),
            "created on Drive"
        );
        return Ok(Sent::plain(outcome));
    }
}

impl<R: RemoteDrive> Change<R> for Creation {
    fn send<'run>(
        &'run self,
        sender: &'run Sender<R>,
    ) -> BoxFuture<'run, Result<Sent, SendError>> {
        return Box::pin(async move {
            match self.change.node.kind {
                NodeKind::Directory => return self.create_folder(sender).await,
                NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => return self.create_file(sender).await,
            }
        });
    }
}

/// An item that goes to the Drive trash.
pub(super) struct Deletion {
    pub file_id: FileId,
}

impl<R: RemoteDrive> Change<R> for Deletion {
    fn send<'run>(
        &'run self,
        sender: &'run Sender<R>,
    ) -> BoxFuture<'run, Result<Sent, SendError>> {
        return Box::pin(async move {
            let version = sender.remote.trash(&self.file_id).await.or_error()?;
            locked(&sender.store, |store| {
                return store.finish_deletion(&self.file_id, version);
            })
            .or_error()?;
            return Ok(Sent::plain(ApplyOutcome::default()));
        });
    }
}

/// The new name or the new folder of an item of Drive.
pub(super) struct Move {
    pub node: Node,
}

impl<R: RemoteDrive> Change<R> for Move {
    fn send<'run>(
        &'run self,
        sender: &'run Sender<R>,
    ) -> BoxFuture<'run, Result<Sent, SendError>> {
        return Box::pin(async move {
            let node = &self.node;
            let file_id = node.file_id.as_ref().ok_or(StateError::UnknownItem).or_error()?;
            let parent = sender.parent_of(node.inode).or_error()?;
            let mut waits = OUTDATED_WAITS.into_iter();
            let outcome = loop {
                let on_drive = sender.remote.get_item(file_id).await.or_error()?;
                // Deleted on Drive: the change log tells it, and the move goes away.
                let remote = on_drive.ok_or(SendError::GoneFromDrive).or_error()?;
                let old_parent = remote.parents.first();
                let moving = (old_parent != Some(&parent)).then_some(FolderMove {
                    from: old_parent,
                    to: &parent,
                });
                let item = sender
                    .remote
                    .update_metadata(file_id, moving, &node.name)
                    .await
                    .or_error()?;
                let recorded = locked(&sender.store, |store| {
                    return store.finish_rename(node.inode, &item);
                })
                .or_error()?;
                match recorded {
                    // Another device changed the item after this rename.
                    None => {}
                    Some(outcome) => break outcome,
                }
                time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
            };
            tracing::info!(
                name = node.name.as_str(),
                "renamed or moved on Drive"
            );
            return Ok(Sent::plain(outcome));
        });
    }
}

/// The file of a creation that Drive got just now, with the content of now.
async fn upload_again<R>(
    file: &Node,
    file_id: &FileId,
    sender: &Sender<R>,
    source: &Path,
    write_number: Option<WriteNumber>,
) -> Result<RemoteItem, SendError>
where
    R: RemoteDrive,
{
    let item = sender.already_there(file_id).await.or_error()?;
    let local_md5 = sender.local_md5(file, write_number).await.or_error()?;
    if item.md5 == Some(local_md5) {
        return Ok(item);
    }
    return sender.remote.upload_content(file_id, source).await.map_err(Into::into);
}
