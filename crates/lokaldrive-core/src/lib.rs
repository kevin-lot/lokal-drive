//! Core of Lokal Drive: metadata store, local naming, sync engine and content cache.
//! Free of FUSE and HTTP, so it can be tested against an in-memory Drive.

pub mod api;
pub mod cache;
pub mod connectivity;
pub mod naming;
pub mod pins;
pub mod store;
pub mod sync;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod upload;
pub mod values;

use std::fs::DirBuilder;
use std::path::Path;
use std::{
    fs,
    io,
};

use lokaldrive_exit::OrError as _;

/// Creates `path` (and its missing parents) for the owner only, and closes it if it exists:
/// the cache and the local state hold the contents and the names of the user's files.
///
/// # Errors
/// Fails when the directory cannot be created, or when its permissions cannot be changed.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{
        DirBuilderExt as _,
        PermissionsExt as _,
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .or_error()?;
    return fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

/// Lowercase hexadecimal encoding (md5 checksums as Drive reports them).
pub(crate) fn hex(bytes: &[u8]) -> String {
    return bytes
        .iter()
        .flat_map(|byte| return [byte >> 4_u32, byte & 0x0f])
        .filter_map(|digit| return char::from_digit(u32::from(digit), 16))
        .collect();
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
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        let new = home.path().join("new/inside");
        for dir in [&existing, &new] {
            create_private_dir(dir).unwrap();
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }
}
