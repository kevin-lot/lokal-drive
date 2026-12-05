//! Core of Lokal Drive: metadata store, local naming, sync engine and content cache.
//! Free of FUSE and HTTP, so it can be tested against an in-memory Drive.

pub mod cache;
pub mod connectivity;
pub mod naming;
pub mod pins;
pub mod remote;
pub mod store;
pub mod sync;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod upload;

pub use remote::{NodeKind, RemoteChange, RemoteDrive, RemoteError, RemoteItem};
pub use store::{
    ApplyOutcome, Inode, Invalidation, Node, PendingStats, Pin, PinStats, ROOT_INODE, Store,
    StoreError, Tombstone,
};

/// Creates `path` (and its missing parents) for the owner only, and closes it if it exists:
/// the cache and the local state hold the contents and the names of the user's files.
pub fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// Lowercase hexadecimal encoding (md5 checksums as Drive reports them).
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn private_folders_are_closed_to_other_users() {
        let home = tempfile::tempdir().unwrap();
        // Created by an older version, open to all.
        let existing = home.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let new = home.path().join("new/inside");
        for dir in [&existing, &new] {
            create_private_dir(dir).unwrap();
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }
}
