//! User configuration (`~/.config/lokaldrive/config.toml`) and XDG paths.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, iter};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CacheConfig {
    /// Budget of the content cache (e.g. `10G`, `500M`).
    pub max_size: String,
    /// Largest online-only file a thumbnailer may download (`0` never downloads).
    pub thumbnail_max_size: String,
}

impl Default for CacheConfig {
    fn default() -> Self {
        return Self {
            max_size: "10G".to_owned(),
            thumbnail_max_size: "10M".to_owned(),
        };
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub cache: CacheConfig,
    /// How often a complete listing double-checks the change log (e.g. `24h`).
    pub full_resync_interval: String,
    /// Where My Drive is mounted; `~/` is expanded.
    pub mount_point: String,
    /// How often the change log is polled (e.g. `15s`).
    pub poll_interval: String,
    /// No local change is accepted nor sent to Drive (the default while rclone runs alongside).
    pub read_only: bool,
    pub safety: SafetyConfig,
}

impl Config {
    pub(crate) fn cache_max_bytes(&self) -> Result<u64> {
        return parse_size(&self.cache.max_size);
    }

    pub(crate) fn full_resync_interval(&self) -> Result<Duration> {
        let interval = match parse_duration(&self.full_resync_interval).with_context(|| {
            return format!(
                "invalid full_resync_interval {:?}",
                self.full_resync_interval
            );
        }) {
            Err(error) => return Err(error),
            Ok(interval) => interval,
        };
        if interval < Duration::from_secs(3600) {
            bail!("full_resync_interval must be at least 1h");
        }
        return Ok(interval);
    }

