//! What the user does in the folder. Each action changes the local side, and makes its pending change
//! in the same transaction.

use std::time::SystemTime;

use lokaldrive_exit::OrError as _;

use super::drive_entry::ExpectedItem;
use super::excluded_entry::Exclusion;
use super::failure::StateError;
use super::local_entry::NewEntry;
use super::node::Node;
use super::pending_change::Action;
use super::tables::Tables;
use super::values::Inode;
use super::values::Pin;
use super::values::ROOT_INODE;
use super::values::now_ns;
use super::values::to_ns;
use crate::api::NodeKind;
use crate::api::google_doc_extension;
use crate::naming;
use crate::naming::LocalName;
use crate::values::DriveName;
use crate::values::FileId;
use crate::values::MimeType;

pub(super) struct UserActions<'store> {
    tables: &'store Tables<'store>,
}

impl<'store> UserActions<'store> {
    /// A new file or folder in `parent`, with the exact name typed locally.
    pub(super) fn create(
        &self,
        kind: NodeKind,
        name: &LocalName,
        parent: Inode,
    ) -> Result<Inode, StateError> {
        self.require_folder(parent).or_error()?;
        self.require_free_name(name, parent).or_error()?;
        let drive_name = naming::drive_name(name);
        let plain_name = plain_name_of(kind, &MimeType::BINARY, &drive_name);
        let now = now_ns();
        let inode = self
            .tables
            .local
            .insert(&NewEntry {
                created_ns: now,
                file_id: None,
                kind,
                modified_ns: now,
                plain_name: &plain_name,
            })
            .or_error()?;
        self.tables.local.place(inode, name, parent, &plain_name).or_error()?;
        if kind == NodeKind::File {
            self.tables.cache.start(inode).or_error()?;
        }
        let is_excluded = self.is_excluded_in(name, parent).or_error()?;
        if is_excluded {
            self.tables.excluded.write(&Exclusion::default(), inode).or_error()?;
            return Ok(inode);
        }
        self.tables
            .pending
            .to_send(Action::Create, inode, Some(&drive_name))
            .or_error()?;
        self.replace_backup(inode).or_error()?;
        return Ok(inode);
    }

    /// Deletes the entry of `inode`, and its item of Drive when it has one.
    pub(super) fn delete(
        &self,
        inode: Inode,
    ) -> Result<Node, StateError> {
        let found = self.tables.nodes.get(inode).or_error()?;
        let node = found
            .filter(|n| return n.inode != ROOT_INODE)
            .ok_or(StateError::UnknownNode(inode))
            .or_error()?;
        self.delete_on_drive(&node).or_error()?;
        // Children of a deleted folder: none through the filesystem (rmdir needs it empty).
        self.tables.local.detach_children(inode).or_error()?;
        self.tables.local.delete(inode).or_error()?;
        return Ok(node);
    }

