//! The messages for the terminal or the journal.

use std::io::{
    self,
    Write as _,
};

/// Writes `message` on the standard error. When it is closed, no place is left for the message.
pub(crate) fn log(message: &str) {
    writeln!(io::stderr(), "{message}").unwrap_or_default();
}
