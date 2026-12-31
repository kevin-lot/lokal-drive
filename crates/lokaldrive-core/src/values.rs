//! The values that Drive gives, each kind with its type: the compiler refuses one in the place of
//! another. A type checks its text once, where the program reads it.

use std::borrow::Cow;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use lokaldrive_exit::OrError as _;
use rusqlite::ToSql;
use rusqlite::types::Assign;
use rusqlite::types::FromSql;
use rusqlite::types::FromSqlError;
use rusqlite::types::FromSqlResult;
use rusqlite::types::ValueRef;

const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";
/// The start of the ID of an item that Drive does not have yet.
const LOCAL_ID_PREFIX: &str = "local-";

/// Identifies a version of a content: its md5 when Drive gives one, else its version (`v12`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentKey(String);

impl ContentKey {
    #[must_use = "it only builds the key"]
    pub fn of(
        md5: Option<Md5Sum>,
        version: Option<DriveVersion>,
    ) -> Option<Self> {
        return md5
            .map(|sum| return Self(sum.to_string()))
            .or_else(|| return version.map(|number| return Self(format!("v{number}"))));
    }
}

impl FromSql for ContentKey {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str().or_error()?;
        if text.is_empty() {
            return Err(FromSqlError::other(InvalidValue {
                kind: "content key",
                text: String::new(),
            }));
        }
        return Ok(Self(text.to_owned()));
    }
}

impl ToSql for ContentKey {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// The name of an item on Drive: it can have a `/`, and two items of a folder can have the same.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DriveName(String);

impl DriveName {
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

impl Display for DriveName {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.pad(&self.0);
    }
}

impl FromSql for DriveName {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return String::column_result(value).map(Self);
    }
}

impl ToSql for DriveName {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// The number that Drive gives to a state of an item: it grows at each change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DriveVersion(i64);

impl DriveVersion {
    #[must_use = "it only gives the number of the version"]
    pub const fn get(self) -> i64 {
        return self.0;
    }

    #[must_use = "it only wraps the number"]
    pub const fn new(number: i64) -> Self {
        return Self(number);
    }
}

impl Display for DriveVersion {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return self.0.fmt(f);
    }
}

impl FromSql for DriveVersion {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return i64::column_result(value).map(Self);
    }
}

impl ToSql for DriveVersion {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// The ID of an item: the one of Drive, or a local one until the creation on Drive starts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(String);

impl FileId {
    #[must_use = "it only gives the text of the ID"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Whether Drive can have an item with this ID: its creation started, with or without an answer.
    #[must_use = "Drive does not know an ID that is only local"]
    pub fn is_on_drive(&self) -> bool {
        return !self.0.starts_with(LOCAL_ID_PREFIX);
    }

    /// The ID of an item that Drive does not have yet.
    pub(crate) fn local(number: i64) -> Self {
        return Self(format!("{LOCAL_ID_PREFIX}{number}"));
    }

    /// Checks an ID: letters, digits, `-` and `_`, safe in the path of a URL.
    ///
    /// # Errors
    /// Fails when the text is empty, or has another character.
    pub fn new(text: &str) -> Result<Self, InvalidValue> {
        let is_valid = !text.is_empty()
            && text
                .bytes()
                .all(|byte| return byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if !is_valid {
            return Err(InvalidValue {
                kind: "Drive file ID",
                text: text.to_owned(),
            });
        }
        return Ok(Self(text.to_owned()));
    }
}

impl Display for FileId {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.pad(&self.0);
    }
}

impl FromSql for FileId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str().or_error()?;
        return Self::new(text).map_err(FromSqlError::other);
    }
}

impl ToSql for FileId {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// A text that is not a value of its kind.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unexpected {kind} {text:?}")]
pub struct InvalidValue {
    pub kind: &'static str,
    pub text: String,
}

/// The md5 of a content. Its text is the one of Drive: 32 lowercase hexadecimal digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Md5Sum(u128);

impl Md5Sum {
    #[must_use = "it only converts the bytes"]
    pub fn from_bytes(digest: [u8; 16]) -> Self {
        return Self(digest.into_iter().fold(0, |sum, byte| {
            return (sum << 8_u32) | u128::from(byte);
        }));
    }

