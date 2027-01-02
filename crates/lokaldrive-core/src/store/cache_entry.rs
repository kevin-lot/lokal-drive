//! The table `cache_entry`: the contents that are on the disk.

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Row;
use rusqlite::params;

use super::failure::StateError;
use super::journal::Journal;
use super::local_entry::SUBTREE;
use super::node::KEPT;
use super::values::Inode;
use super::values::WriteNumber;
use super::values::WriteTime;
use super::values::now_ns;
use crate::values::ContentKey;

/// SQL condition on `c`: Drive has the content too, so the cache can delete it.
const SENT: &str = "NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = c.inode) AND NOT EXISTS \
     (SELECT 1 FROM pending_change p WHERE p.inode = c.inode AND p.action IN ('create', 'upload'))";

/// A content on the disk, for eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedEntry {
    pub inode: Inode,
    pub size: u64,
}

impl CachedEntry {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            inode: row.get(0).or_error()?,
            size: row.get(1).or_error()?,
        });
    }
}

pub(super) struct CacheEntries<'store> {
    conn: &'store Connection,
    journal: &'store Journal,
}

impl<'store> CacheEntries<'store> {
    /// The disk has the content `drive_key` of Drive.
    pub(super) fn download(
        &self,
        inode: Inode,
        drive_key: &ContentKey,
        size: u64,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO cache_entry (inode, drive_key, size, last_access) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (inode) DO UPDATE SET drive_key = excluded.drive_key, size = excluded.size, \
                 last_access = excluded.last_access",
                params![inode, drive_key, size, now_ns()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The contents that the cache can delete, least recently used first.
    pub(super) fn evictable(&self) -> Result<Vec<CachedEntry>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {KEPT} SELECT c.inode, c.size FROM cache_entry c \
                 WHERE c.inode NOT IN kept AND {SENT} ORDER BY c.last_access, c.inode"
            ))
            .or_error()?;
        let rows = stmt.query_map([], CachedEntry::from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    pub(super) fn forget(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "DELETE FROM cache_entry WHERE inode = ?1",
                [inode],
            )
            .or_error()?;
        return Ok(());
    }

    /// The contents of `inode` and of everything below it.
    pub(super) fn in_subtree(
        &self,
        inode: Inode,
    ) -> Result<Vec<CachedEntry>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{SUBTREE} SELECT c.inode, c.size FROM cache_entry c JOIN sub USING (inode) ORDER BY c.inode"
            ))
            .or_error()?;
        let rows = stmt.query_map([inode], CachedEntry::from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    pub(super) const fn new(
        conn: &'store Connection,
        journal: &'store Journal,
    ) -> Self {
        return Self { conn, journal };
    }

    /// The content comes from the version `drive_key` of Drive. `None`: Drive never had it.
    pub(super) fn rebase(
        &self,
        drive_key: Option<&ContentKey>,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE cache_entry SET drive_key = ?2, last_access = ?3 WHERE inode = ?1",
                params![inode, drive_key, now_ns()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The empty content of a new file.
    pub(super) fn start(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO cache_entry (inode, size, last_access, last_write) VALUES (?1, 0, ?2, ?3)",
                params![inode, now_ns(), WriteTime::now()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The only write out of the journal: the time of access changes no state and no status.
    /// Each open of a file calls it, and must not make the daemon send events.
    pub(super) fn touch(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached("UPDATE cache_entry SET last_access = ?2 WHERE inode = ?1")
            .or_error()?
            .execute(params![inode, now_ns()])
            .or_error()?;
        return Ok(());
    }

    /// The bytes of all the contents.
    pub(super) fn usage(&self) -> Result<u64, StateError> {
        return self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(size), 0) FROM cache_entry",
                [],
                |row| return row.get(0),
            )
            .map_err(Into::into);
    }

    /// The user wrote the content. `drive_key`: the version of Drive that the write replaces.
    pub(super) fn write(
        &self,
        drive_key: Option<&ContentKey>,
        inode: Inode,
        size: u64,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO cache_entry (inode, drive_key, size, last_access, last_write, write_number) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 1) ON CONFLICT (inode) DO UPDATE SET drive_key = excluded.drive_key, \
                 size = excluded.size, last_write = excluded.last_write, write_number = write_number + 1",
                params![
                    inode,
                    drive_key,
                    size,
                    now_ns(),
                    WriteTime::now()
                ],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn write_number(
        &self,
        inode: Inode,
    ) -> Result<Option<WriteNumber>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT write_number FROM cache_entry WHERE inode = ?1")
            .or_error()?
            .query_row([inode], |row| return row.get(0))
            .optional()
            .map_err(Into::into);
    }
}
