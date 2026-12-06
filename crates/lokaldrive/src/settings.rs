//! Preferences from the window, written to `config.toml` with its comments and other keys.
//! Limits and intervals apply at once. The folder and the writing need a restart, for a new mount.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::upload::Uploader;
use lokaldrive_gdrive::DriveClient;
use serde::{Deserialize, Serialize};

use crate::config::{self, Config};

/// The running daemon's settings that can change without a restart.
pub struct Live {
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
    pub fn apply(&self, prefs: &Prefs) -> Result<bool> {
        check_mount_point(Path::new(&prefs.mount_point), &self.mount_point)?;
        let config = save(&self.config_path, prefs)?;
        self.downloads.set_max_bytes(config.cache_max_bytes()?)?;
        self.thumbnail_max_bytes
            .store(config.thumbnail_max_bytes()?, Ordering::Relaxed);
        self.poll_interval_secs
            .store(config.poll_interval()?.as_secs(), Ordering::Relaxed);
        if let Some(uploader) = &self.uploader {
            uploader.set_max_delete(config.safety.max_delete);
        }
        self.restart_needed(&config)
    }

    pub fn current(&self) -> Result<Prefs> {
        let config = Config::load(&self.config_path)?;
        let mut prefs = prefs_of(&config)?;
        prefs.restart_needed = self.restart_needed(&config)?;
        Ok(prefs)
    }

    fn restart_needed(&self, config: &Config) -> Result<bool> {
        Ok(config.mount_point()? != self.mount_point || config.read_only == self.writable)
    }
}

/// What the window shows and edits. Sizes in bytes, the interval in seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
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
pub fn setup(config_path: &Path, mount_point: &Path, read_only: bool) -> Result<()> {
    let config = Config::load(config_path)?;
    check_mount_point(mount_point, &config.mount_point()?)?;
    let prefs = Prefs {
        mount_point: mount_point.display().to_string(),
        read_only,
        ..prefs_of(&config)?
    };
    save(config_path, &prefs)?;
    if read_only {
        println!(
            "My Drive will appear in {}, read-only.",
            mount_point.display()
        );
        return Ok(());
    }
    println!("My Drive will appear in {}.", mount_point.display());
    Ok(())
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
        let mut entries = std::fs::read_dir(new)
            .with_context(|| format!("{} is not a usable folder", new.display()))?;
        if entries.next().is_some() {
            bail!("{} is not empty", new.display());
        }
    }
    Ok(())
}

/// `text` with the keys of `prefs` set, the rest (comments, other keys) unchanged.
fn edit(home: &Path, prefs: &Prefs, text: &str) -> Result<String> {
    use toml_edit::value;
    let mut doc: toml_edit::DocumentMut = text.parse().context("invalid configuration")?;
    let mount_point = match Path::new(&prefs.mount_point).strip_prefix(home) {
        Err(_) => prefs.mount_point.clone(),
        Ok(rest) => format!("~/{}", rest.display()),
    };
    doc["mount_point"] = value(mount_point);
    doc["poll_interval"] = value(format!("{}s", prefs.poll_interval_secs));
    doc["read_only"] = value(prefs.read_only);
    let cache = table(&mut doc, "cache")?;
    cache.insert("max_size", value(size_text(prefs.cache_max_bytes)));
    cache.insert(
        "thumbnail_max_size",
        value(size_text(prefs.thumbnail_max_bytes)),
    );
    table(&mut doc, "safety")?.insert("max_delete", value(i64::try_from(prefs.max_delete)?));
    Ok(doc.to_string())
}

fn prefs_of(config: &Config) -> Result<Prefs> {
    Ok(Prefs {
        cache_max_bytes: config.cache_max_bytes()?,
        max_delete: config.safety.max_delete,
        mount_point: config.mount_point()?.display().to_string(),
        poll_interval_secs: config.poll_interval()?.as_secs(),
        read_only: config.read_only,
        restart_needed: false,
        thumbnail_max_bytes: config.thumbnail_max_bytes()?,
    })
}

/// Writes `prefs` into the configuration file, keeping its comments and other keys.
fn save(config_path: &Path, prefs: &Prefs) -> Result<Config> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("cannot read the configuration"),
    };
    let updated = edit(&config::home()?, prefs, &text)?;
    let config = Config::parse(&updated)?;
    crate::install::write_atomic(updated.as_bytes(), 0o644, config_path)?;
    Ok(config)
}

/// `10G`, `500M` or a plain number of bytes, as `config.toml` writes sizes (decimal units).
fn size_text(bytes: u64) -> String {
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    match bytes {
        0 => "0".to_owned(),
        b if b % GB == 0 => format!("{}G", b / GB),
        b if b % MB == 0 => format!("{}M", b / MB),
        b => b.to_string(),
    }
}

/// The table `key` of `doc`, made when missing. A file edited by hand may hold something else
/// there: an error, where indexing would panic.
fn table<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    key: &str,
) -> Result<&'a mut dyn toml_edit::TableLike> {
    doc.entry(key)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("invalid configuration: `{key}` must be a table"))
}

#[cfg(test)]
mod tests {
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
        Prefs {
            cache_max_bytes: 20_000_000_000,
            max_delete: 100,
            mount_point: "/home/u/Drive".to_owned(),
            poll_interval_secs: 60,
            read_only: false,
            restart_needed: false,
            thumbnail_max_bytes: 5_000_000,
        }
    }

    #[test]
    fn setup_writes_the_folder_and_writing_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\n[cache]\nmax_size = \"20G\"\n").unwrap();
        let folder = dir.path().join("Drive");
        setup(&path, &folder, false).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.mount_point().unwrap(), folder);
        assert!(!config.read_only);
        assert_eq!(config.cache_max_bytes().unwrap(), 20_000_000_000);
        // The comment stays above the table it introduces; new top-level keys go first.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine\n[cache]\n"), "{text}");

        let full = dir.path().join("Full");
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("x"), b"x").unwrap();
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
        assert!(check_mount_point(&dir.path().join("New"), &running).is_ok());
        assert!(check_mount_point(&running.join("sub"), &running).is_err());
        assert!(check_mount_point(Path::new("relative"), &running).is_err());
        let full = dir.path().join("Full");
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("x"), b"x").unwrap();
        assert!(check_mount_point(&full, &running).is_err());

        // Through a symbolic link: the same folder, and a folder inside it.
        std::fs::create_dir(&running).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(check_mount_point(&link.join("Drive"), &running).is_ok());
        assert!(check_mount_point(&link.join("Drive/sub"), &running).is_err());
    }
}
