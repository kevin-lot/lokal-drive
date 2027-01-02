//! What Drive gives: its changes, and its answers to the changes of this device.

use lokaldrive_exit::OrError as _;

use super::SettledDoubt;
use super::drive_entry::ExpectedItem;
use super::effects::ApplyOutcome;
use super::effects::Invalidation;
use super::excluded_entry::Exclusion;
use super::failure::Roots;
use super::failure::StateError;
use super::local_entry::NewEntry;
use super::local_entry::SUBTREE;
use super::node::Node;
use super::pending_change::Action;
use super::tables::Tables;
use super::user_actions::UserActions;
use super::user_actions::plain_name_of;
use super::values::Inode;
use super::values::ROOT_INODE;
use super::values::WriteNumber;
use super::values::to_ns;
use crate::api::NodeKind;
use crate::api::RemoteChange;
use crate::api::RemoteItem;
use crate::naming;
use crate::naming::LocalName;
use crate::values::ContentKey;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::values::MimeType;

/// SQL query: whether `?1` or anything below it has something that only this device has: a new item, a
/// content, or an item that the user moved there from another folder.
const HAS_LOCAL_WORK: &str = "SELECT EXISTS (SELECT 1 FROM sub JOIN excluded_entry USING (inode)) \
     OR EXISTS (SELECT 1 FROM sub JOIN pending_change p USING (inode) WHERE p.action IN ('create', 'upload')) \
     OR EXISTS (SELECT 1 FROM sub JOIN pending_change p USING (inode) JOIN local_entry l USING (inode) \
         JOIN drive_entry d ON d.drive_file_id = l.drive_file_id WHERE p.action = 'move' AND p.inode != ?1 \
         AND NOT EXISTS (SELECT 1 FROM local_entry f JOIN sub s ON s.inode = f.inode \
             WHERE f.drive_file_id = d.drive_parent_id))";

pub(super) struct DriveStates<'store> {
    /// A state of Drive that meets local work does what the user would do: it keeps it.
    actions: UserActions<'store>,
    tables: &'store Tables<'store>,
}

impl<'store> DriveStates<'store> {
    /// The one entry of a state that Drive gives, whoever read it. A state older than the one of the
    /// store changes nothing: the answers of Drive do not come in the order of its changes.
    pub(super) fn apply_change(
        &self,
        change: &RemoteChange,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        match change.state().1 {
            None => {}
            Some(item) => {
                let is_outdated = self.tables.drive.is_outdated(item).or_error()?;
                if is_outdated {
                    return Ok(());
                }
                let is_doubtful = !item.trashed && self.is_doubtful(&item.id).or_error()?;
                if is_doubtful {
                    return self.tables.drive.mark_doubtful(&item.id);
                }
            }
        }
        return self.apply_state(change, outcome);
    }

    /// Applies each change apart. A change that fails is undone alone and left out, with a warning:
    /// the change log would give the same batch again at each poll. The next full resync tries it again.
    pub(super) fn apply_each<T>(
        &self,
        action: fn(&Self, &T, &mut ApplyOutcome) -> Result<(), StateError>,
        changes: &[T],
        id: fn(&T) -> &FileId,
    ) -> Result<ApplyOutcome, StateError> {
        let mut outcome = ApplyOutcome::default();
        for change in changes {
            self.tables.conn.execute_batch("SAVEPOINT change").or_error()?;
            let mut applied = ApplyOutcome::default();
            match action(self, change, &mut applied) {
                Err(error) => {
                    tracing::warn!(
                        file_id = %id(change),
                        "a remote change is left out: {error}"
                    );
                    self.tables
                        .conn
                        .execute_batch("ROLLBACK TO change; RELEASE change")
                        .or_error()?;
                    continue;
                }
                Ok(()) => {}
            }
            self.tables.conn.execute_batch("RELEASE change").or_error()?;
            outcome.merge(applied);
        }
        return Ok(outcome);
    }

    /// Checks that the store is the one of the account `root_id`. An empty store becomes its store.
    pub(super) fn ensure_root(
        &self,
        root_id: &FileId,
    ) -> Result<(), StateError> {
        let stored = self.tables.state.root_id().or_error()?;
        match stored {
            None => {
                self.tables
                    .drive
                    .expect(&ExpectedItem {
                        file_id: root_id,
                        mime_type: &MimeType::FOLDER,
                        name: &DriveName::new(""),
                        parent_id: None,
                    })
                    .or_error()?;
                self.tables.local.insert_root(root_id).or_error()?;
                return self.tables.state.start(root_id);
            }
            Some(known) if known == *root_id => return Ok(()),
            Some(known) => {
                return Err(StateError::RootMismatch(Roots {
                    actual: root_id.clone(),
                    stored: known,
                }));
            }
        }
    }

