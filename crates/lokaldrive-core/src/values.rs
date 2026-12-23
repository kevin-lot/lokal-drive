//! The values that Drive gives, each kind with its type: the compiler refuses one in the place of
//! another. A type checks its text once, where the program reads it.

use std::fmt::{
    self,
    Display,
    Formatter,
};

use lokaldrive_exit::OrError as _;
use rusqlite::ToSql;
use rusqlite::types::{
    Assign,
    FromSql,
    FromSqlError,
    FromSqlResult,
    ValueRef,
};

/// The start of the ID of an item that Drive does not have yet.
const LOCAL_ID_PREFIX: &str = "local-";

/// The ID of an item: the one of Drive, or a local one until the creation on Drive starts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(String);

impl FileId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Whether Drive can have an item with this ID: its creation started, with or without an answer.
    #[must_use]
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
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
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
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_id_is_safe_in_a_url() {
        for text in ["root", "1aB_-9", "local-3"] {
            assert_eq!(FileId::new(text).unwrap().as_str(), text);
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
}
