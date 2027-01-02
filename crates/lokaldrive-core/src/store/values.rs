//! The small values of the local state: an inode, a pin, a write.

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::str::FromStr;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use lokaldrive_exit::OrNone as _;
use rusqlite::ToSql;
use rusqlite::types::Assign;
use rusqlite::types::FromSql;
use rusqlite::types::FromSqlResult;
use rusqlite::types::ValueRef;

pub const ROOT_INODE: Inode = Inode(1);

/// Whether an item's content is kept on this device. Folders pass their
/// setting down to everything inside, unless a descendant has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pin {
    /// Follow the parent folder.
    Inherit,
    /// Never keep, even inside a pinned folder.
    OnlineOnly,
    /// Always keep on this device.
    Pinned,
}

impl Pin {
    #[must_use = "it only gives the text of the setting"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => return "inherit",
            Self::OnlineOnly => return "online-only",
            Self::Pinned => return "pinned",
        }
    }

    pub(super) const fn from_db(value: Option<i64>) -> Self {
        match value {
            Some(1) => return Self::Pinned,
            Some(2) => return Self::OnlineOnly,
            _ => return Self::Inherit,
        }
    }

    pub(super) const fn to_db(self) -> Option<i64> {
        match self {
            Self::Inherit => return None,
            Self::OnlineOnly => return Some(2),
            Self::Pinned => return Some(1),
        }
    }
}

impl FromStr for Pin {
    type Err = UnknownPinError;

    fn from_str(s: &str) -> Result<Self, UnknownPinError> {
        match s {
            "inherit" => return Ok(Self::Inherit),
            "online-only" => return Ok(Self::OnlineOnly),
            "pinned" => return Ok(Self::Pinned),
            other => return Err(UnknownPinError(other.to_owned())),
        }
    }
}

/// The number of a node. It names the node in the mount and in the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Inode(u64);

impl Inode {
    #[must_use = "it only gives the number of the inode"]
    pub const fn get(self) -> u64 {
        return self.0;
    }

    #[must_use = "it only wraps the number"]
    pub const fn new(number: u64) -> Self {
        return Self(number);
    }
}

impl Display for Inode {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return self.0.fmt(f);
    }
}

impl FromSql for Inode {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return u64::column_result(value).map(Self);
    }
}

impl ToSql for Inode {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// The text is not the name of a pin state (`Pin::as_str`).
#[derive(Debug, thiserror::Error)]
#[error("unknown pin state {0:?} (expected inherit, pinned or online-only)")]
pub struct UnknownPinError(pub String);

/// The number of the last write of a node: another number tells of a write during an upload.
/// A time cannot tell it: two writes can have the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteNumber(u64);

impl WriteNumber {
    #[cfg(test)]
    pub(crate) const fn new(number: u64) -> Self {
        return Self(number);
    }
}

impl FromSql for WriteNumber {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return u64::column_result(value).map(Self);
    }
}

/// When the user last wrote a file, in milliseconds. An upload waits until this time is old enough.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WriteTime(i64);

impl WriteTime {
    pub(super) fn now() -> Self {
        return Self::of(SystemTime::now());
    }

    /// The write at `time`.
    #[must_use = "it only converts the time, and writes nothing"]
    pub fn of(time: SystemTime) -> Self {
        return Self(to_ns(time).saturating_div(1_000_000));
    }

    /// The time of the write. `None` before 1970.
    #[must_use = "it only converts the time"]
    pub fn time(self) -> Option<SystemTime> {
        let millis = u64::try_from(self.0).ok().or_none()?;
        return UNIX_EPOCH.checked_add(Duration::from_millis(millis));
    }
}

impl FromSql for WriteTime {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return i64::column_result(value).map(Self);
    }
}

impl ToSql for WriteTime {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

pub(super) fn from_ns(ns: i64) -> SystemTime {
    let magnitude = Duration::from_nanos(ns.unsigned_abs());
    // Never out of range: an `i64` of nanoseconds is 292 years.
    if ns < 0 {
        return UNIX_EPOCH.checked_sub(magnitude).unwrap_or(UNIX_EPOCH);
    }
    return UNIX_EPOCH.checked_add(magnitude).unwrap_or(UNIX_EPOCH);
}

/// The time of a last use. In seconds, two files opened together would have the same one.
pub(super) fn now_ns() -> i64 {
    return to_ns(SystemTime::now());
}

pub(super) fn now_secs() -> i64 {
    return now_ns().saturating_div(1_000_000_000);
}

pub(super) fn to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Err(error) => {
            return i64::try_from(error.duration().as_nanos()).map_or(i64::MIN, |ns| {
                return ns.saturating_neg();
            });
        }
        Ok(elapsed) => return i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX),
    }
}
