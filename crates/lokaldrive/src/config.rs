//! User configuration (`~/.config/lokaldrive/config.toml`) and XDG paths.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    /// Budget of the content cache (e.g. `10G`, `500M`).
    pub max_size: String,
    /// Largest online-only file a thumbnailer may download (`0` never downloads).
    pub thumbnail_max_size: String,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_size: "10G".to_owned(),
            thumbnail_max_size: "10M".to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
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
    pub fn cache_max_bytes(&self) -> Result<u64> {
        parse_size(&self.cache.max_size)
    }

    pub fn full_resync_interval(&self) -> Result<Duration> {
        let interval = parse_duration(&self.full_resync_interval).with_context(|| {
            format!(
                "invalid full_resync_interval {:?}",
                self.full_resync_interval
            )
        })?;
        if interval < Duration::from_secs(3600) {
            bail!("full_resync_interval must be at least 1h");
        }
        Ok(interval)
    }

    /// Reads the configuration file; a missing file means defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("invalid {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn mount_point(&self) -> Result<PathBuf> {
        expand_home(&self.mount_point)
    }

    /// Parses and validates the text of a configuration file.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn poll_interval(&self) -> Result<Duration> {
        let interval = parse_duration(&self.poll_interval)
            .with_context(|| format!("invalid poll_interval {:?}", self.poll_interval))?;
        if interval < Duration::from_secs(5) {
            bail!("poll_interval must be at least 5s");
        }
        Ok(interval)
    }

    pub fn thumbnail_max_bytes(&self) -> Result<u64> {
        parse_size(&self.cache.thumbnail_max_size)
    }

    fn validate(&self) -> Result<()> {
        self.thumbnail_max_bytes()?;
        self.poll_interval()?;
        self.full_resync_interval()?;
        self.cache_max_bytes()?;
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cache: CacheConfig::default(),
            full_resync_interval: "24h".to_owned(),
            mount_point: "~/LokalDrive".to_owned(),
            poll_interval: "15s".to_owned(),
            read_only: true,
            safety: SafetyConfig::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    /// More pending local deletions than this wait for `lokaldrive resume --confirm`.
    pub max_delete: usize,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self { max_delete: 50 }
    }
}

pub fn cache_dir() -> Result<PathBuf> {
    xdg(".cache", "XDG_CACHE_HOME")
}

pub fn config_dir() -> Result<PathBuf> {
    xdg(".config", "XDG_CONFIG_HOME")
}

pub fn data_dir() -> Result<PathBuf> {
    xdg(".local/share", "XDG_DATA_HOME")
}

pub(crate) fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("HOME is not set")?,
    ))
}

/// Parses `10G`, `500M`, `1.5T`, `4096`…: decimal units like the desktop shows sizes
/// (`10G` = 10 000 000 000 bytes), binary ones with `iB` (`10GiB`); an optional `B` suffix.
pub fn parse_size(text: &str) -> Result<u64> {
    let trimmed = text.trim();
    let upper = trimmed.to_ascii_uppercase();
    let (without_b, binary) = match upper.strip_suffix("IB") {
        None => (upper.strip_suffix('B').unwrap_or(&upper), false),
        Some(rest) => (rest, true),
    };
    let (number, unit) = match without_b
        .char_indices()
        .find(|(_, c)| c.is_ascii_alphabetic())
    {
        None => (without_b, ""),
        Some((i, _)) => without_b.split_at(i),
    };
    let power = match unit {
        "" => 0,
        "G" => 3,
        "K" => 1,
        "M" => 2,
        "T" => 4,
        _ => bail!("invalid size {text:?} (expected e.g. 500M or 10G)"),
    };
    let multiplier = unit_base(binary).pow(power);
    let value: f64 = number
        .trim()
        .parse()
        .with_context(|| format!("invalid size {text:?}"))?;
    if !value.is_finite() || value < 0.0 {
        bail!("invalid size {text:?}");
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    Ok((value * multiplier as f64) as u64)
}

/// `path` without symbolic links. The end that does not exist yet, or a dead mount at the end,
/// stays as it is: only the existing start resolves.
pub fn real_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return rest.iter().rev().fold(real, |real, name| real.join(name));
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
    Ok(match path.strip_prefix("~/") {
        Some(rest) => home()?.join(rest),
        None if path == "~" => home()?,
        None => PathBuf::from(path),
    })
}

/// A duration of `config.toml` (`15s`, `1h 30m`, `1d`), with a day of 24 hours. Months and
/// years have no fixed length: they are refused.
fn parse_duration(text: &str) -> Result<Duration> {
    let span: jiff::Span = text.trim().parse()?;
    let duration = span.to_duration(jiff::SpanRelativeTo::days_are_24_hours())?;
    Ok(Duration::try_from(duration)?)
}

/// 1024 for `KiB`, `MiB`…; 1000 for `K`, `M`…
fn unit_base(binary: bool) -> u64 {
    if binary {
        return 1024;
    }
    1000
}

fn xdg(fallback: &str, var: &str) -> Result<PathBuf> {
    let base = match std::env::var_os(var).filter(|v| !v.is_empty()) {
        None => home()?.join(fallback),
        Some(dir) => PathBuf::from(dir),
    };
    Ok(base.join("lokaldrive"))
}

#[cfg(test)]
mod tests {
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
        std::fs::write(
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

        std::fs::write(&path, "poll_interval = \"1s\"\n").unwrap();
        assert!(
            Config::load(&path).is_err(),
            "too frequent polling is rejected"
        );
        std::fs::write(&path, "mount_pont = \"typo\"\n").unwrap();
        assert!(Config::load(&path).is_err(), "unknown keys are rejected");
    }

    #[test]
    fn real_paths_resolve_links_and_keep_the_missing_end() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(real.join("home")).unwrap();
        std::os::unix::fs::symlink(real.join("home"), real.join("link")).unwrap();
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
        assert_eq!(parse_size("10GiB").unwrap(), 10 << 30);
        assert_eq!(parse_size("500mib").unwrap(), 500 << 20);
        assert_eq!(parse_size(" 2gb ").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("1.5T").unwrap(), 1_500_000_000_000);
        assert!(parse_size("10X").is_err());
        assert!(parse_size("-1G").is_err());
        assert!(parse_size("G").is_err());
    }
}