    /// Reads the configuration file; a missing file means defaults.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
            Ok(text) => {
                return Self::parse(&text).with_context(|| format!("invalid {}", path.display()));
            }
        }
    }

    pub(crate) fn mount_point(&self) -> Result<PathBuf> {
        return expand_home(&self.mount_point);
    }

    /// Parses and validates the text of a configuration file.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let config: Self = match toml::from_str(text) {
            Err(error) => return Err(error.into()),
            Ok(config) => config,
        };
        match config.validate() {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        return Ok(config);
    }

    pub(crate) fn poll_interval(&self) -> Result<Duration> {
        let interval = match parse_duration(&self.poll_interval)
            .with_context(|| format!("invalid poll_interval {:?}", self.poll_interval))
        {
            Err(error) => return Err(error),
            Ok(interval) => interval,
        };
        if interval < Duration::from_secs(5) {
            bail!("poll_interval must be at least 5s");
        }
        return Ok(interval);
    }

    pub(crate) fn thumbnail_max_bytes(&self) -> Result<u64> {
        return parse_size(&self.cache.thumbnail_max_size);
    }

    fn validate(&self) -> Result<()> {
        match self.thumbnail_max_bytes() {
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        match self.poll_interval() {
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        match self.full_resync_interval() {
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        match self.cache_max_bytes() {
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        return Ok(());
    }
}

impl Default for Config {
    fn default() -> Self {
        return Self {
            cache: CacheConfig::default(),
            full_resync_interval: "24h".to_owned(),
            mount_point: "~/LokalDrive".to_owned(),
            poll_interval: "15s".to_owned(),
            read_only: true,
            safety: SafetyConfig::default(),
        };
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SafetyConfig {
    /// More pending local deletions than this wait for `lokaldrive resume --confirm`.
    pub max_delete: usize,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        return Self { max_delete: 50 };
    }
}

pub(crate) fn cache_dir() -> Result<PathBuf> {
    return xdg(".cache", "XDG_CACHE_HOME");
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    return xdg(".config", "XDG_CONFIG_HOME");
}

pub(crate) fn data_dir() -> Result<PathBuf> {
    return xdg(".local/share", "XDG_DATA_HOME");
}

pub(crate) fn home() -> Result<PathBuf> {
    let home = match env::var_os("HOME").context("HOME is not set") {
        Err(error) => return Err(error),
        Ok(home) => home,
    };
    return Ok(PathBuf::from(home));
}

/// Parses `10G`, `500M`, `1.5T`, `4096`…: decimal units like the desktop shows sizes
/// (`10G` = 10 000 000 000 bytes), binary ones with `iB` (`10GiB`); an optional `B` suffix.
pub(crate) fn parse_size(text: &str) -> Result<u64> {
    let upper = text.trim().to_ascii_uppercase();
    let (without_b, binary) = match upper.strip_suffix("IB") {
        None => (upper.strip_suffix('B').unwrap_or(&upper), false),
        Some(rest) => (rest, true),
    };
    let (number, unit) = without_b
        .find(|letter: char| return letter.is_ascii_alphabetic())
        .and_then(|start| return without_b.split_at_checked(start))
        .unwrap_or((without_b, ""));
    let power = match unit {
        "" => 0,
        "G" => 3,
        "K" => 1,
        "M" => 2,
        "T" => 4,
        _ => bail!("invalid size {text:?} (expected e.g. 500M or 10G)"),
    };
    let size = unit_base(binary).checked_pow(power).and_then(|multiplier| {
        let digits = number.trim();
        return scaled(digits.strip_prefix('+').unwrap_or(digits), multiplier);
    });
    return size.with_context(|| return format!("invalid size {text:?}"));
}

/// `path` without symbolic links. The end that does not exist yet, or a dead mount at the end,
/// stays as it is: only the existing start resolves.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut existing = path;
    loop {
        match fs::canonicalize(existing) {
            Err(_) => {}
            Ok(real) => {
                return rest
                    .iter()
                    .rev()
                    .fold(real, |real, name| return real.join(name));
            }
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn expand_home(path: &str) -> Result<PathBuf> {
    let rest = match path.strip_prefix("~/") {
        None if path == "~" => return home(),
        None => return Ok(PathBuf::from(path)),
        Some(rest) => rest,
    };
    match home() {
        Err(error) => return Err(error),
        Ok(home) => return Ok(home.join(rest)),
    }
}

/// A duration of `config.toml` (`15s`, `1h 30m`, `1d`), with a day of 24 hours. Months and
/// years have no fixed length: they are refused.
fn parse_duration(text: &str) -> Result<Duration> {
    let span = match text.trim().parse::<jiff::Span>() {
        Err(error) => {
            return Err(error.into());
        }
        Ok(span) => span,
    };
    let duration = match span.to_duration(jiff::SpanRelativeTo::days_are_24_hours()) {
        Err(error) => return Err(error.into()),
        Ok(duration) => duration,
    };
    return Duration::try_from(duration).map_err(Into::into);
}

/// `number` (`1.5`, without a sign) times `multiplier`, rounded down. A size past `u64` is the
/// largest size.
fn scaled(number: &str, multiplier: u64) -> Option<u64> {
    /// More digits do not change the bytes.
    const FRACTION_DIGITS: usize = 18;
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let is_digit = |byte: u8| return byte.is_ascii_digit();
    if !whole.bytes().all(is_digit) || !fraction.bytes().all(is_digit) {
        return None;
    }
    let padded: String = fraction
        .chars()
        .chain(iter::repeat('0'))
        .take(FRACTION_DIGITS)
        .collect();
    let units = match format!("0{whole}{padded}").parse::<u128>() {
        Err(_) => return Some(u64::MAX),
        Ok(units) => units,
    };
    let scale = match u32::try_from(FRACTION_DIGITS)
        .ok()
        .and_then(|digits| return 10_u128.checked_pow(digits))
    {
        None => return None,
        Some(scale) => scale,
    };
    let bytes = units
        .checked_mul(u128::from(multiplier))
        .map_or(u128::MAX, |product| return product.div_euclid(scale));
    return Some(u64::try_from(bytes).unwrap_or(u64::MAX));
}

/// 1024 for `KiB`, `MiB`…; 1000 for `K`, `M`…
const fn unit_base(binary: bool) -> u64 {
    if binary {
        return 1024;
    }
    return 1000;
}

fn xdg(fallback: &str, var: &str) -> Result<PathBuf> {
    match env::var_os(var).filter(|value| return !value.is_empty()) {
        None => {}
        Some(dir) => return Ok(PathBuf::from(dir).join("lokaldrive")),
    }
    match home() {
        Err(error) => return Err(error),
        Ok(home) => return Ok(home.join(fallback).join("lokaldrive")),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn durations_keep_the_meaning_they_had() {
        // The forms that humantime read, with the same values.
        for (text, secs) in [
            ("15s", 15),
            ("10 sec", 10),
            ("90 seconds", 90),
            ("5m", 300),
            ("5min", 300),
            ("1h30m", 5400),
            ("1h 30m", 5400),
            ("24h", 86_400),
            ("12 hours", 43_200),
            ("1d", 86_400),
            ("2 days", 172_800),
            ("1w", 604_800),
        ] {
            assert_eq!(parse_duration(text).unwrap().as_secs(), secs, "{text}");
        }
        for text in ["1 month", "-5s", "soon", ""] {
            assert!(parse_duration(text).is_err(), "{text}");
        }
    }

    #[test]
    fn missing_file_means_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load(&dir.path().join("absent.toml")).unwrap();
        assert!(config.read_only, "writing to Drive is opt-in");
        assert_eq!(config.safety.max_delete, 50);
        assert_eq!(config.poll_interval().unwrap(), Duration::from_secs(15));
        assert_eq!(config.cache_max_bytes().unwrap(), 10_000_000_000);
        assert!(config.mount_point().unwrap().ends_with("LokalDrive"));
    }

    #[test]
    fn parses_and_validates_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "mount_point = \"/mnt/drive\"\npoll_interval = \"1m\"\nread_only = false\n\
             [cache]\nmax_size = \"2G\"\n[safety]\nmax_delete = 5\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.mount_point().unwrap(), PathBuf::from("/mnt/drive"));
        assert_eq!(config.poll_interval().unwrap(), Duration::from_secs(60));
        assert_eq!(config.cache_max_bytes().unwrap(), 2_000_000_000);
        assert!(!config.read_only);
        assert_eq!(config.safety.max_delete, 5);

        fs::write(&path, "poll_interval = \"1s\"\n").unwrap();
        assert!(
            Config::load(&path).is_err(),
            "too frequent polling is rejected"
        );
        fs::write(&path, "mount_pont = \"typo\"\n").unwrap();
        assert!(Config::load(&path).is_err(), "unknown keys are rejected");
    }

    #[test]
    fn real_paths_resolve_links_and_keep_the_missing_end() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(real.join("home")).unwrap();
        symlink(real.join("home"), real.join("link")).unwrap();
        assert_eq!(
            real_path(&real.join("link/new/Drive")),
            real.join("home/new/Drive")
        );
        assert_eq!(real_path(&real.join("home")), real.join("home"));
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("500M").unwrap(), 500_000_000);
        assert_eq!(parse_size("10G").unwrap(), 10_000_000_000);
        assert_eq!(parse_size("10GiB").unwrap(), 10_u64 << 30_u32);
        assert_eq!(parse_size("500mib").unwrap(), 500_u64 << 20_u32);
        assert_eq!(parse_size(" 2gb ").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("1.5T").unwrap(), 1_500_000_000_000);
        parse_size("10X").unwrap_err();
        parse_size("-1G").unwrap_err();
        parse_size("G").unwrap_err();
        parse_size(".").unwrap_err();
        assert_eq!(parse_size("0.1234567890123456789K").unwrap(), 123);
        assert_eq!(parse_size(".5K").unwrap(), 500);
        assert_eq!(parse_size("99999999999T").unwrap(), u64::MAX);
        assert_eq!(parse_size(&"9".repeat(60)).unwrap(), u64::MAX);
    }
}
