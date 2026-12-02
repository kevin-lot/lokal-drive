//! What the window shows for one item, independent of GTK. Decisions (what unchecking a box
//! means) belong to the daemon.

use std::path::Path;
use std::sync::OnceLock;

/// `user.lokaldrive.state`: where the content of an item is.
pub const XATTR_STATE: &str = "user.lokaldrive.state";

/// Where the content of an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Here for now; may be evicted.
    Cached,
    /// Always kept, still downloading.
    Downloading,
    Online,
    /// Always kept, and here.
    Pinned,
}

impl Availability {
    #[must_use]
    pub fn from_state(state: &str) -> Self {
        match state {
            "cached" => Self::Cached,
            "pinned" => Self::Pinned,
            "pinned-pending" => Self::Downloading,
            _ => Self::Online,
        }
    }

    /// Whether the "Keep on this device" box is checked.
    #[must_use]
    pub fn kept(self) -> bool {
        matches!(self, Self::Downloading | Self::Pinned)
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Cached => tr(
                "Temporarily on this device",
                "Temporairement sur cet appareil",
            ),
            Self::Downloading => tr("Downloading…", "Téléchargement…"),
            Self::Online => tr("Online only", "En ligne uniquement"),
            Self::Pinned => tr("On this device", "Sur cet appareil"),
        }
    }

    /// `None` outside the mount, or when the daemon is gone.
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        let value = xattr::get(path, XATTR_STATE).ok()??;
        Some(Self::from_state(std::str::from_utf8(&value).ok()?))
    }
}

/// `yes` when `condition` holds, `no` otherwise.
pub fn either<T>(condition: bool, no: T, yes: T) -> T {
    if condition {
        return yes;
    }
    no
}

/// Whether to speak French, from the usual locale variables.
pub fn french() -> bool {
    static FRENCH: OnceLock<bool> = OnceLock::new();
    *FRENCH.get_or_init(|| {
        ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find(|v| !v.is_empty())
            .is_some_and(|v| v.starts_with("fr"))
    })
}

/// The English or French text, by locale.
pub fn tr(en: &'static str, fr: &'static str) -> &'static str {
    either(french(), en, fr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_outside_the_mount_have_no_state() {
        assert_eq!(Availability::read(&std::env::temp_dir()), None);
    }

    #[test]
    fn states_map_to_the_check_box() {
        assert!(Availability::from_state("pinned").kept());
        assert!(Availability::from_state("pinned-pending").kept());
        assert!(!Availability::from_state("cached").kept());
        assert!(!Availability::from_state("online").kept());
        assert_eq!(Availability::from_state("unknown"), Availability::Online);
    }
}
