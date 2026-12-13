//! Preferences from the window, written to `config.toml` with its comments and other keys.
//! Limits and intervals apply at once. The folder and the writing need a restart, for a new mount.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::upload::Uploader;
use lokaldrive_gdrive::files::DriveClient;
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike, value};

use crate::config::{self, Config};
use crate::{console, install};

/// The running daemon's settings that can change without a restart.
pub(crate) struct Live {
    pub config_path: PathBuf,
    pub downloads: Arc<Downloads<DriveClient>>,
    /// Where the running daemon is mounted, as the config writes it.
    pub mount_point: PathBuf,
    pub poll_interval_secs: Arc<AtomicU64>,
    pub thumbnail_max_bytes: Arc<AtomicU64>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
    pub writable: bool,
}

impl Live {
    /// Saves `prefs` and applies what can be; tells whether a restart is still needed.
    pub(crate) fn apply(&self, prefs: &Prefs) -> Result<bool> {
        match check_mount_point(Path::new(&prefs.mount_point), &self.mount_point) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let config = match save(&self.config_path, prefs) {
            Err(error) => return Err(error),
            Ok(config) => config,
        };
        let cache_max_bytes = match config.cache_max_bytes() {
            Err(error) => return Err(error),
            Ok(bytes) => bytes,
        };
        match self.downloads.set_max_bytes(cache_max_bytes) {
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        let thumbnail_max_bytes = match config.thumbnail_max_bytes() {
            Err(error) => return Err(error),
            Ok(bytes) => bytes,
        };
        self.thumbnail_max_bytes
            .store(thumbnail_max_bytes, Ordering::Relaxed);
        let poll_interval = match config.poll_interval() {
            Err(error) => return Err(error),
            Ok(interval) => interval,
        };
        self.poll_interval_secs
            .store(poll_interval.as_secs(), Ordering::Relaxed);
        match &self.uploader {
            None => {}
            Some(uploader) => {
                uploader.set_max_delete(config.safety.max_delete);
            }
        }
        return self.restart_needed(&config);
    }

    pub(crate) fn current(&self) -> Result<Prefs> {
        let config = match Config::load(&self.config_path) {
            Err(error) => return Err(error),
            Ok(config) => config,
        };
        let mut prefs = match prefs_of(&config) {
            Err(error) => return Err(error),
            Ok(prefs) => prefs,
        };
        let needed = match self.restart_needed(&config) {
            Err(error) => return Err(error),
            Ok(needed) => needed,
        };
        prefs.restart_needed = needed;
        return Ok(prefs);
    }

    fn restart_needed(&self, config: &Config) -> Result<bool> {
        let mount_point = match config.mount_point() {
            Err(error) => return Err(error),
            Ok(mount_point) => mount_point,
        };
        return Ok(mount_point != self.mount_point || config.read_only == self.writable);
    }
}

/// What the window shows and edits. Sizes in bytes, the interval in seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Prefs {
    pub cache_max_bytes: u64,
    pub max_delete: usize,
    /// Absolute path.
    pub mount_point: String,
    pub poll_interval_secs: u64,
    pub read_only: bool,
    /// The saved folder or writing setting differs from the running one (answer only).
    #[serde(default)]
    pub restart_needed: bool,
    pub thumbnail_max_bytes: u64,
}

