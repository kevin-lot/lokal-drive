//! Core of Lokal Drive: metadata store, local naming, sync engine and content cache.
//! Free of FUSE and HTTP, so it can be tested against an in-memory Drive.

pub mod cache;
pub mod naming;
pub mod pins;
pub mod remote;
pub mod store;
pub mod sync;
pub mod upload;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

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

pub use remote::{NodeKind, RemoteChange, RemoteDrive, RemoteError, RemoteItem};
pub use store::{
    ApplyOutcome, Inode, Invalidation, Node, PendingStats, Pin, PinStats, ROOT_INODE, Store,
    StoreError, Tombstone,
};
