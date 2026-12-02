//! Unmounting the folder when the daemon stops, even while files are open in it.

use std::io;

use fuser::BackgroundSession;

/// How the folder was released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmounted {
    /// Nothing was using it: unmounted, and the filesystem is gone.
    Clean,
    /// Files were still open (a video player, a shell in the folder): the folder was detached
    /// lazily, so it is free at once for the next mount; those files fail once the daemon
    /// has exited.
    Detached,
}

/// Unmounts and waits for the filesystem to end. fuser always unmounts lazily, and reports
/// `EBUSY` when the connection is still in use a few seconds later: the folder is already
/// free then, so that is a normal stop, not an error.
pub fn unmount(session: BackgroundSession) -> io::Result<Unmounted> {
    match session.umount_and_join() {
        Ok(()) => Ok(Unmounted::Clean),
        Err(e) if e.kind() == io::ErrorKind::ResourceBusy => Ok(Unmounted::Detached),
        Err(e) => Err(e),
    }
}
