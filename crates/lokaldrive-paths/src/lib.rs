//! The paths that the daemon and the window share.

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

/// The folder of this computer that shows the Drive.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "String", into = "String")]
pub struct MountPoint(PathBuf);

impl MountPoint {
    #[must_use = "it only gives the path of the mount point"]
    pub fn as_path(&self) -> &Path {
        return &self.0;
    }

    pub fn new<P>(path: P) -> Self
    where
        P: Into<PathBuf>,
    {
        return Self(path.into());
    }
}

impl Display for MountPoint {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return self.0.display().fmt(f);
    }
}

impl From<String> for MountPoint {
    fn from(text: String) -> Self {
        return Self::new(text);
    }
}

/// The absolute path of a file or a folder under the [`MountPoint`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SyncedPath(PathBuf);

impl SyncedPath {
    #[must_use = "it only gives the path of the item"]
    pub fn as_path(&self) -> &Path {
        return &self.0;
    }

    pub fn new<P>(path: P) -> Self
    where
        P: Into<PathBuf>,
    {
        return Self(path.into());
    }
}

impl Display for SyncedPath {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return self.0.display().fmt(f);
    }
}

impl From<MountPoint> for String {
    fn from(mount_point: MountPoint) -> Self {
        return mount_point.to_string();
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    #[test]
    fn a_mount_point_is_a_text_in_json() {
        let mount_point = MountPoint::new("/home/me/LokalDrive");
        let json = serde_json::to_string(&mount_point).unwrap();
        assert_eq!(json, "\"/home/me/LokalDrive\"");
        assert_eq!(
            serde_json::from_str::<MountPoint>(&json).unwrap(),
            mount_point
        );
    }

    #[test]
    fn a_name_that_is_not_utf8_stays_readable_on_the_disk() {
        let raw = Path::new(OsStr::from_bytes(
            b"/home/me/LokalDrive/caf\xe9",
        ));
        let path = SyncedPath::new(raw);
        assert_eq!(path.as_path(), raw);
        assert_eq!(
            path.to_string(),
            "/home/me/LokalDrive/caf\u{fffd}"
        );
    }
}