    /// Whether the name `name`, or the folder `parent`, keeps an item out of Drive.
    pub(super) fn is_excluded_in(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> Result<bool, StateError> {
        if naming::is_ignored(name) {
            return Ok(true);
        }
        return self.tables.excluded.has(parent);
    }

    /// The content of the file `inode` becomes local work: it is sent, and nothing replaces it.
    pub(super) fn keep_content(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(inode).or_error()?;
        if node.kind != NodeKind::File || node.has_local_content() {
            return Ok(());
        }
        // The size of the content here: Drive can have a newer one.
        let contents = self.tables.cache.in_subtree(inode).or_error()?;
        let size = contents.first().map_or(node.size, |content| return content.size);
        self.tables
            .cache
            .write(node.edit_base().as_ref(), inode, size)
            .or_error()?;
        return self.tables.pending.to_send(Action::Upload, inode, None);
    }

    /// Takes `top` and its subtree out of Drive: the uploader moves them to the Drive trash.
    /// The subtree becomes local. Its cached content stays readable.
    pub(super) fn leave_drive(
        &self,
        top: Inode,
    ) -> Result<(), StateError> {
        let mut leaving = Vec::new();
        for inode in self.tables.local.subtree(top).or_error()? {
            let node = self.tables.nodes.require(inode).or_error()?;
            if node.trashed_id.is_some() {
                continue;
            }
            let file_id = self.drive_id_of(&node).or_error()?;
            let has_local_work = file_id.is_none() || node.edits.is_new || node.edits.is_edited;
            leaving.push(LeavingEntry {
                exclusion: Exclusion {
                    file_id,
                    has_local_work,
                },
                inode,
            });
        }
        for LeavingEntry { exclusion, inode } in &leaving {
            self.tables.excluded.write(exclusion, *inode).or_error()?;
            self.tables.pending.clear(*inode).or_error()?;
            self.tables.local.link(None, *inode).or_error()?;
            self.tables.local.set_pin(*inode, Pin::Inherit).or_error()?;
        }
        // Drive deletes what a folder holds there: an item that the user moved into it is elsewhere.
        for file_id in leaving
            .iter()
            .filter_map(|entry| return entry.exclusion.file_id.as_ref())
        {
            let is_covered = self.tables.pending.is_deleted_above(file_id).or_error()?;
            if !is_covered {
                self.tables.pending.to_delete(file_id).or_error()?;
            }
        }
        return Ok(());
    }

    /// Drive has the item of `inode` no more, or it is the one of another entry: the local item starts
    /// again as a new one. It keeps its inode, its name and its content.
    pub(super) fn make_new(
        &self,
        name: &DriveName,
        node: &Node,
    ) -> Result<(), StateError> {
        self.tables.pending.clear(node.inode).or_error()?;
        self.tables.local.link(None, node.inode).or_error()?;
        self.tables.cache.rebase(None, node.inode).or_error()?;
        if node.is_excluded {
            return Ok(());
        }
        return self.tables.pending.to_send(Action::Create, node.inode, Some(name));
    }

    pub(super) const fn new(tables: &'store Tables<'store>) -> Self {
        return Self { tables };
    }

    /// Tells the daemon about `top` and everything below it, when their effective pin changed.
    pub(super) fn note_kept(
        &self,
        top: Inode,
        was_kept: bool,
    ) -> Result<(), StateError> {
        let is_kept = self.tables.local.lineage(top).or_error()?.is_kept();
        if is_kept == was_kept {
            return Ok(());
        }
        self.tables.journal.note(&self.tables.local.subtree(top).or_error()?);
        return Ok(());
    }

    /// A new name and a new folder, typed locally. The name is free.
    pub(super) fn rename(
        &self,
        inode: Inode,
        name: &LocalName,
        parent: Inode,
    ) -> Result<(), StateError> {
        self.require_folder(parent).or_error()?;
        let lineage = self.tables.local.lineage(inode).or_error()?;
        if !lineage.is_visible() || inode == ROOT_INODE {
            return Err(StateError::UnknownNode(inode));
        }
        self.require_free_name(name, parent).or_error()?;
        let node = self.tables.nodes.require(inode).or_error()?;
        let was_excluded = self
            .tables
            .excluded
            .has(node.parent_inode.unwrap_or(ROOT_INODE))
            .or_error()?;
        let is_excluded = self.tables.excluded.has(parent).or_error()?;
        match (was_excluded, is_excluded) {
            // Restoring from the desktop trash: the content may only be in the Drive trash.
            (true, false) => return Err(StateError::InTrash),
            // Moving to the desktop trash: the item goes to the Drive trash, and stays here.
            (false, true) => self.leave_drive(inode).or_error()?,
            _ => {}
        }
        let hides = self.is_excluded_in(name, parent).or_error()?;
        if hides {
            self.tables.local.place(inode, name, parent, name).or_error()?;
            self.exclude(inode, name).or_error()?;
            return self.note_kept(inode, lineage.is_kept());
        }
        let drive_name = naming::drive_name(name);
        let plain_name = plain_name_of(node.kind, &node.mime_type, &drive_name);
        self.tables.local.place(inode, name, parent, &plain_name).or_error()?;
        self.tables.excluded.include(inode).or_error()?;
        let action = action_of_place(node.file_id.as_ref());
        self.tables
            .pending
            .to_send(action, inode, Some(&drive_name))
            .or_error()?;
        self.replace_backup(inode).or_error()?;
        return self.note_kept(inode, lineage.is_kept());
    }

    /// Atomic save (`rename(temp, target)`): `source` takes the place and the item of Drive of
    /// `target`. Its content becomes a new version of the file.
    pub(super) fn replace_content(
        &self,
        source: Inode,
        target: Inode,
    ) -> Result<(), StateError> {
        self.keep_content(source).or_error()?;
        let src = self.tables.nodes.require(source).or_error()?;
        let dst = self.tables.nodes.require(target).or_error()?;
        if dst.kind != NodeKind::File || src.kind != NodeKind::File {
            return Err(StateError::UnknownNode(target));
        }
        let parent = dst.parent_inode.ok_or(StateError::UnknownNode(target)).or_error()?;
        let name = dst
            .local_name
            .clone()
            .ok_or(StateError::UnknownNode(target))
            .or_error()?;
        self.delete_on_drive(&src).or_error()?;
        self.tables.pending.hand_over(target, source).or_error()?;
        self.tables.local.link(None, source).or_error()?;
        self.tables.local.delete(target).or_error()?;
        self.tables.local.link(dst.file_id.as_ref(), source).or_error()?;
        self.tables
            .local
            .place(source, &name, parent, &dst.plain_name)
            .or_error()?;
        self.tables
            .local
            .refresh(
                to_ns(dst.created),
                source,
                NodeKind::File,
                None,
            )
            .or_error()?;
        self.tables.local.set_pin(source, dst.pin).or_error()?;
        self.tables
            .cache
            .write(
                dst.edit_base().as_ref(),
                source,
                src.size,
            )
            .or_error()?;
        self.tables.excluded.include(source).or_error()?;
        if dst.is_excluded {
            // In the desktop trash, the new file stands for the same item of Drive. A file that leaves
            // the trash stands for no other item.
            let is_in_trash = self.tables.excluded.has(parent).or_error()?;
            let trashed_id = dst
                .trashed_id
                .or_else(|| return src.trashed_id.filter(|_| return is_in_trash));
            let exclusion = Exclusion {
                has_local_work: is_in_trash && (trashed_id.is_some() || dst.edits.is_edited),
                file_id: trashed_id,
            };
            self.tables.excluded.write(&exclusion, source).or_error()?;
        }
        if dst.file_id.is_some() {
            self.tables.pending.to_send(Action::Upload, source, None).or_error()?;
        }
        return Ok(());
    }

    /// Sets the explicit pin of `inode`. Settings inside it are reset, as on Windows: pinning
    /// or freeing a folder applies to everything it contains.
    pub(super) fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), StateError> {
        let lineage = self.tables.local.lineage(inode).or_error()?;
        if !lineage.is_visible() {
            return Err(StateError::UnknownNode(inode));
        }
        self.tables.local.unpin_below(inode).or_error()?;
        self.tables.local.set_pin(inode, pin).or_error()?;
        // Below a setting that goes, the state can change when the one of `inode` does not.
        self.tables.journal.note(&self.tables.local.subtree(inode).or_error()?);
        return Ok(());
    }