    /// Drive has the item `file_id` in its trash, in the state `version`. An older state, that a poll
    /// read before, does not bring the item back.
    pub(super) fn finish_deletion(
        &self,
        file_id: &FileId,
        version: Option<DriveVersion>,
    ) -> Result<(), StateError> {
        self.tables.pending.finish_deletion(file_id).or_error()?;
        self.tables.drive.mark_trashed(file_id, version).or_error()?;
        if version.is_none() {
            return self.tables.drive.forget(file_id);
        }
        return Ok(());
    }

    /// Drive has the new name and the new folder of `inode`, unless the user changed them meanwhile.
    /// Gives `None`, and records nothing, when the store has a newer state of the item.
    pub(super) fn finish_move(
        &self,
        inode: Inode,
        item: &RemoteItem,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        let is_outdated = self.tables.drive.is_outdated(item).or_error()?;
        if is_outdated {
            return Ok(None);
        }
        let mut outcome = ApplyOutcome::default();
        let found = self.tables.nodes.get(inode).or_error()?;
        let node = match found.filter(|node| return node.file_id.as_ref() == Some(&item.id)) {
            // Deleted or replaced during the request: only the state of Drive changes.
            None => {
                self.tables.drive.write_known(item).or_error()?;
                return Ok(Some(outcome));
            }
            Some(node) => node,
        };
        let is_there = self.is_place_of(item, &node).or_error()?;
        if is_there {
            self.tables.pending.finish(Action::Move, inode).or_error()?;
        }
        self.upsert(item, &mut outcome).or_error()?;
        return Ok(Some(outcome));
    }

    /// Drive has the item and the content of `sent.inode`. A write since then stays to send. An atomic
    /// save can give the item of Drive to another entry during the request.
    /// Gives `None`, and records nothing, when the store has a newer state: another device changed the
    /// item. The caller then reads it again, and gives it in `sent.now`.
    pub(super) fn finish_upload(
        &self,
        sent: &SentItem<'_>,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        let SentItem {
            inode: sent_inode,
            item,
            now,
            write_number,
        } = *sent;
        let known = now.map_or(Some(item), |newer| {
            return newer.state().1;
        });
        let is_outdated = match known {
            None => false,
            Some(state) => self.tables.drive.is_outdated(state).or_error()?,
        };
        if is_outdated {
            return Ok(None);
        }
        let mut outcome = ApplyOutcome::default();
        let node = match self.sent_node(&item.id).or_error()? {
            // Deleted while the request was in flight: its deletion waits.
            None => return Ok(Some(outcome)),
            Some(node) => node,
        };
        let inode = node.inode;
        let last_number = self.tables.cache.write_number(inode).or_error()?;
        // A backup copy keeps its content here.
        let is_changed = node.is_excluded || inode != sent_inode || last_number != write_number;
        let is_edited = node.kind == NodeKind::File && is_changed;
        // Created, renamed or moved here: a place that the user chose, and that Drive never had.
        let is_there = self.is_place_of(item, &node).or_error()?
            || match known {
                None => false,
                Some(state) => self.is_place_of(state, &node).or_error()?,
            };
        let to_move = (node.edits.is_new || node.edits.is_moved) && !is_there;

