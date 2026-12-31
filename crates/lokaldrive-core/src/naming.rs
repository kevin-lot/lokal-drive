//! Local names in the filesystem: a view of the Drive name, which they never change.
//! This module has the pure rules. The store has the rules that need a state.

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use rusqlite::ToSql;
use rusqlite::types::Assign;
use rusqlite::types::FromSql;
use rusqlite::types::FromSqlResult;
use rusqlite::types::ValueRef;

use crate::values::DriveName;

/// Linux limit for one path component, in bytes.
pub const MAX_NAME_BYTES: usize = 255;

/// Extensions kept whole when inserting a ` (n)` suffix.
const COMPOUND_EXTENSIONS: &[&str] = &[
    ".tar.gz",
    ".tar.bz2",
    ".tar.xz",
    ".tar.zst",
    ".tar.lz",
    ".tar.lzma",
];

/// Longest tail treated as an extension; anything longer is part of the stem.
const MAX_EXTENSION_BYTES: usize = 16;

/// The name of an item on the disk, one component of a path. Two items of a folder never have the
/// same.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalName(String);

impl LocalName {
    #[must_use = "it only gives the text of the name"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

impl Display for LocalName {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.pad(&self.0);
    }
}

impl FromSql for LocalName {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return String::column_result(value).map(Self);
    }
}

impl ToSql for LocalName {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// A name in two parts: `archive` and `.tar.gz`.
struct NameParts<'name> {
    ext: &'name str,
    stem: &'name str,
}

/// The local name of a Drive item when no other item has it.
/// `extension` is added to the items shown as link files, for example Google Docs.
#[must_use = "it only builds the name, and renames nothing"]
pub fn base_name(
    drive_name: &DriveName,
    extension: Option<&str>,
) -> LocalName {
    let escaped: String = match drive_name.as_str() {
        "" => "_".to_owned(),
        // One/two dot leaders look like `.`/`..` but are ordinary names.
        "." => "\u{2024}".to_owned(),
        ".." => "\u{2025}".to_owned(),
        // DIVISION SLASH looks like `/`; NUL cannot appear in a path component.
        name => name.replace('/', "\u{2215}").replace('\0', "_"),
    };
    let full = match extension {
        None => escaped,
        Some(ext) => format!("{escaped}{ext}"),
    };
    return fit(&full, "");
}

/// Whether `local` is `base` itself or one of its suffixed variants.
#[must_use = "it only compares the two names"]
pub fn derives_from(
    base: &LocalName,
    local: &LocalName,
) -> bool {
    if local == base {
        return true;
    }
    let NameParts { ext, stem } = split_extension(base.as_str());
    let rest = match local.as_str().strip_suffix(ext) {
        None => return false,
        Some(rest) => rest,
    };
    let open = match rest.rfind(" (") {
        None => return false,
        Some(open) => open,
    };
    let (local_stem, suffix) = rest.split_at(open);
    let digits = match suffix
        .strip_prefix(" (")
        .and_then(|inner| return inner.strip_suffix(')'))
    {
        None => return false,
        Some(digits) => digits,
    };
    // The stem may have been truncated to make room for the suffix.
    return !digits.is_empty()
        && digits.bytes().all(|byte| return byte.is_ascii_digit())
        && !digits.starts_with('0')
        && stem.starts_with(local_stem)
        && *local == with_suffix(base, digits.parse().unwrap_or(u32::MAX));
}

/// The Drive name for a name typed locally: the inverse of [`base_name`]'s escaping.
#[must_use = "it only builds the name, and renames nothing"]
pub fn drive_name(local_name: &LocalName) -> DriveName {
    match local_name.as_str() {
        "\u{2024}" => return DriveName::new("."),
        "\u{2025}" => return DriveName::new(".."),
        name => return DriveName::new(name.replace('\u{2215}', "/")),
    }
}