    /// The user wrote the content of `inode`. The version of Drive that the edits start from is
    /// noted on the first write, to detect a conflict.
    pub(super) fn write_content(
        &self,
        inode: Inode,
        modified: SystemTime,
        size: u64,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(inode).or_error()?;
        if node.kind != NodeKind::File {
            return Err(StateError::UnknownNode(inode));
        }
        self.tables.local.set_modified(inode, to_ns(modified)).or_error()?;
        self.tables
            .cache
            .write(node.edit_base().as_ref(), inode, size)
            .or_error()?;
        self.tables.excluded.mark_written(inode).or_error()?;
        if node.file_id.is_some() {
            return self.tables.pending.to_send(Action::Upload, inode, None);
        }
        return Ok(());
    }

    /// The item of Drive of `node` goes to the Drive trash. A new item is not on Drive, unless the
    /// answer to its creation was lost. A copy in the desktop trash is deleted there already.
    fn delete_on_drive(
        &self,
        node: &Node,
    ) -> Result<(), StateError> {
        let found = self.drive_id_of(node).or_error()?;
        match found {
            None => return Ok(()),
            Some(file_id) => return self.tables.pending.to_delete(&file_id),
        }
    }

    /// The ID of `node` on Drive. A creation that got no answer has one, and gets its Drive entry.
    fn drive_id_of(
        &self,
        node: &Node,
    ) -> Result<Option<FileId>, StateError> {
        if node.file_id.is_some() {
            return Ok(node.file_id.clone());
        }
        let found = self.tables.pending.reserved_id(node.inode).or_error()?;
        let file_id = match found {
            None => return Ok(None),
            Some(file_id) => file_id,
        };
        let parent_id = self.parent_id(node).or_error()?;
        self.tables
            .drive
            .expect(&ExpectedItem {
                file_id: &file_id,
                mime_type: &node.mime_type,
                name: &node.name,
                parent_id: parent_id.as_ref(),
            })
            .or_error()?;
        return Ok(Some(file_id));
    }