        self.tables.drive.write(item).or_error()?;
        self.tables.local.link(Some(&item.id), inode).or_error()?;
        self.tables.pending.clear(inode).or_error()?;
        if to_move {
            self.tables
                .pending
                .to_send(Action::Move, inode, Some(&node.name))
                .or_error()?;
        }
        self.tables
            .cache
            .rebase(item.content_key().as_ref(), inode)
            .or_error()?;
        if is_edited {
            self.tables.pending.to_send(Action::Upload, inode, None).or_error()?;
        }
        if !is_edited {
            self.tables.local.set_modified(inode, to_ns(item.modified)).or_error()?;
        }
        match now {
            None => self.upsert(item, &mut outcome).or_error()?,
            Some(newer) => self.apply_change(newer, &mut outcome).or_error()?,
        }
        return Ok(Some(outcome));
    }

    pub(super) const fn new(tables: &'store Tables<'store>) -> Self {
        return Self {
            actions: UserActions::new(tables),
            tables,
        };
    }

    /// Notes the content `sent_md5` that goes to the item `file_id`, and the version that it replaces.
    pub(super) fn note_upload(
        &self,
        base_key: Option<&ContentKey>,
        file_id: &FileId,
        sent_md5: Md5Sum,
    ) -> Result<(), StateError> {
        match self.sent_node(file_id).or_error()? {
            None => return Ok(()),
            Some(node) => {
                self.tables.cache.rebase(base_key, node.inode).or_error()?;
                return self.tables.pending.note_sent(node.inode, sent_md5);
            }
        }
    }

    /// The entry of the item `file_id`, that Drive has or gets from this device.
    pub(super) fn sent_node(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Node>, StateError> {
        let created = self.tables.pending.reserved_by(file_id).or_error()?;
        match created {
            None => return self.tables.nodes.by_file_id(file_id),
            Some(inode) => return self.tables.nodes.get(inode),
        }
    }

    /// Applies a state read again, and ends its doubt. The doubt stays when the item is deleted again
    /// meanwhile, or when Drive still gives a state from before the deletion.
    pub(super) fn settle_doubt(
        &self,
        doubt: &SettledDoubt,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let is_waiting = self.tables.pending.is_deletion_waiting(&doubt.file_id).or_error()?;
        let is_outdated = match doubt.change.as_ref().and_then(|change| return change.state().1) {
            None => false,
            Some(item) => self.tables.drive.is_outdated(item).or_error()?,
        };
        if is_waiting || is_outdated {
            return Ok(());
        }
        self.tables.drive.settle(&doubt.file_id).or_error()?;
        match &doubt.change {
            None => return Ok(()),
            Some(change) => return self.apply_state(change, outcome),
        }
    }

    /// Shows a detached node at the root of My Drive, where the user can see it.
    pub(super) fn show_at_root(
        &self,
        node: &Node,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        self.tables
            .local
            .show(
                node.inode,
                outcome,
                ROOT_INODE,
                &node.plain_name,
            )
            .or_error()?;
        return self.actions.note_kept(node.inode, false);
    }

    /// The local edits of `inode` become a new file named `name`, next to the original `remote` of Drive.
    /// Gives `None`, and records nothing, when the store has a newer state of the original.
    pub(super) fn split_conflict(
        &self,
        name: &LocalName,
        inode: Inode,
        remote: &RemoteItem,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        let is_outdated = self.tables.drive.is_outdated(remote).or_error()?;
        if is_outdated {
            return Ok(None);
        }
        let node = self.tables.nodes.require(inode).or_error()?;
        let mut outcome = ApplyOutcome::default();
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        outcome.leave(node.local_name.as_ref(), Some(parent));
        let drive_name = naming::drive_name(name);
        let plain_name = plain_name_of(node.kind, &node.mime_type, &drive_name);
        self.actions.make_new(&drive_name, &node).or_error()?;
        self.tables.local.unplace(inode, &plain_name).or_error()?;
        self.tables
            .local
            .show(inode, &mut outcome, parent, &plain_name)
            .or_error()?;
        self.actions.note_kept(inode, node.pinned).or_error()?;
        self.apply_change(
            &RemoteChange::Changed(remote.clone()),
            &mut outcome,
        )
        .or_error()?;
        return Ok(Some(outcome));
    }

    /// Inserts or updates an item, assigning or keeping its local name.
    pub(super) fn upsert(
        &self,
        item: &RemoteItem,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let root_id = self.tables.state.root_id().or_error()?;
        if root_id.as_ref() == Some(&item.id) {
            return Ok(());
        }
        self.take_back_from_desktop_trash(&item.id, outcome).or_error()?;
        let known = self.tables.nodes.by_file_id(&item.id).or_error()?;
        self.tables.drive.write(item).or_error()?;
        // Its creation got no answer: the uploader finds it at its next try, with the content.
        let is_expected = self.tables.pending.reserved_by(&item.id).or_error()?.is_some();
        if is_expected {
            return Ok(());
        }
        let parent = self.folder_for(item, known.as_ref()).or_error()?;
        let incoming = Incoming {
            item,
            kind: item.kind(),
            parent_inode: parent,
            plain_name: plain_name_of(item.kind(), &item.mime_type, &item.name),
        };
        let inode = match &known {
            None => self.insert_new(&incoming, outcome).or_error()?,
            Some(node) => self.update_known(&incoming, node, outcome).or_error()?,
        };
        if incoming.kind == NodeKind::Directory {
            return self.adopt_orphans(inode, &item.id, outcome);
        }
        return Ok(());
    }

    /// Attaches detached entries whose folder on Drive is the given one, oldest first.
    fn adopt_orphans(
        &self,
        folder: Inode,
        folder_id: &FileId,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        for orphan in self.tables.local.orphans_of(folder_id).or_error()? {
            // Never under itself: a loop (see `folder_for`).
            let is_inside = self.tables.local.lineage(folder).or_error()?.has(orphan.inode);
            if is_inside {
                continue;
            }
            self.tables
                .local
                .show(
                    orphan.inode,
                    outcome,
                    folder,
                    &orphan.plain_name,
                )
                .or_error()?;
            self.actions.note_kept(orphan.inode, false).or_error()?;
        }
        return Ok(());
    }

    /// Applies a state that is not older than the store, and that is not a doubt.
    fn apply_state(
        &self,
        change: &RemoteChange,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let (file_id, state) = change.state();
        match state {
            None => {
                self.remove(file_id, None, outcome).or_error()?;
                return self.tables.drive.forget(file_id);
            }
            Some(item) if item.trashed => return self.remove(file_id, Some(item), outcome),
            Some(item) => return self.upsert(item, outcome),
        }
    }

    /// Drive can report only the folder that comes back. An item in it is to read again when its
    /// content here is an older one, when its state is not known, or when it has its own deletion.
    fn doubt_if_unknown(
        &self,
        file_id: &FileId,
        node: &Node,
    ) -> Result<(), StateError> {
        let is_deleted =
            self.tables.drive.is_trashed(file_id).or_error()? || self.tables.pending.is_deleted(file_id).or_error()?;
        let is_old = node.drive_key.is_some() && !node.is_cached();
        if is_deleted || is_old || node.version.is_none() {
            return self.tables.drive.mark_doubtful(file_id);
        }
        return Ok(());
    }

    /// The local folder that receives `item`. `None`: not known yet, the item is detached until it comes.
    fn folder_for(
        &self,
        item: &RemoteItem,
        known: Option<&Node>,
    ) -> Result<Option<Inode>, StateError> {
        let found = match item.parents.first() {
            None => return Ok(None),
            Some(parent_id) => self.tables.local.folder_of(parent_id).or_error()?,
        };
        let parent = match found {
            None => return Ok(None),
            Some(parent) => parent,
        };
        // A folder moved into its own subfolder waits detached until `adopt_orphans` finds its parent.
        // Drive lists each item once, at its last change. A loop would make the queries run for ever.
        let lineage = self.tables.local.lineage(parent).or_error()?;
        if known.is_some_and(|node| return lineage.has(node.inode)) {
            return Ok(None);
        }
        return Ok(Some(parent));
    }

    /// Deletes a local entry and everything under it, with their cached contents.
    fn forget_subtree(
        &self,
        outcome: &mut ApplyOutcome,
        top: Inode,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(top).or_error()?;
        outcome.leave(
            node.local_name.as_ref(),
            node.parent_inode,
        );
        let contents = self.tables.cache.in_subtree(top).or_error()?;
        outcome
            .dropped_blobs
            .extend(contents.iter().map(|content| return content.inode));
        for inode in self.tables.local.subtree(top).or_error()? {
            outcome.invalidate(Invalidation::Inode(inode));
        }
        return self.tables.local.delete(top);
    }

    /// Forgets the `.trashinfo` of the item `name` of the desktop trash folder `files`.
    fn forget_trash_info(
        &self,
        files: Inode,
        name: &LocalName,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let found = self.tables.local.trash_info_of(files, name).or_error()?;
        match found {
            None => return Ok(()),
            Some(info) => return self.forget_subtree(outcome, info),
        }
    }

    /// Whether `top` or anything below it has something that only this device has.
    fn has_local_work(
        &self,
        top: Inode,
    ) -> Result<bool, StateError> {
        return self
            .tables
            .conn
            .prepare_cached(&format!("{SUBTREE} {HAS_LOCAL_WORK}"))
            .or_error()?
            .query_row([top], |row| return row.get(0))
            .map_err(Into::into);
    }

    /// An item seen for the first time.
    fn insert_new(
        &self,
        incoming: &Incoming<'_>,
        outcome: &mut ApplyOutcome,
    ) -> Result<Inode, StateError> {
        let item = incoming.item;
        let inode = self
            .tables
            .local
            .insert(&NewEntry {
                created_ns: to_ns(item.created),
                file_id: Some(&item.id),
                kind: incoming.kind,
                modified_ns: to_ns(item.modified),
                plain_name: &incoming.plain_name,
            })
            .or_error()?;
        match incoming.parent_inode {
            None => {}
            Some(parent) => {
                self.tables
                    .local
                    .show(
                        inode,
                        outcome,
                        parent,
                        &incoming.plain_name,
                    )
                    .or_error()?;
            }
        }
        return Ok(inode);
    }

    /// Whether a state of `file_id` is to read again: its deletion is not sent, or its copy is in the
    /// desktop trash. The state can be the one from before the deletion.
    fn is_doubtful(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        let is_deleted = self.tables.pending.is_deleted(file_id).or_error()?;
        if is_deleted {
            return Ok(true);
        }
        let copy = self.tables.excluded.trash_copy_of(file_id).or_error()?;
        return Ok(copy.is_some());
    }

    /// Whether `state` has the name and the folder that `node` has here.
    fn is_place_of(
        &self,
        state: &RemoteItem,
        node: &Node,
    ) -> Result<bool, StateError> {
        let folder = match node.parent_inode {
            None => None,
            Some(parent) => self.tables.nodes.get(parent).or_error()?,
        };
        let parent_id = folder.and_then(|found| return found.file_id);
        return Ok(node.name == state.name && parent_id.as_ref() == state.parents.first());
    }

    /// [`Self::keep_content`] for the contents open for writing in `top` and below it.
    fn keep_opened(
        &self,
        top: Inode,
    ) -> Result<(), StateError> {
        for inode in self.tables.holds.opened_inodes() {
            let is_inside = self.tables.local.lineage(inode).or_error()?.has(top);
            if is_inside {
                self.actions.keep_content(inode).or_error()?;
            }
        }
        return Ok(());
    }

    /// Removes an item, in the Drive trash (`trashed`) or gone; the children of a removed folder become
    /// detached, ready to be adopted again if the folder comes back (e.g. restored from the trash).
    fn remove(
        &self,
        file_id: &FileId,
        trashed: Option<&RemoteItem>,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let root_id = self.tables.state.root_id().or_error()?;
        if root_id.as_ref() == Some(file_id) {
            return Ok(());
        }
        match trashed {
            None => self.tables.drive.mark_trashed(file_id, None).or_error()?,
            Some(item) => self.tables.drive.write_known(item).or_error()?,
        }
        let node = match self.tables.nodes.by_file_id(file_id).or_error()? {
            None => return Ok(()),
            Some(node) => node,
        };
        self.keep_opened(node.inode).or_error()?;
        // Removed on Drive while holding local work: keep it, it will be uploaded as new.
        let has_local_work = self.has_local_work(node.inode).or_error()?;
        if has_local_work {
            tracing::warn!(
                name = node.name.as_str(),
                "removed on Drive with local changes: keeping it"
            );
            self.actions.make_new(&node.name, &node).or_error()?;
            // No folder can receive it on Drive: the user finds it at the root.
            if node.parent_inode.is_none() {
                return self.show_at_root(&node, outcome);
            }
            return Ok(());
        }
        outcome.leave(
            node.local_name.as_ref(),
            node.parent_inode,
        );
        for child in self.tables.local.detach_children(node.inode).or_error()? {
            self.actions.note_kept(child, node.pinned).or_error()?;
        }
        let contents = self.tables.cache.in_subtree(node.inode).or_error()?;
        outcome
            .dropped_blobs
            .extend(contents.iter().map(|content| return content.inode));
        outcome.invalidate(Invalidation::Inode(node.inode));
        return self.tables.local.delete(node.inode);
    }

    fn show_in(
        &self,
        incoming: &Incoming<'_>,
        inode: Inode,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        match incoming.parent_inode {
            None => return Ok(()),
            Some(parent) => {
                return self.tables.local.show(
                    inode,
                    outcome,
                    parent,
                    &incoming.plain_name,
                );
            }
        }
    }

    /// Ends the exclusion of one entry of a folder that comes back.
    fn take_back(
        &self,
        exclusion: &Exclusion,
        inode: Inode,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let node = self.tables.nodes.require(inode).or_error()?;
        match &exclusion.file_id {
            None if exclusion.has_local_work => return self.take_back_new(&node),
            None => return self.forget_subtree(outcome, inode),
            Some(file_id) => {
                self.tables.excluded.include(inode).or_error()?;
                self.tables.local.link(Some(file_id), inode).or_error()?;
                if exclusion.has_local_work && node.kind == NodeKind::File {
                    return self.tables.pending.to_send(Action::Upload, inode, None);
                }
                return self.doubt_if_unknown(file_id, &node);
            }
        }
    }

    /// An item restored from the Drive trash: its copy in the desktop trash becomes the Drive item.
    /// The local work inside stays, and goes to Drive. Its `.trashinfo` goes, and the items made in the
    /// desktop trash go too.
    fn take_back_from_desktop_trash(
        &self,
        file_id: &FileId,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StateError> {
        let top = match self.tables.excluded.trash_copy_of(file_id).or_error()? {
            None => return Ok(()),
            Some(top) => top,
        };
        let copy = self.tables.nodes.require(top).or_error()?;
        match (copy.parent_inode, &copy.local_name) {
            (None, _) | (_, None) => {}
            (Some(files), Some(name)) => self.forget_trash_info(files, name, outcome).or_error()?,
        }
        for inode in self.tables.local.subtree(top).or_error()? {
            match self.tables.excluded.get(inode).or_error()? {
                // Already gone with a folder made here.
                None => {}
                Some(exclusion) => {
                    self.take_back(&exclusion, inode, outcome).or_error()?;
                }
            }
        }
        // The state of the top is the one that comes now.
        return self.tables.drive.settle(file_id);
    }

    /// A new item that went to the desktop trash with its folder: it is to send again.
    fn take_back_new(
        &self,
        node: &Node,
    ) -> Result<(), StateError> {
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        let is_excluded = match &node.local_name {
            None => false,
            Some(name) => self.actions.is_excluded_in(name, parent).or_error()?,
        };
        if is_excluded {
            return self.tables.excluded.write(&Exclusion::default(), node.inode);
        }
        self.tables.excluded.include(node.inode).or_error()?;
        return self.tables.pending.to_send(
            Action::Create,
            node.inode,
            Some(&naming::drive_name(&node.plain_name)),
        );
    }

    /// An item already known: renamed, moved or edited on Drive, unless local changes wait.
    fn update_known(
        &self,
        incoming: &Incoming<'_>,
        old: &Node,
        outcome: &mut ApplyOutcome,
    ) -> Result<Inode, StateError> {
        let inode = old.inode;
        let item = incoming.item;
        // Pending local renames and moves win over remote ones. A backup copy keeps its local name too.
        let keeps_place = old.edits.is_moved || old.is_excluded;
        let is_relocated =
            !keeps_place && (old.parent_inode != incoming.parent_inode || old.plain_name != incoming.plain_name);
        // Pending local content wins: keep its time, only track the remote state.
        let modified_ns = (!old.has_local_content()).then(|| return to_ns(item.modified));
        self.tables
            .local
            .refresh(
                to_ns(item.created),
                inode,
                incoming.kind,
                modified_ns,
            )
            .or_error()?;
        if is_relocated {
            outcome.leave(
                old.local_name.as_ref(),
                old.parent_inode,
            );
            self.tables.local.unplace(inode, &incoming.plain_name).or_error()?;
            self.show_in(incoming, inode, outcome).or_error()?;
            self.actions.note_kept(inode, old.pinned).or_error()?;
        }
        let new = self.tables.nodes.require(inode).or_error()?;
        let is_changed = new.size != old.size || new.modified != old.modified || new.content_key() != old.content_key();
        if is_changed && !old.has_local_content() {
            outcome.invalidate(Invalidation::Inode(inode));
        }
        return Ok(inode);
    }
}

/// What Drive has now after the request of `inode`.
#[derive(Clone, Copy)]
pub(super) struct SentItem<'item> {
    pub inode: Inode,
    pub item: &'item RemoteItem,
    /// The state of now, when it is newer than the answer.
    pub now: Option<&'item RemoteChange>,
    /// The write that the request sent.
    pub write_number: Option<WriteNumber>,
}

/// An item of Drive, and its place in the folder.
struct Incoming<'item> {
    item: &'item RemoteItem,
    kind: NodeKind,
    /// `None` while the parent folder is unknown: detached until it arrives.
    parent_inode: Option<Inode>,
    plain_name: LocalName,
}
