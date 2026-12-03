//! Local names exposed in the filesystem.
//!
//! A local name is a *view* of the Drive name: it never changes the name on Drive. This module
//! holds the pure parts (escaping, suffixing, truncation); the stateful rules (persistence,
//! first come first served, "the genuine name wins") live in the store.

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

/// The local name a Drive item would get without any collision.
///
/// `extension` is appended for items exposed as link files (Google Docs…).
#[must_use]
pub fn base_name(drive_name: &str, extension: Option<&str>) -> String {
    let escaped: String = match drive_name {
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
    fit(&full, "")
}

/// Whether `local` is `base` itself or one of its suffixed variants.
#[must_use]
pub fn derives_from(base: &str, local: &str) -> bool {
    if local == base {
        return true;
    }
    let (stem, ext) = split_extension(base);
    let rest = match local.strip_suffix(ext) {
        None => return false,
        Some(rest) => rest,
    };
    let open = match rest.rfind(" (") {
        None => return false,
        Some(open) => open,
    };
    let (local_stem, suffix) = rest.split_at(open);
    let digits = match suffix.strip_prefix(" (").and_then(|s| s.strip_suffix(')')) {
        None => return false,
        Some(digits) => digits,
    };
    // The stem may have been truncated to make room for the suffix.
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0')
        && stem.starts_with(local_stem)
        && local == with_suffix(base, digits.parse().unwrap_or(u32::MAX))
}

/// The Drive name for a name typed locally: the inverse of [`base_name`]'s escaping.
#[must_use]
pub fn drive_name(local_name: &str) -> String {
    match local_name {
        "\u{2024}" => ".".to_owned(),
        "\u{2025}" => "..".to_owned(),
        name => name.replace('\u{2215}', "/"),
    }
}

/// Returns the first candidate among `base`, `base (2)`, `base (3)`… that is not taken.
/// Terminates: only finitely many names are taken.
pub fn first_free(base: &str, mut is_taken: impl FnMut(&str) -> bool) -> String {
    if !is_taken(base) {
        return base.to_owned();
    }
    let mut n = 2;
    loop {
        let candidate = with_suffix(base, n);
        if !is_taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Files created by editors and desktops that must never reach Drive.
#[must_use]
pub fn is_ignored(name: &str) -> bool {
    const PREFIXES: &[&str] = &[".~lock.", ".goutputstream-", ".Trash-", ".#"];
    const SUFFIXES: &[&str] = &["~", ".swp", ".swo", ".swx", ".part", ".crdownload"];
    // Vim probes a directory's writability with a file named 4913.
    const EXACT: &[&str] = &["4913", ".directory", ".DS_Store", "Thumbs.db"];
    PREFIXES.iter().any(|p| name.starts_with(p))
        || SUFFIXES.iter().any(|x| name.ends_with(x))
        || EXACT.contains(&name)
}

/// `name` with a ` (label)` inserted before its extension (conflict copies).
#[must_use]
pub fn with_label(label: &str, name: &str) -> String {
    fit(name, &format!(" ({label})"))
}

/// `base` with a ` (n)` disambiguation suffix inserted before its extension.
#[must_use]
pub fn with_suffix(base: &str, n: u32) -> String {
    fit(base, &format!(" ({n})"))
}

/// Builds `stem + suffix + extension`, truncating the stem so the result fits in
/// [`MAX_NAME_BYTES`].
fn fit(name: &str, suffix: &str) -> String {
    let (stem, ext) = split_extension(name);
    let budget = MAX_NAME_BYTES.saturating_sub(suffix.len() + ext.len());
    format!("{}{suffix}{ext}", truncate_utf8(budget, stem))
}

/// Splits `name` into stem and extension (`archive.tar.gz` → `archive`, `.tar.gz`).
/// Hidden files without extension (`.bashrc`) have an empty extension.
fn split_extension(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for ext in COMPOUND_EXTENSIONS {
        if lower.len() > ext.len() && lower.ends_with(ext) {
            return name.split_at(name.len() - ext.len());
        }
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot < name.len() - 1 && name.len() - dot <= MAX_EXTENSION_BYTES => {
            name.split_at(dot)
        }
        _ => (name, ""),
    }
}

fn truncate_utf8(max_bytes: usize, s: &str) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_from_recognises_only_own_variants() {
        assert!(derives_from("rapport.pdf", "rapport.pdf"));
        assert!(derives_from("rapport.pdf", "rapport (2).pdf"));
        assert!(derives_from("rapport.pdf", "rapport (10).pdf"));
        assert!(!derives_from("rapport.pdf", "rapport (02).pdf"));
        assert!(!derives_from("rapport.pdf", "rapport ().pdf"));
        assert!(!derives_from("rapport.pdf", "rapport (2).txt"));
        assert!(!derives_from("rapport.pdf", "autre (2).pdf"));
    }

    #[test]
    fn drive_names_undo_escaping() {
        for name in ["a/b", ".", "..", "plain.txt", ""] {
            if !name.is_empty() {
                assert_eq!(drive_name(&base_name(name, None)), name);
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
            assert!(is_ignored(name), "{name}");
        }
        for name in ["rapport.odt", "swp", "4913.txt", "notes"] {
            assert!(!is_ignored(name), "{name}");
        }
    }

    #[test]
    fn first_free_skips_taken_names() {
        let taken = ["a.txt", "a (2).txt"];
        assert_eq!(first_free("a.txt", |n| taken.contains(&n)), "a (3).txt");
        assert_eq!(first_free("b.txt", |n| taken.contains(&n)), "b.txt");
    }

    #[test]
    fn invalid_names_are_escaped() {
        assert_eq!(base_name("a/b", None), "a\u{2215}b");
        assert_eq!(base_name("", None), "_");
        assert_eq!(base_name(".", None), "\u{2024}");
        assert_eq!(base_name("..", None), "\u{2025}");
        assert_eq!(base_name("nul\0byte", None), "nul_byte");
        assert_eq!(base_name("Plan", Some(".gdoc")), "Plan.gdoc");
    }

    #[test]
    fn long_names_are_truncated_on_char_boundaries_keeping_extension() {
        let long = format!("{}.pdf", "é".repeat(200)); // 400 bytes of stem
        let base = base_name(&long, None);
        assert!(base.len() <= MAX_NAME_BYTES);
        assert!(base.to_ascii_lowercase().ends_with(".pdf"));
        let suffixed = with_suffix(&base, 12);
        assert!(suffixed.len() <= MAX_NAME_BYTES);
        assert!(suffixed.ends_with(" (12).pdf"));
        assert!(derives_from(&base, &suffixed));
    }

    #[test]
    fn long_tails_are_not_extensions() {
        assert_eq!(
            with_suffix("notes.this is not an extension", 2),
            "notes.this is not an extension (2)"
        );
    }

    #[test]
    fn suffix_goes_before_the_extension() {
        assert_eq!(with_suffix("rapport.pdf", 2), "rapport (2).pdf");
        assert_eq!(with_suffix("archive.tar.gz", 2), "archive (2).tar.gz");
        assert_eq!(with_suffix("ARCHIVE.TAR.GZ", 3), "ARCHIVE (3).TAR.GZ");
        assert_eq!(with_suffix(".bashrc", 2), ".bashrc (2)");
        assert_eq!(with_suffix("Makefile", 2), "Makefile (2)");
        assert_eq!(with_suffix("trailing.", 2), "trailing. (2)");
        assert_eq!(with_suffix("photo.2024.jpg", 2), "photo.2024 (2).jpg");
    }
}