/// Returns the first candidate among `base`, `base (2)`, `base (3)`… that is not taken.
/// Terminates: only finitely many names are taken.
pub fn first_free<F>(
    base: &LocalName,
    mut is_taken: F,
) -> LocalName
where
    F: FnMut(&LocalName) -> bool,
{
    if !is_taken(base) {
        return base.clone();
    }
    let mut n = 2_u32;
    loop {
        let candidate = with_suffix(base, n);
        if !is_taken(&candidate) {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

/// Files created by editors and desktops that must never reach Drive.
#[must_use = "the caller must keep an ignored file out of Drive"]
pub fn is_ignored(name: &LocalName) -> bool {
    const PREFIXES: &[&str] = &[
        ".~lock.",
        ".goutputstream-",
        ".Trash-",
        ".#",
    ];
    const SUFFIXES: &[&str] = &[
        "~",
        ".swp",
        ".swo",
        ".swx",
        ".part",
        ".crdownload",
    ];
    // Vim probes a directory's writability with a file named 4913.
    const EXACT: &[&str] = &[
        "4913",
        ".directory",
        ".DS_Store",
        "Thumbs.db",
    ];
    let name = name.as_str();
    return PREFIXES.iter().any(|prefix| return name.starts_with(prefix))
        || SUFFIXES.iter().any(|x| return name.ends_with(x))
        || EXACT.contains(&name);
}

/// `name` with a ` (label)` inserted before its extension (conflict copies).
#[must_use = "it only builds the name, and renames nothing"]
pub fn with_label(
    label: &str,
    name: &LocalName,
) -> LocalName {
    return fit(name.as_str(), &format!(" ({label})"));
}

/// `base` with a ` (n)` disambiguation suffix inserted before its extension.
#[must_use = "it only builds the name, and renames nothing"]
pub fn with_suffix(
    base: &LocalName,
    n: u32,
) -> LocalName {
    return fit(base.as_str(), &format!(" ({n})"));
}

/// Builds `stem + suffix + extension`, truncating the stem so the result fits in
/// [`MAX_NAME_BYTES`].
fn fit(
    name: &str,
    suffix: &str,
) -> LocalName {
    let NameParts { ext, stem } = split_extension(name);
    let budget = MAX_NAME_BYTES.saturating_sub(suffix.len().saturating_add(ext.len()));
    return LocalName(format!(
        "{}{suffix}{ext}",
        truncate_utf8(budget, stem)
    ));
}

/// Splits `name` into stem and extension (`archive.tar.gz` → `archive`, `.tar.gz`).
/// Hidden files without extension (`.bashrc`) have an empty extension.
fn split_extension(name: &str) -> NameParts<'_> {
    let lower = name.to_ascii_lowercase();
    // The lowercase name has the same length in bytes: only the ASCII letters change.
    let compound = COMPOUND_EXTENSIONS
        .iter()
        .find_map(|ext| {
            return lower.strip_suffix(ext).filter(|stem| return !stem.is_empty());
        })
        .map(str::len);
    let parts = compound
        .or_else(|| return name.rfind('.'))
        .and_then(|dot| return name.split_at_checked(dot));
    match parts {
        Some((stem, ext))
            if compound.is_some() || (!stem.is_empty() && ext.len() > 1 && ext.len() <= MAX_EXTENSION_BYTES) =>
        {
            return NameParts { ext, stem };
        }
        _ => {
            return NameParts { ext: "", stem: name };
        }
    }
}

const fn truncate_utf8(
    max_bytes: usize,
    text: &str,
) -> &str {
    let (kept, _) = text.split_at(text.floor_char_boundary(max_bytes));
    return kept;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_from_recognises_only_own_variants() {
        assert!(derives_from(
            &local("rapport.pdf"),
            &local("rapport.pdf")
        ));
        assert!(derives_from(
            &local("rapport.pdf"),
            &local("rapport (2).pdf")
        ));
        assert!(derives_from(
            &local("rapport.pdf"),
            &local("rapport (10).pdf")
        ));
        assert!(!derives_from(
            &local("rapport.pdf"),
            &local("rapport (02).pdf")
        ));
        assert!(!derives_from(
            &local("rapport.pdf"),
            &local("rapport ().pdf")
        ));
        assert!(!derives_from(
            &local("rapport.pdf"),
            &local("rapport (2).txt")
        ));
        assert!(!derives_from(
            &local("rapport.pdf"),
            &local("autre (2).pdf")
        ));
    }

    #[test]
    fn drive_names_undo_escaping() {
        for name in ["a/b", ".", "..", "plain.txt", ""] {
            if !name.is_empty() {
                assert_eq!(
                    drive_name(&base_name(&remote(name), None)),
                    remote(name)
                );
            }
        }
    }

    #[test]
    fn editor_temporary_files_are_ignored() {
        for name in [
            ".~lock.rapport.odt#",
            "notes.txt~",
            ".notes.txt.swp",
            "4913",
            ".#x",
        ] {
            assert!(is_ignored(&local(name)), "{name}");
        }
        for name in [
            "rapport.odt",
            "swp",
            "4913.txt",
            "notes",
        ] {
            assert!(!is_ignored(&local(name)), "{name}");
        }
    }

    #[test]
    fn first_free_skips_taken_names() {
        let taken = ["a.txt", "a (2).txt"];
        assert_eq!(
            first_free(&local("a.txt"), |n| return taken
                .contains(&n.as_str())),
            local("a (3).txt")
        );
        assert_eq!(
            first_free(&local("b.txt"), |n| return taken
                .contains(&n.as_str())),
            local("b.txt")
        );
    }

    #[test]
    fn invalid_names_are_escaped() {
        assert_eq!(
            base_name(&remote("a/b"), None),
            local("a\u{2215}b")
        );
        assert_eq!(base_name(&remote(""), None), local("_"));
        assert_eq!(
            base_name(&remote("."), None),
            local("\u{2024}")
        );
        assert_eq!(
            base_name(&remote(".."), None),
            local("\u{2025}")
        );
        assert_eq!(
            base_name(&remote("nul\0byte"), None),
            local("nul_byte")
        );
        assert_eq!(
            base_name(&remote("Plan"), Some(".gdoc")),
            local("Plan.gdoc")
        );
    }

    fn local(text: &str) -> LocalName {
        return LocalName::new(text);
    }

    #[test]
    fn long_names_are_truncated_on_char_boundaries_keeping_extension() {
        let long = format!("{}.pdf", "é".repeat(200)); // 400 bytes of stem
        let base = base_name(&remote(&long), None);
        assert!(base.as_str().len() <= MAX_NAME_BYTES);
        assert!(base.as_str().to_ascii_lowercase().ends_with(".pdf"));
        let suffixed = with_suffix(&base, 12);
        assert!(suffixed.as_str().len() <= MAX_NAME_BYTES);
        assert!(suffixed.as_str().ends_with(" (12).pdf"));
        assert!(derives_from(&base, &suffixed));
    }

    #[test]
    fn long_tails_are_not_extensions() {
        assert_eq!(
            with_suffix(
                &local("notes.this is not an extension"),
                2
            ),
            local("notes.this is not an extension (2)")
        );
    }

    fn remote(text: &str) -> DriveName {
        return DriveName::new(text);
    }

    #[test]
    fn suffix_goes_before_the_extension() {
        assert_eq!(
            with_suffix(&local("rapport.pdf"), 2),
            local("rapport (2).pdf")
        );
        assert_eq!(
            with_suffix(&local("archive.tar.gz"), 2),
            local("archive (2).tar.gz")
        );
        assert_eq!(
            with_suffix(&local("ARCHIVE.TAR.GZ"), 3),
            local("ARCHIVE (3).TAR.GZ")
        );
        assert_eq!(
            with_suffix(&local(".bashrc"), 2),
            local(".bashrc (2)")
        );
        assert_eq!(
            with_suffix(&local("Makefile"), 2),
            local("Makefile (2)")
        );
        assert_eq!(
            with_suffix(&local("trailing."), 2),
            local("trailing. (2)")
        );
        assert_eq!(
            with_suffix(&local("photo.2024.jpg"), 2),
            local("photo.2024 (2).jpg")
        );
    }
}
