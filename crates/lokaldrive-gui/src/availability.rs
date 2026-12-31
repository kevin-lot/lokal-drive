//! What the window shows for one item, independent of GTK. Decisions (what unchecking a box
//! means) belong to the daemon.

use std::env;
use std::str;
use std::sync::OnceLock;

use lokaldrive_paths::SyncedPath;

/// `user.lokaldrive.state`: where the content of an item is.
pub(crate) const XATTR_STATE: &str = "user.lokaldrive.state";

/// Where the content of an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    /// Here for now; may be evicted.
    Cached,
    /// Always kept, still downloading.
    Downloading,
    Online,
    /// Always kept, and here.
    Pinned,
}

impl Availability {
    #[must_use = "it only converts the text of the state"]
    pub(crate) fn from_state(state: &str) -> Self {
        match state {
            "cached" => return Self::Cached,
            "pinned" => return Self::Pinned,
            "pinned-pending" => return Self::Downloading,
            _ => return Self::Online,
        }
    }

    /// Whether the "Keep on this device" box is checked.
    #[must_use = "it only reads the state of the box"]
    pub(crate) const fn kept(self) -> bool {
        return matches!(self, Self::Downloading | Self::Pinned);
    }

    #[must_use = "it only gives the text to show"]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cached => {
                return tr(
                    "Temporarily on this device",
                    "Temporairement sur cet appareil",
                );
            }
            Self::Downloading => return tr("Downloading…", "Téléchargement…"),
            Self::Online => return tr("Online only", "En ligne uniquement"),
            Self::Pinned => return tr("On this device", "Sur cet appareil"),
        }
    }

    /// `None` outside the mount, or when the daemon is gone.
    #[must_use = "it only reads the state of the file"]
    pub(crate) fn read(path: &SyncedPath) -> Option<Self> {
        let value = match xattr::get(path.as_path(), XATTR_STATE) {
            Err(_) | Ok(None) => return None,
            Ok(Some(value)) => value,
        };
        return str::from_utf8(&value).ok().map(Self::from_state);
    }
}

/// `yes` when `condition` holds, `no` otherwise.
pub(crate) fn either<T>(
    condition: bool,
    no: T,
    yes: T,
) -> T {
    if condition {
        return yes;
    }
    return no;
}

/// Whether to speak French, from the usual locale variables.
pub(crate) fn french() -> bool {
    static FRENCH: OnceLock<bool> = OnceLock::new();
    return *FRENCH.get_or_init(|| {
        return [
            "LC_ALL",
            "LC_MESSAGES",
            "LANG",
            "LANGUAGE",
        ]
        .iter()
        .filter_map(|name| return env::var(name).ok())
        .find(|locale| return !locale.is_empty())
        .is_some_and(|locale| return locale.starts_with("fr"));
    });
}

/// The English or French text, by locale.
pub(crate) fn tr(
    en: &'static str,
    fr: &'static str,
) -> &'static str {
    return either(french(), en, fr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_outside_the_mount_have_no_state() {
        assert_eq!(
            Availability::read(&SyncedPath::new(env::temp_dir())),
            None
        );
    }

    #[test]
    fn states_map_to_the_check_box() {
        assert!(Availability::from_state("pinned").kept());
        assert!(Availability::from_state("pinned-pending").kept());
        assert!(!Availability::from_state("cached").kept());
        assert!(!Availability::from_state("online").kept());
        assert_eq!(
            Availability::from_state("unknown"),
            Availability::Online
        );
    }
}
