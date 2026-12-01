//! What the window shows and does for one item, independent of GTK.

use std::path::Path;
use std::sync::OnceLock;

/// `user.lokaldrive.state`: where the content of an item is.
pub const XATTR_STATE: &str = "user.lokaldrive.state";
/// `user.lokaldrive.pin`: the item's own setting (`inherit`, `pinned`, `online-only`).
pub const XATTR_PIN: &str = "user.lokaldrive.pin";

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
    if french() { fr } else { en }
}

/// Where the content of an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Always kept, and here.
    Pinned,
    /// Always kept, still downloading.
    Downloading,
    /// Here for now; may be evicted.
    Cached,
    Online,
}

impl Availability {
    #[must_use]
    pub fn from_state(state: &str) -> Self {
        match state {
            "pinned" => Self::Pinned,
            "pinned-pending" => Self::Downloading,
            "cached" => Self::Cached,
            _ => Self::Online,
        }
    }

    /// Whether the "Keep on this device" box is checked.
    #[must_use]
    pub fn kept(self) -> bool {
        matches!(self, Self::Pinned | Self::Downloading)
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Pinned => tr("On this device", "Sur cet appareil"),
            Self::Downloading => tr("Downloading…", "Téléchargement…"),
            Self::Cached => tr(
                "Temporarily on this device",
                "Temporairement sur cet appareil",
            ),
            Self::Online => tr("Online only", "En ligne uniquement"),
        }
    }
}

/// An item's state, read from the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub availability: Availability,
    /// Pinned by its own setting, not only through its folder.
    pub pinned_itself: bool,
}

impl Item {
    /// `None` outside the mount, or when the daemon is gone.
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        let state = read_xattr(path, XATTR_STATE)?;
        let pin = read_xattr(path, XATTR_PIN).unwrap_or_default();
        Some(Self {
            availability: Availability::from_state(&state),
            pinned_itself: pin == "pinned",
        })
    }
}

fn read_xattr(path: &Path, name: &str) -> Option<String> {
    let value = xattr::get(path, name).ok()??;
    String::from_utf8(value).ok()
}

/// The pin setting to send when the user flips the box of `item`.
///
/// Checking pins it. Unchecking stops pinning it; inside a folder that is itself kept, only
/// freeing the item stops it from being kept (same rule as the file manager's menu).
#[must_use]
pub fn toggled(item: Item, parent_kept: bool) -> &'static str {
    if !item.availability.kept() {
        "pinned"
    } else if item.pinned_itself && !parent_kept {
        "inherit"
    } else {
        "online-only"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(state: &str, pinned_itself: bool) -> Item {
        Item {
            availability: Availability::from_state(state),
            pinned_itself,
        }
    }

    #[test]
    fn states_map_to_the_check_box() {
        assert!(Availability::from_state("pinned").kept());
        assert!(Availability::from_state("pinned-pending").kept());
        assert!(!Availability::from_state("cached").kept());
        assert!(!Availability::from_state("online").kept());
        assert_eq!(Availability::from_state("unknown"), Availability::Online);
    }

    #[test]
    fn checking_pins() {
        assert_eq!(toggled(item("online", false), false), "pinned");
        assert_eq!(toggled(item("cached", false), true), "pinned");
    }

    #[test]
    fn unchecking_a_pinned_item_follows_its_folder_again() {
        assert_eq!(toggled(item("pinned", true), false), "inherit");
        assert_eq!(toggled(item("pinned-pending", true), false), "inherit");
    }

    #[test]
    fn unchecking_inside_a_kept_folder_frees_the_item() {
        assert_eq!(toggled(item("pinned", false), true), "online-only");
        assert_eq!(toggled(item("pinned", true), true), "online-only");
    }

    #[test]
    fn items_are_read_from_the_mount_attributes() {
        // A regular file has no Lokal Drive attributes.
        let dir = std::env::temp_dir();
        assert_eq!(Item::read(&dir), None);
    }
}
