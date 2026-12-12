//! The output of the commands for the terminal.

use std::io::{self, Write as _};

/// Writes `message` as a line on the standard error.
pub(crate) fn error(message: &str) {
    if let Err(error) = writeln!(io::stderr(), "{message}") {
        not_written(&error);
    }
}

/// Writes `message` as a line on the standard output.
pub(crate) fn line(message: &str) {
    if let Err(error) = writeln!(io::stdout(), "{message}") {
        not_written(&error);
    }
}

/// Writes `message` on the standard output without a new line, and shows it at once.
pub(crate) fn text(message: &str) -> io::Result<()> {
    let mut stdout = io::stdout();
    if let Err(error) = write!(stdout, "{message}") {
        return Err(error);
    }
    return stdout.flush();
}

/// A closed pipe stops nothing: the command still does its work.
fn not_written(error: &io::Error) {
    tracing::debug!("cannot write to the terminal: {error}");
}
