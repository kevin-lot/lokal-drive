//! The items written since the last reading, for the signals of the daemon.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::mem;
use std::sync::Arc;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::Params;
use tokio::sync::Notify;

use super::failure::StateError;
use super::values::Inode;

#[derive(Default)]
pub(super) struct Journal {
    inodes: RefCell<BTreeSet<Inode>>,
    /// Wakes the reader of the journal.
    waker: Option<Arc<Notify>>,
}

impl Journal {
    pub(super) fn note(
        &self,
        inodes: &[Inode],
    ) {
        if inodes.is_empty() {
            return;
        }
        self.inodes.borrow_mut().extend(inodes);
        match &self.waker {
            None => {}
            Some(waker) => waker.notify_one(),
        }
    }

    pub(super) fn take(&self) -> Vec<Inode> {
        return mem::take(&mut *self.inodes.borrow_mut()).into_iter().collect();
    }

    pub(super) fn wake(
        &mut self,
        waker: Arc<Notify>,
    ) {
        self.waker = Some(waker);
    }

    /// Runs a write, and notes the inodes of its rows. Gives their number.
    pub(super) fn write<P>(
        &self,
        conn: &Connection,
        sql: &str,
        values: P,
    ) -> Result<usize, StateError>
    where
        P: Params,
    {
        let mut stmt = conn.prepare_cached(&format!("{sql} RETURNING inode")).or_error()?;
        let rows = stmt.query_map(values, |row| return row.get(0)).or_error()?;
        let inodes: Vec<Inode> = rows.collect::<rusqlite::Result<_>>().or_error()?;
        self.note(&inodes);
        return Ok(inodes.len());
    }
}