    /// Reads the text of a sum.
    ///
    /// # Errors
    /// Fails when the text is not 32 hexadecimal digits.
    pub fn new(text: &str) -> Result<Self, InvalidValue> {
        // `from_str_radix` accepts a sign and a short text.
        let is_valid = text.len() == 32 && !text.starts_with('+');
        return u128::from_str_radix(text, 16)
            .ok()
            .filter(|_| return is_valid)
            .map(Self)
            .ok_or_else(|| {
                return InvalidValue {
                    kind: "md5",
                    text: text.to_owned(),
                };
            });
    }
}

impl Display for Md5Sum {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return write!(f, "{:032x}", self.0);
    }
}

impl FromSql for Md5Sum {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str().or_error()?;
        return Self::new(text).map_err(FromSqlError::other);
    }
}

impl ToSql for Md5Sum {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.to_string().to_sql(a);
    }
}

/// The kind of a content, as Drive writes it: `application/pdf`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MimeType(Cow<'static, str>);

impl MimeType {
    /// A content that Drive does not know: each new local file.
    pub const BINARY: Self = Self(Cow::Borrowed(
        "application/octet-stream",
    ));
    pub const FOLDER: Self = Self(Cow::Borrowed(
        "application/vnd.google-apps.folder",
    ));
    pub const SHORTCUT: Self = Self(Cow::Borrowed(
        "application/vnd.google-apps.shortcut",
    ));

    #[must_use = "it only gives the text of the type"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// The kind of a Google document (`document`, `spreadsheet`…), also `folder` and `shortcut`.
    #[must_use = "it only reads the kind in the type"]
    pub fn google_kind(&self) -> Option<&str> {
        return self.0.strip_prefix(GOOGLE_APPS_PREFIX);
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(Cow::Owned(text.into()));
    }
}

impl FromSql for MimeType {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return String::column_result(value).map(Self::new);
    }
}

impl ToSql for MimeType {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.as_str().to_sql(a);
    }
}

/// A position in a list of Drive: its next page, or the end of the change log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageToken(String);

impl PageToken {
    #[must_use = "it only gives the text of the token"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// The token of the test Drive for a position.
    #[cfg(any(test, feature = "testing"))]
    pub fn at<T>(position: T) -> Self
    where
        T: Display,
    {
        return Self(position.to_string());
    }

    /// Checks a token.
    ///
    /// # Errors
    /// Fails when the text is empty.
    pub fn new(text: &str) -> Result<Self, InvalidValue> {
        if text.is_empty() {
            return Err(InvalidValue {
                kind: "page token",
                text: String::new(),
            });
        }
        return Ok(Self(text.to_owned()));
    }
}

impl FromSql for PageToken {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str().or_error()?;
        return Self::new(text).map_err(FromSqlError::other);
    }
}

#[cfg(test)]
mod tests {
    use md5::Digest as _;
    use md5::Md5;

    use super::*;

    #[test]
    fn a_content_key_prefers_the_md5() {
        let sum = Md5Sum::from_bytes(Md5::digest("abc").into());
        let key = |text: String| return Some(ContentKey(text));
        assert_eq!(
            ContentKey::of(Some(sum), Some(DriveVersion::new(7))),
            key(sum.to_string())
        );
        assert_eq!(
            ContentKey::of(None, Some(DriveVersion::new(7))),
            key("v7".to_owned())
        );
        assert_eq!(ContentKey::of(None, None), None);
    }

    #[test]
    fn a_file_id_is_safe_in_a_url() {
        for text in ["root", "1aB_-9", "local-3"] {
            assert_eq!(
                FileId::new(text).unwrap().as_str(),
                text
            );
        }
        for text in ["", "../about", "a/b", "a?b", "a b", "é"] {
            FileId::new(text).unwrap_err();
        }
    }

    #[test]
    fn a_local_id_is_not_on_drive() {
        assert!(!FileId::local(3).is_on_drive());
        assert!(FileId::new("1aB").unwrap().is_on_drive());
    }

    /// The sums that Drive gives: an update of the md5 crate must give the same.
    #[test]
    fn a_sum_has_the_text_of_drive() {
        for (content, text) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            (
                "abc",
                "900150983cd24fb0d6963f7d28e17f72",
            ),
            // Its first digit is zero.
            (
                "363",
                "00411460f7c92d2124a67ea0f4cb5f85",
            ),
        ] {
            let sum = Md5Sum::from_bytes(Md5::digest(content).into());
            assert_eq!(sum.to_string(), text);
            assert_eq!(Md5Sum::new(text), Ok(sum));
        }
        for text in [
            "",
            "abc",
            "+0411460f7c92d2124a67ea0f4cb5f85",
            "é0150983cd24fb0d6963f7d28e17f72",
        ] {
            Md5Sum::new(text).unwrap_err();
        }
    }
}
