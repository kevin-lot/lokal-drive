//! The items of Drive that the requests at work use. The store knows a new place only after the answer, so
//! a deletion must look here too.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::store::values::Inode;
use crate::values::FileId;

/// The requests of the creations, the contents and the moves, one for each entry.
#[derive(Default)]
pub(super) struct InUse {
    requests: HashMap<Inode, Request>,
}

impl InUse {
    /// The request of `inode` puts the item into `folder`.
    pub(super) fn add_folder(
        &mut self,
        folder: &FileId,
        inode: Inode,
    ) {
        self.requests.entry(inode).or_default().folders.insert(folder.clone());
    }

    /// The request of `inode` ended. Without an answer, Drive can still have done it: its items stay in use
    /// until the next one.
    pub(super) fn end(
        &mut self,
        inode: Inode,
        is_answered: bool,
    ) {
        if is_answered {
            self.requests.remove(&inode);
            return;
        }
        self.requests.entry(inode).or_default().is_running = false;
    }

    /// The items of all the requests, and the folders that get them.
    pub(super) fn items(&self) -> Vec<FileId> {
        return self
            .requests
            .values()
            .flat_map(|request| return request.folders.iter().chain(&request.item).cloned())
            .collect();
    }

    pub(super) fn remove(
        &mut self,
        inode: Inode,
    ) {
        self.requests.remove(&inode);
    }

    pub(super) fn running(&self) -> Vec<RunningItem> {
        return self
            .requests
            .iter()
            .filter(|(_, request)| return request.is_running)
            .filter_map(|(inode, request)| {
                return request.item.clone().map(|file_id| {
                    return RunningItem { file_id, inode: *inode };
                });
            })
            .collect();
    }

    /// The creation of `inode` uses the ID `file_id`.
    pub(super) fn set_item(
        &mut self,
        file_id: &FileId,
        inode: Inode,
    ) {
        self.requests.entry(inode).or_default().item = Some(file_id.clone());
    }

    /// `file_id`: the item, when Drive can have it already.
    pub(super) fn start(
        &mut self,
        inode: Inode,
        file_id: Option<&FileId>,
    ) {
        let request = self.requests.entry(inode).or_default();
        request.is_running = true;
        request.item = file_id.cloned();
    }

    /// The entries whose last request got no answer.
    pub(super) fn unanswered(&self) -> Vec<Inode> {
        return self
            .requests
            .iter()
            .filter(|(_, request)| return !request.is_running)
            .map(|(inode, _)| return *inode)
            .collect();
    }
}

/// An item of Drive that a request changes now.
pub(super) struct RunningItem {
    pub file_id: FileId,
    /// The entry that had the item at the start of the request.
    pub inode: Inode,
}

#[derive(Default)]
struct Request {
    folders: HashSet<FileId>,
    is_running: bool,
    item: Option<FileId>,
}
