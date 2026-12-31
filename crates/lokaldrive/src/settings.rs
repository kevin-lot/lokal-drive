//! Preferences from the window, written to `config.toml` with its comments and other keys.
//! Limits and intervals apply at once. The folder and the writing need a restart, for a new mount.

use std::fs;
use std::io;
use std::io::ErrorKind;
use std::num::TryFromIntError;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use lokaldrive_core::cache::ContentError;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::upload::Uploader;
use lokaldrive_exit::OrError as _;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_paths::MountPoint;
use serde::Deserialize;
use serde::Serialize;
use toml_edit::DocumentMut;
use toml_edit::Item;
use toml_edit::TableLike;
use toml_edit::value;

use crate::config;
use crate::config::Config;
use crate::config::ConfigError;
use crate::console;
use crate::install;
use crate::install::InstallError;

/// Why the preferences cannot be read or saved.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SettingsError {
    #[error("{0}")]
    Cache(#[source] ContentError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("the folder cannot be inside the Drive folder itself")]
    InsideDrive,
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error("invalid max_delete: {0}")]
    MaxDelete(#[source] TryFromIntError),
    #[error("invalid configuration: `{0}` must be a table")]
    NotATable(&'static str),
    #[error("{0} is not an absolute path")]
    NotAbsolute(MountPoint),
    #[error("{0} is not empty")]
    NotEmpty(MountPoint),
    #[error("cannot read the configuration: {0}")]
    Read(#[source] io::Error),
    #[error("invalid configuration: {0}")]
    Syntax(#[source] toml_edit::TomlError),
    #[error("{path} is not a usable folder: {source}")]
    Unusable { path: MountPoint, source: io::Error },
}

/// The running daemon's settings that can change without a restart.
pub(crate) struct Live {
    pub config_path: PathBuf,
    pub downloads: Arc<Downloads<DriveClient>>,
    /// Where the running daemon is mounted, as the config writes it.
    pub mount_point: MountPoint,
    pub poll_interval_secs: Arc<AtomicU64>,
    pub thumbnail_max_bytes: Arc<AtomicU64>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
    pub writable: bool,
}

impl Live {
    /// Saves `prefs` and applies what can be; tells whether a restart is still needed.
    pub(crate) fn apply(
        &self,
        prefs: &Prefs,
    ) -> Result<bool, SettingsError> {
        check_mount_point(&prefs.mount_point, &self.mount_point).or_error()?;
        let config = save(&self.config_path, prefs).or_error()?;
        let cache_max_bytes = config.cache_max_bytes().or_error()?;
        self.downloads
            .set_max_bytes(cache_max_bytes)
            .map_err(SettingsError::Cache)
            .or_error()?;
        let thumbnail_max_bytes = config.thumbnail_max_bytes().or_error()?;
        self.thumbnail_max_bytes.store(thumbnail_max_bytes, Ordering::Relaxed);
        let poll_interval = config.poll_interval().or_error()?;
        self.poll_interval_secs.store(
            poll_interval.as_secs(),
            Ordering::Relaxed,
        );
        match &self.uploader {
            None => {}
            Some(uploader) => {
                uploader.set_max_delete(config.safety.max_delete);
            }
        }
        return self.restart_needed(&config);
    }

    pub(crate) fn current(&self) -> Result<Prefs, SettingsError> {
        let config = Config::load(&self.config_path).or_error()?;
        let mut prefs = prefs_of(&config).or_error()?;
        let needed = self.restart_needed(&config).or_error()?;
        prefs.restart_needed = needed;
        return Ok(prefs);
    }

    fn restart_needed(
        &self,
        config: &Config,
    ) -> Result<bool, SettingsError> {
        let mount_point = config.mount_point().or_error()?;
        return Ok(mount_point != self.mount_point || config.read_only == self.writable);
    }
}

/// What the window shows and edits. Sizes in bytes, the interval in seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Prefs {
    pub cache_max_bytes: u64,
    pub max_delete: usize,
    /// Absolute path.
    pub mount_point: MountPoint,
    pub poll_interval_secs: u64,
    pub read_only: bool,
    /// The saved folder or writing setting differs from the running one (answer only).
    #[serde(default)]
    pub restart_needed: bool,
    pub thumbnail_max_bytes: u64,
}

/// `lokaldrive setup`: the folder and writing chosen before the first start (the window's
/// first-start assistant). The other settings keep their values.
pub(crate) fn setup(
    config_path: &Path,
    mount_point: &MountPoint,
    read_only: bool,
) -> Result<(), SettingsError> {
    let config = Config::load(config_path).or_error()?;
    let saved_mount_point = config.mount_point().or_error()?;
    check_mount_point(mount_point, &saved_mount_point).or_error()?;
    let mut prefs = prefs_of(&config).or_error()?;
    prefs.mount_point = mount_point.clone();
    prefs.read_only = read_only;
    save(config_path, &prefs).or_error()?;
    let access = access_text(read_only);
    console::line(&format!(
        "My Drive will appear in {mount_point}{access}."
    ));
    return Ok(());
}

/// The end of the confirmation of `setup`: nothing when writing is on.
const fn access_text(read_only: bool) -> &'static str {
    if read_only {
        return ", read-only";
    }
    return "";
}

/// A new folder must be absolute, outside the Drive, and empty (or not exist yet).
fn check_mount_point(
    new: &MountPoint,
    running: &MountPoint,
) -> Result<(), SettingsError> {
    if new == running {
        return Ok(());
    }
    if !new.as_path().is_absolute() {
        return Err(SettingsError::NotAbsolute(new.clone()));
    }
    // The window can give the path of the config or the real path.
    let (real_new, real_running) = (
        config::real_path(new),
        config::real_path(running),
    );
    if real_new == real_running {
        return Ok(());
    }
    if new.as_path().starts_with(running.as_path()) || real_new.as_path().starts_with(real_running.as_path()) {
        return Err(SettingsError::InsideDrive);
    }
    if new.as_path().exists() {
        let mut entries = fs::read_dir(new.as_path())
            .map_err(|source| {
                return SettingsError::Unusable {
                    path: new.clone(),
                    source,
                };
            })
            .or_error()?;
        if entries.next().is_some() {
            return Err(SettingsError::NotEmpty(new.clone()));
        }
    }
    return Ok(());
}

/// `text` with the keys of `prefs` set, the rest (comments, other keys) unchanged.
fn edit(
    home: &Path,
    prefs: &Prefs,
    text: &str,
) -> Result<String, SettingsError> {
    let mut doc: DocumentMut = text.parse().map_err(SettingsError::Syntax).or_error()?;
    let mount_point = match prefs.mount_point.as_path().strip_prefix(home) {
        Err(_) => prefs.mount_point.to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
    };
    set(
        &mut doc,
        "mount_point",
        value(mount_point),
    );
    set(
        &mut doc,
        "poll_interval",
        value(format!("{}s", prefs.poll_interval_secs)),
    );
    set(
        &mut doc,
        "read_only",
        value(prefs.read_only),
    );
    let cache = table(&mut doc, "cache").or_error()?;
    cache.insert(
        "max_size",
        value(size_text(prefs.cache_max_bytes)),
    );
    cache.insert(
        "thumbnail_max_size",
        value(size_text(prefs.thumbnail_max_bytes)),
    );
    let safety = table(&mut doc, "safety").or_error()?;
    let max_delete = i64::try_from(prefs.max_delete)
        .map_err(SettingsError::MaxDelete)
        .or_error()?;
    safety.insert("max_delete", value(max_delete));
    return Ok(doc.to_string());
}

fn prefs_of(config: &Config) -> Result<Prefs, SettingsError> {
    let cache_max_bytes = config.cache_max_bytes().or_error()?;
    let mount_point = config.mount_point().or_error()?;
    let poll_interval = config.poll_interval().or_error()?;
    let thumbnail_max_bytes = config.thumbnail_max_bytes().or_error()?;
    return Ok(Prefs {
        cache_max_bytes,
        max_delete: config.safety.max_delete,
        mount_point,
        poll_interval_secs: poll_interval.as_secs(),
        read_only: config.read_only,
        restart_needed: false,
        thumbnail_max_bytes,
    });
}

/// Writes `prefs` into the configuration file, keeping its comments and other keys.
fn save(
    config_path: &Path,
    prefs: &Prefs,
) -> Result<Config, SettingsError> {
    let text = match fs::read_to_string(config_path) {
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(SettingsError::Read(error)),
        Ok(text) => text,
    };
    let home = config::home().or_error()?;
    let updated = edit(&home, prefs, &text).or_error()?;
    let config = Config::parse(&updated).or_error()?;
    install::write_atomic(updated.as_bytes(), 0o644, config_path).or_error()?;
    return Ok(config);
}

/// Sets `key` of `doc`. The comments around a key that exists stay: `insert` would remove them.
fn set(
    doc: &mut DocumentMut,
    key: &str,
    item: Item,
) {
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
fn table<'doc>(
    doc: &'doc mut DocumentMut,
    key: &'static str,
) -> Result<&'doc mut dyn TableLike, SettingsError> {
    return doc
        .entry(key)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or(SettingsError::NotATable(key));
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_key_that_is_not_a_table_is_an_error() {
        // Edited by hand: `cache` must hold `max_size`, it is a number here.
        let error = edit(
            Path::new("/home/u"),
            &prefs(),
            "cache = 5\n",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("cache"),
            "{error}"
        );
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
        assert!(
            out.starts_with("# My settings\n"),
            "{out}"
        );
        assert!(out.contains("full_resync_interval = \"12h\""));
        let config = Config::parse(&out).unwrap();
        assert_eq!(config.mount_point, "~/Drive");
        assert_eq!(
            config.cache_max_bytes().unwrap(),
            20_000_000_000
        );
        assert_eq!(
            config.thumbnail_max_bytes().unwrap(),
            5_000_000
        );
        assert_eq!(
            config.poll_interval().unwrap().as_secs(),
            60
        );
        assert_eq!(config.safety.max_delete, 100);
        assert!(!config.read_only);
    }

    fn prefs() -> Prefs {
        return Prefs {
            cache_max_bytes: 20_000_000_000,
            max_delete: 100,
            mount_point: MountPoint::new("/home/u/Drive"),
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
        fs::write(
            &path,
            "# mine\n[cache]\nmax_size = \"20G\"\n",
        )
        .unwrap();
        let folder = MountPoint::new(dir.path().join("Drive"));
        setup(&path, &folder, false).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.mount_point().unwrap(), folder);
        assert!(!config.read_only);
        assert_eq!(
            config.cache_max_bytes().unwrap(),
            20_000_000_000
        );
        // The comment stays above the table it introduces; new top-level keys go first.
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine\n[cache]\n"),
            "{text}"
        );

        let full = dir.path().join("Full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("x"), b"x").unwrap();
        assert!(
            setup(&path, &MountPoint::new(full), false).is_err(),
            "not an empty folder"
        );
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
        let at = |relative: &str| return MountPoint::new(dir.path().join(relative));
        let running = at("Drive");
        assert!(
            check_mount_point(&running, &running).is_ok(),
            "unchanged"
        );
        check_mount_point(&at("New"), &running).unwrap();
        assert!(check_mount_point(&at("Drive/sub"), &running).is_err());
        assert!(check_mount_point(&MountPoint::new("relative"), &running).is_err());
        let full = dir.path().join("Full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("x"), b"x").unwrap();
        assert!(check_mount_point(&at("Full"), &running).is_err());

        // Through a symbolic link: the same folder, and a folder inside it.
        fs::create_dir_all(running.as_path()).unwrap();
        symlink(dir.path(), dir.path().join("link")).unwrap();
        check_mount_point(&at("link/Drive"), &running).unwrap();
        assert!(check_mount_point(&at("link/Drive/sub"), &running).is_err());
    }
}