/// `lokaldrive setup`: the folder and writing chosen before the first start (the window's
/// first-start assistant). The other settings keep their values.
pub(crate) fn setup(config_path: &Path, mount_point: &Path, read_only: bool) -> Result<()> {
    let config = match Config::load(config_path) {
        Err(error) => return Err(error),
        Ok(config) => config,
    };
    let saved_mount_point = match config.mount_point() {
        Err(error) => return Err(error),
        Ok(path) => path,
    };
    match check_mount_point(mount_point, &saved_mount_point) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    let mut prefs = match prefs_of(&config) {
        Err(error) => return Err(error),
        Ok(prefs) => prefs,
    };
    prefs.mount_point = mount_point.display().to_string();
    prefs.read_only = read_only;
    match save(config_path, &prefs) {
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let access = if read_only { ", read-only" } else { "" };
    console::line(&format!(
        "My Drive will appear in {}{access}.",
        mount_point.display()
    ));
    return Ok(());
}

/// A new folder must be absolute, outside the Drive, and empty (or not exist yet).
fn check_mount_point(new: &Path, running: &Path) -> Result<()> {
    if new == running {
        return Ok(());
    }
    if !new.is_absolute() {
        bail!("{} is not an absolute path", new.display());
    }
    // The window can give the path of the config or the real path.
    let (real_new, real_running) = (config::real_path(new), config::real_path(running));
    if real_new == real_running {
        return Ok(());
    }
    if new.starts_with(running) || real_new.starts_with(&real_running) {
        bail!("the folder cannot be inside the Drive folder itself");
    }
    if new.exists() {
        let mut entries = match fs::read_dir(new)
            .with_context(|| format!("{} is not a usable folder", new.display()))
        {
            Err(error) => return Err(error),
            Ok(entries) => entries,
        };
        if entries.next().is_some() {
            bail!("{} is not empty", new.display());
        }
    }
    return Ok(());
}

/// `text` with the keys of `prefs` set, the rest (comments, other keys) unchanged.
fn edit(home: &Path, prefs: &Prefs, text: &str) -> Result<String> {
    let mut doc: DocumentMut = match text.parse().context("invalid configuration") {
        Err(error) => return Err(error),
        Ok(doc) => doc,
    };
    let mount_point = match Path::new(&prefs.mount_point).strip_prefix(home) {
        Err(_) => prefs.mount_point.clone(),
        Ok(rest) => format!("~/{}", rest.display()),
    };
    set(&mut doc, "mount_point", value(mount_point));
    set(
        &mut doc,
        "poll_interval",
        value(format!("{}s", prefs.poll_interval_secs)),
    );
    set(&mut doc, "read_only", value(prefs.read_only));
    let cache = match table(&mut doc, "cache") {
        Err(error) => return Err(error),
        Ok(cache) => cache,
    };
    cache.insert("max_size", value(size_text(prefs.cache_max_bytes)));
    cache.insert(
        "thumbnail_max_size",
        value(size_text(prefs.thumbnail_max_bytes)),
    );
    let safety = match table(&mut doc, "safety") {
        Err(error) => return Err(error),
        Ok(safety) => safety,
    };
    let max_delete = match i64::try_from(prefs.max_delete) {
        Err(error) => return Err(error.into()),
        Ok(count) => count,
    };
    safety.insert("max_delete", value(max_delete));
    return Ok(doc.to_string());
}

fn prefs_of(config: &Config) -> Result<Prefs> {
    let cache_max_bytes = match config.cache_max_bytes() {
        Err(error) => return Err(error),
        Ok(bytes) => bytes,
    };
    let mount_point = match config.mount_point() {
        Err(error) => return Err(error),
        Ok(path) => path,
    };
    let poll_interval = match config.poll_interval() {
        Err(error) => return Err(error),
        Ok(interval) => interval,
    };
    let thumbnail_max_bytes = match config.thumbnail_max_bytes() {
        Err(error) => return Err(error),
        Ok(bytes) => bytes,
    };
    return Ok(Prefs {
        cache_max_bytes,
        max_delete: config.safety.max_delete,
        mount_point: mount_point.display().to_string(),
        poll_interval_secs: poll_interval.as_secs(),
        read_only: config.read_only,
        restart_needed: false,
        thumbnail_max_bytes,
    });
}

/// Writes `prefs` into the configuration file, keeping its comments and other keys.
fn save(config_path: &Path, prefs: &Prefs) -> Result<Config> {
    let text = match fs::read_to_string(config_path) {
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("cannot read the configuration"),
        Ok(text) => text,
    };
    let home = match config::home() {
        Err(error) => return Err(error),
        Ok(home) => home,
    };
    let updated = match edit(&home, prefs, &text) {
        Err(error) => return Err(error),
        Ok(updated) => updated,
    };
    let config = match Config::parse(&updated) {
        Err(error) => return Err(error),
        Ok(config) => config,
    };
    match install::write_atomic(updated.as_bytes(), 0o644, config_path) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    return Ok(config);
}

/// Sets `key` of `doc`. The comments around a key that exists stay: `insert` would remove them.
fn set(doc: &mut DocumentMut, key: &str, item: Item) {
    *doc.entry(key).or_insert(Item::None) = item;
}

/// `10G`, `500M` or a plain number of bytes, as `config.toml` writes sizes (decimal units).
fn size_text(bytes: u64) -> String {
    if bytes == 0 {
        return "0".to_owned();
    }
    for (size, unit) in [(1_000_000_000, "G"), (1_000_000, "M")] {
        if bytes.is_multiple_of(size) {
            match bytes.checked_div(size) {
                None => {}
                Some(count) => return format!("{count}{unit}"),
            }
        }
    }
    return bytes.to_string();
}

/// The table `key` of `doc`, made when missing. A file edited by hand may hold something else
/// there: an error, where indexing would panic.
fn table<'doc>(doc: &'doc mut DocumentMut, key: &str) -> Result<&'doc mut dyn TableLike> {
    return doc
        .entry(key)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("invalid configuration: `{key}` must be a table"));
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_key_that_is_not_a_table_is_an_error() {
        // Edited by hand: `cache` must hold `max_size`, it is a number here.
        let error = edit(Path::new("/home/u"), &prefs(), "cache = 5\n").unwrap_err();
        assert!(error.to_string().contains("cache"), "{error}");
    }

    #[test]
    fn an_empty_file_gets_every_key() {
        let out = edit(Path::new("/elsewhere"), &prefs(), "").unwrap();
        let config = Config::parse(&out).unwrap();
        assert_eq!(config.mount_point, "/home/u/Drive");
        assert_eq!(config.safety.max_delete, 100);
    }

    #[test]
    fn editing_keeps_comments_and_other_keys() {
        let text = "# My settings\nmount_point = \"~/GoogleDrive\" # here\n\
                    full_resync_interval = \"12h\"\n\n[cache]\nmax_size = \"10G\"\n";
        let out = edit(Path::new("/home/u"), &prefs(), text).unwrap();
        assert!(out.starts_with("# My settings\n"), "{out}");
        assert!(out.contains("full_resync_interval = \"12h\""));
        let config = Config::parse(&out).unwrap();
        assert_eq!(config.mount_point, "~/Drive");
        assert_eq!(config.cache_max_bytes().unwrap(), 20_000_000_000);
        assert_eq!(config.thumbnail_max_bytes().unwrap(), 5_000_000);
        assert_eq!(config.poll_interval().unwrap().as_secs(), 60);
        assert_eq!(config.safety.max_delete, 100);
        assert!(!config.read_only);
    }

    fn prefs() -> Prefs {
        return Prefs {
            cache_max_bytes: 20_000_000_000,
            max_delete: 100,
            mount_point: "/home/u/Drive".to_owned(),
            poll_interval_secs: 60,
            read_only: false,
            restart_needed: false,
            thumbnail_max_bytes: 5_000_000,
        };
    }

    #[test]
    fn setup_writes_the_folder_and_writing_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# mine\n[cache]\nmax_size = \"20G\"\n").unwrap();
        let folder = dir.path().join("Drive");
        setup(&path, &folder, false).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.mount_point().unwrap(), folder);
        assert!(!config.read_only);
        assert_eq!(config.cache_max_bytes().unwrap(), 20_000_000_000);
        // The comment stays above the table it introduces; new top-level keys go first.
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine\n[cache]\n"), "{text}");

        let full = dir.path().join("Full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("x"), b"x").unwrap();
        assert!(setup(&path, &full, false).is_err(), "not an empty folder");
    }

    #[test]
    fn sizes_are_written_in_the_largest_exact_unit() {
        assert_eq!(size_text(10_000_000_000), "10G");
        assert_eq!(size_text(500_000_000), "500M");
        assert_eq!(size_text(1234), "1234");
        assert_eq!(size_text(0), "0");
    }

    #[test]
    fn the_new_folder_must_be_empty_and_outside_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        let running = dir.path().join("Drive");
        assert!(check_mount_point(&running, &running).is_ok(), "unchanged");
        check_mount_point(&dir.path().join("New"), &running).unwrap();
        assert!(check_mount_point(&running.join("sub"), &running).is_err());
        assert!(check_mount_point(Path::new("relative"), &running).is_err());
        let full = dir.path().join("Full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("x"), b"x").unwrap();
        assert!(check_mount_point(&full, &running).is_err());

        // Through a symbolic link: the same folder, and a folder inside it.
        fs::create_dir_all(&running).unwrap();
        let link = dir.path().join("link");
        symlink(dir.path(), &link).unwrap();
        check_mount_point(&link.join("Drive"), &running).unwrap();
        assert!(check_mount_point(&link.join("Drive/sub"), &running).is_err());
    }
}
