//! Why the local state refuses an action.

use std::io;

use super::values::Inode;
use crate::values::FileId;

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot copy the local state before its upgrade: {0}")]
    Copy(io::Error),
    /// Items of the desktop trash are in the Drive trash: they are restored from Drive.
    #[error("items in the trash folder cannot be moved out: restore them from Drive")]
    InTrash,
    #[error("an item with this name already exists")]
    NameTaken,
    #[error("the local state was created by a newer version of Lokal Drive (schema {0})")]
    NewerSchema(i64),
    #[error("the local state is not initialised")]
    NotInitialised,
    #[error("the local state belongs to another Google account (root {}, now {})", .0.stored, .0.actual)]
    RootMismatch(Roots),
    #[error("database error: {}", sqlite_text(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("the item is no longer in the folder")]
    UnknownItem,
    #[error("no such item (inode {0})")]
    UnknownNode(Inode),
}

/// The root folders of two Google accounts.
#[derive(Debug)]
pub struct Roots {
    /// The root of the account now.
    pub actual: FileId,
    /// The root of the account in the local state.
    pub stored: FileId,
}

/// The text of an SQLite error, with its extended code: the text alone is the same for many causes
/// (`disk I/O error`).
fn sqlite_text(error: &rusqlite::Error) -> String {
    match error.sqlite_extended_error_code() {
        None => return error.to_string(),
        Some(code) => return format!("{error} (SQLite code {code})"),
    }
}
