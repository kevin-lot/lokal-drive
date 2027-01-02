//! The items of Drive that the requests at work use. The store knows a new place only after the answer, so
//! a deletion must look here too.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::store::values::Inode;
use crate::values::FileId;

/// The requests of the creations, the contents and the moves, one for each item.
#[derive(Default)]
pub(super) struct InUse {
    requests: HashMap<Inode, Request>,
}

impl InUse {
    /// The request of `inode` also uses `file_id`: the item, or the folder that gets it.
    pub(super) fn add(
        &mut self,
        file_id: &FileId,
        inode: Inode,
    ) {
        self.requests.entry(inode).or_default().items.insert(file_id.clone());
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

    pub(super) fn items(&self) -> Vec<FileId> {
        return self
            .requests
            .values()
            .flat_map(|request| return request.items.iter().cloned())
            .collect();
    }

    pub(super) fn remove(
        &mut self,
        inode: Inode,
    ) {
        self.requests.remove(&inode);
    }

    pub(super) fn start(
        &mut self,
        inode: Inode,
    ) {
        self.requests.entry(inode).or_default().is_running = true;
    }

    /// The items whose last request got no answer.
    pub(super) fn unanswered(&self) -> Vec<Inode> {
        return self
            .requests
            .iter()
            .filter(|(_, request)| return !request.is_running)
            .map(|(inode, _)| return *inode)
            .collect();
    }
}

#[derive(Default)]
struct Request {
    is_running: bool,
    items: HashSet<FileId>,
}
