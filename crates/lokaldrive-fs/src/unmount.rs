//! Unmounting the folder when the daemon stops, even while files are open in it.

use std::io;

use fuser::BackgroundSession;

/// How the folder was released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmounted {
    /// Nothing was using it: unmounted, and the filesystem is gone.
    Clean,
    /// Files were still open, so the folder was detached lazily: the next mount can use it at once.
    /// These files fail after the daemon stops.
    Detached,
}

/// Unmounts and waits for the filesystem to end. fuser always unmounts lazily.
/// `EBUSY` some seconds later is a normal stop: the folder is already free.
pub fn unmount(session: BackgroundSession) -> io::Result<Unmounted> {
    match session.umount_and_join() {
        Ok(()) => Ok(Unmounted::Clean),
        Err(e) if e.kind() == io::ErrorKind::ResourceBusy => Ok(Unmounted::Detached),
        Err(e) => Err(e),
    }
}
