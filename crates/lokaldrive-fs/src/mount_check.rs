//! Runtime check that this user can mount a FUSE filesystem and read through it.
//!
//! Used by `lokaldrive doctor`. It mounts a throwaway filesystem exposing one file served by
//! the daemon, reads it back through the kernel, and unmounts.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::time::{Duration, SystemTime};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, INodeNo, LockOwner, MountOption,
    OpenFlags, ReplyAttr, ReplyData, ReplyEntry, Request,
};

const FILE_NAME: &str = "check";
const FILE_INO: INodeNo = INodeNo(2);
const PAYLOAD: &[u8] = b"lokaldrive FUSE mount check\n";
const TTL: Duration = Duration::ZERO;

/// Why FUSE is unusable for this user.
#[derive(Debug, thiserror::Error)]
pub enum MountCheckError {
    #[error("cannot mount a FUSE filesystem: {0} (is the fuse3 package installed?)")]
    Mount(#[source] io::Error),
    #[error("cannot read through the FUSE mount: {0}")]
    Read(#[source] io::Error),
    #[error("data read through the FUSE mount is corrupted")]
    DataMismatch,
    #[error("cannot unmount the FUSE filesystem: {0}")]
    Unmount(#[source] io::Error),
    #[error("cannot prepare the check directory: {0}")]
    Setup(#[from] io::Error),
}

struct CheckFs {
    uid: u32,
    gid: u32,
    mounted_at: SystemTime,
}

impl CheckFs {
    fn attr(&self, ino: INodeNo) -> FileAttr {
        let (kind, size, perm, nlink) = shape(ino);
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: self.mounted_at,
            mtime: self.mounted_at,
            ctime: self.mounted_at,
            crtime: self.mounted_at,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        }
    }
}

impl Filesystem for CheckFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent != INodeNo::ROOT || name != FILE_NAME {
            return reply.error(Errno::ENOENT);
        }
        reply.entry(&TTL, &self.attr(FILE_INO), fuser::Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        if ino != INodeNo::ROOT && ino != FILE_INO {
            return reply.error(Errno::ENOENT);
        }
        reply.attr(&TTL, &self.attr(ino));
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if ino != FILE_INO {
            return reply.error(Errno::ENOENT);
        }
        let start = usize::try_from(offset).map_or(PAYLOAD.len(), |o| o.min(PAYLOAD.len()));
        let end = start.saturating_add(size as usize).min(PAYLOAD.len());
        reply.data(&PAYLOAD[start..end]);
    }
}

/// Mounts a throwaway filesystem in a temporary directory and reads a file through it.
pub fn check() -> Result<(), MountCheckError> {
    let dir = tempfile::Builder::new()
        .prefix("lokaldrive-check-")
        .tempdir()?;
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point)?;
    let owner = std::fs::metadata(&mount_point)?;

    let fs = CheckFs {
        uid: std::os::unix::fs::MetadataExt::uid(&owner),
        gid: std::os::unix::fs::MetadataExt::gid(&owner),
        mounted_at: SystemTime::now(),
    };
    let mut config = Config::default();
    config
        .mount_options
        .push(MountOption::FSName("lokaldrive-check".to_owned()));
    let session = fuser::spawn_mount(fs, &mount_point, &config).map_err(MountCheckError::Mount)?;

    let mut seen = Vec::new();
    let read =
        std::fs::File::open(mount_point.join(FILE_NAME)).and_then(|mut f| f.read_to_end(&mut seen));
    // Unmount before reporting, so a failed read never leaves a stale mount behind.
    let unmounted = session.umount_and_join();
    read.map_err(MountCheckError::Read)?;
    unmounted.map_err(MountCheckError::Unmount)?;
    if seen != PAYLOAD {
        return Err(MountCheckError::DataMismatch);
    }
    Ok(())
}

/// Kind, size, permissions and link count: a read-only root holding one read-only file.
fn shape(ino: INodeNo) -> (FileType, u64, u16, u32) {
    if ino == INodeNo::ROOT {
        return (FileType::Directory, 0, 0o500, 2);
    }
    (FileType::RegularFile, PAYLOAD.len() as u64, 0o400, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs `/dev/fuse` and `fusermount3`: run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "mounts a FUSE filesystem"]
    fn mounts_and_reads_through_fuse() {
        check().expect("FUSE must work on the development machine");
    }
}
