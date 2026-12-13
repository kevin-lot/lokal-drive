//! Unmounting the folder when the daemon stops, even while files are open in it.

use std::io;
use std::path::Path;
use std::process::Command;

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

/// Unmounts only a folder that nothing uses. The kernel decides, in one step: an open file, a
/// listing that runs or a current directory in the folder refuses the unmount.
///
/// # Errors
/// Gives the message of `fusermount3` when the folder stays mounted.
pub fn if_unused(mount_point: &Path) -> io::Result<()> {
    let output = match Command::new("fusermount3")
        .arg("-u")
        .arg(mount_point)
        .output()
    {
        Err(error) => return Err(error),
        Ok(output) => output,
    };
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    return Ok(());
}

/// Unmounts and waits for the filesystem to end. fuser always unmounts lazily.
/// `EBUSY` some seconds later is a normal stop: the folder is already free.
///
/// # Errors
/// Fails when the unmount gives another error.
pub fn unmount(session: BackgroundSession) -> io::Result<Unmounted> {
    match session.umount_and_join() {
        Ok(()) => return Ok(Unmounted::Clean),
        Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
            return Ok(Unmounted::Detached);
        }
        Err(error) => return Err(error),
    }
}
