//! Checks that this user can mount a FUSE filesystem and read through it (`lokaldrive doctor`).
//! It mounts a filesystem with one file, reads the file through the kernel, then unmounts.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::time::Duration;
use std::time::SystemTime;

use fuser::Config;
use fuser::Errno;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::INodeNo;
use fuser::LockOwner;
use fuser::MountOption;
use fuser::OpenFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyEntry;
use fuser::Request;
use lokaldrive_exit::OrError as _;

use crate::filesystem;
use crate::filesystem::Owner;

const FILE_INO: INodeNo = INodeNo(2);
const FILE_NAME: &str = "check";
const PAYLOAD: &[u8] = b"lokaldrive FUSE mount check\n";
const TTL: Duration = Duration::ZERO;

/// Why FUSE is unusable for this user.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    #[error("data read through the FUSE mount is corrupted")]
    DataMismatch,
    #[error("cannot mount a FUSE filesystem: {0} (is the fuse3 package installed?)")]
    Mount(#[source] io::Error),
    #[error("cannot read through the FUSE mount: {0}")]
    Read(#[source] io::Error),
    #[error("cannot prepare the check directory: {0}")]
    Setup(#[from] io::Error),
    #[error("cannot unmount the FUSE filesystem: {0}")]
    Unmount(#[source] io::Error),
}

struct CheckFs {
    mounted_at: SystemTime,
    owner: Owner,
    payload_bytes: u64,
}

impl CheckFs {
    fn attr(
        &self,
        ino: INodeNo,
    ) -> FileAttr {
        let Shape {
            kind,
            links,
            permissions,
            size,
        } = self.shape(ino);
        return FileAttr {
            atime: self.mounted_at,
            blksize: 4096,
            blocks: size.div_ceil(512),
            crtime: self.mounted_at,
            ctime: self.mounted_at,
            flags: 0,
            gid: self.owner.gid.as_raw(),
            ino,
            kind,
            mtime: self.mounted_at,
            nlink: links,
            perm: permissions,
            rdev: 0,
            size,
            uid: self.owner.uid.as_raw(),
        };
    }

    /// A read-only root with one read-only file.
    fn shape(
        &self,
        ino: INodeNo,
    ) -> Shape {
        if ino == INodeNo::ROOT {
            return Shape {
                kind: FileType::Directory,
                links: 2,
                permissions: 0o500,
                size: 0,
            };
        }
        return Shape {
            kind: FileType::RegularFile,
            links: 1,
            permissions: 0o400,
            size: self.payload_bytes,
        };
    }
}

impl Filesystem for CheckFs {
    fn getattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        if ino != INodeNo::ROOT && ino != FILE_INO {
            return reply.error(Errno::ENOENT);
        }
        reply.attr(&TTL, &self.attr(ino));
    }

    fn lookup(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        if parent != INodeNo::ROOT || name != FILE_NAME {
            return reply.error(Errno::ENOENT);
        }
        reply.entry(
            &TTL,
            &self.attr(FILE_INO),
            fuser::Generation(0),
        );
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
        reply.data(filesystem::window(
            PAYLOAD,
            offset,
            size,
        ));
    }
}

/// What differs between the root and its file.
struct Shape {
    kind: FileType,
    links: u32,
    permissions: u16,
    size: u64,
}

/// Mounts a throwaway filesystem in a temporary directory and reads a file through it.
///
/// # Errors
/// Fails when the mount, the read or the unmount fails, or when the data is not correct.
pub fn check() -> Result<(), CheckError> {
    let dir = tempfile::Builder::new()
        .prefix("lokaldrive-check-")
        .tempdir()
        .or_error()?;
    let mount_point = dir.path().join("mnt");
    fs::create_dir_all(&mount_point).or_error()?;
    let owner = Owner::of(&fs::metadata(&mount_point).or_error()?);

    let payload_bytes = match u64::try_from(PAYLOAD.len()) {
        Err(error) => return Err(io::Error::other(error).into()),
        Ok(payload_bytes) => payload_bytes,
    };

    let check_fs = CheckFs {
        mounted_at: SystemTime::now(),
        owner,
        payload_bytes,
    };
    let mut config = Config::default();
    config.mount_options.push(MountOption::FSName(
        "lokaldrive-check".to_owned(),
    ));
    let session = fuser::spawn_mount(check_fs, &mount_point, &config)
        .map_err(CheckError::Mount)
        .or_error()?;

    let read = fs::read(mount_point.join(FILE_NAME));
    // Unmount before reporting, so a failed read never leaves a stale mount behind.
    let unmounted = session.umount_and_join();
    let seen = read.map_err(CheckError::Read).or_error()?;
    unmounted.map_err(CheckError::Unmount).or_error()?;
    if seen != PAYLOAD {
        return Err(CheckError::DataMismatch);
    }
    return Ok(());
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