    /// The item is not sent any more. An editor renames `a.txt` to `a.txt~` before it writes a new
    /// `a.txt`: the copy keeps its item of Drive for the new file ([`Self::replace_backup`]).
    fn exclude(
        &self,
        inode: Inode,
        name: &LocalName,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(inode).or_error()?;
        // What a folder has can be only on Drive: the deletion of its old folder waits for this move.
        if node.kind != NodeKind::File && node.file_id.is_some() {
            self.tables
                .pending
                .to_send(
                    Action::Move,
                    inode,
                    Some(&naming::drive_name(name)),
                )
                .or_error()?;
        }
        if node.is_excluded {
            return Ok(());
        }
        let reserved_id = self.tables.pending.reserved_id(inode).or_error()?;
        if node.file_id.is_none() && reserved_id.is_none() {
            self.tables.pending.clear(inode).or_error()?;
            return self.tables.excluded.write(&Exclusion::default(), inode);
        }
        // As local work, the content is never evicted, and a change on Drive does not replace it.
        self.keep_content(inode).or_error()?;
        return self.tables.excluded.write(&Exclusion::default(), inode);
    }

    /// The ID of the folder of `node`, when Drive has it.
    fn parent_id(
        &self,
        node: &Node,
    ) -> Result<Option<FileId>, StateError> {
        match node.parent_inode {
            None => return Ok(None),
            Some(parent) => {
                let folder = self.tables.nodes.get(parent).or_error()?;
                return Ok(folder.and_then(|found| return found.file_id));
            }
        }
    }

    /// Gives the item of Drive of a backup copy (`a.txt~`) to `inode`, the new `a.txt`: its content
    /// becomes a new version. A file that is on Drive with no local change stays itself there.
    fn replace_backup(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(inode).or_error()?;
        if node.kind != NodeKind::File {
            return Ok(());
        }
        let found = self.tables.nodes.backup_of(&node).or_error()?;
        let backup = match found {
            None => return Ok(()),
            Some(backup) => backup,
        };
        if !node.has_local_content() {
            self.delete_on_drive(&backup).or_error()?;
            return self.make_new(&backup.name, &backup);
        }
        self.delete_on_drive(&node).or_error()?;
        self.tables.pending.hand_over(backup.inode, inode).or_error()?;
        self.make_new(&backup.name, &backup).or_error()?;
        self.tables.local.link(backup.file_id.as_ref(), inode).or_error()?;
        self.tables
            .local
            .refresh(
                to_ns(backup.created),
                inode,
                NodeKind::File,
                None,
            )
            .or_error()?;
        self.tables.local.set_pin(inode, backup.pin).or_error()?;
        self.tables
            .cache
            .rebase(backup.edit_base().as_ref(), inode)
            .or_error()?;
        if backup.file_id.is_some() {
            return self.tables.pending.to_send(Action::Upload, inode, None);
        }
        return Ok(());
    }

    /// A folder that the user can see: it can receive an item.
    fn require_folder(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        let folder = self.tables.nodes.require(inode).or_error()?;
        let is_visible = self.tables.local.lineage(inode).or_error()?.is_visible();
        if folder.kind == NodeKind::Directory && is_visible {
            return Ok(());
        }
        return Err(StateError::UnknownNode(inode));
    }

    fn require_free_name(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> Result<(), StateError> {
        let is_taken = self.tables.local.is_name_taken(name, parent).or_error()?;
        if is_taken {
            return Err(StateError::NameTaken);
        }
        return Ok(());
    }
}

/// An entry that goes to the desktop trash.
struct LeavingEntry {
    exclusion: Exclusion,
    inode: Inode,
}

/// The name of an item in a folder where no other one has it.
pub(super) fn plain_name_of(
    kind: NodeKind,
    mime_type: &MimeType,
    name: &DriveName,
) -> LocalName {
    let extension = (kind == NodeKind::GoogleDoc).then(|| return google_doc_extension(mime_type));
    return naming::base_name(name, extension);
}

/// What sends a new name or a new folder: the creation has them too, when Drive has no item.
const fn action_of_place(file_id: Option<&FileId>) -> Action {
    match file_id {
        None => return Action::Create,
        Some(_) => return Action::Move,
    }
}
