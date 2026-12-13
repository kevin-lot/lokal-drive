//! The output of the commands for the terminal.

use std::io::{self, Write as _};

/// Writes `message` as a line on the standard error.
pub(crate) fn error(message: &str) {
    match writeln!(io::stderr(), "{message}") {
        Err(error) => {
            not_written(&error);
        }
        Ok(()) => {}
    }
}

/// Writes `message` as a line on the standard output.
pub(crate) fn line(message: &str) {
    match writeln!(io::stdout(), "{message}") {
        Err(error) => {
            not_written(&error);
        }
        Ok(()) => {}
    }
}

/// Writes `message` on the standard output without a new line, and shows it at once.
pub(crate) fn text(message: &str) -> io::Result<()> {
    let mut stdout = io::stdout();
    match write!(stdout, "{message}") {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    return stdout.flush();
}

/// A closed pipe stops nothing: the command still does its work.
fn not_written(error: &io::Error) {
    tracing::debug!("cannot write to the terminal: {error}");
}
