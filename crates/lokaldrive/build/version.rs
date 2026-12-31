//! The version directives of `build.rs`. `src/main.rs` loads this file too, for its tests.

use std::ffi::OsStr;
use std::io;
use std::iter;
use std::path::Path;
use std::process::Output;

/// The start of a warning: the build has no version, so it shows 0.0.0.
const NO_VERSION: &str = "cargo::warning=The version is 0.0.0";

/// Whether `toplevel`, from `git rev-parse --show-toplevel`, is `root`. Sources unpacked in
/// another repository are not a checkout: that repository gives no version.
pub(super) fn is_checkout(
    root: &Path,
    toplevel: &str,
) -> bool {
    match (
        root.canonicalize(),
        Path::new(toplevel.trim()).canonicalize(),
    ) {
        (Ok(root), Ok(toplevel)) => return root == toplevel,
        _ => return false,
    }
}

/// The directives from the output of `mise-tasks/local/version`. If the script fails, the build
/// is 0.0.0, and a warning gives the reason: a bad `RELEASE_VERSION` is not silent.
pub(super) fn version_directives(output: io::Result<Output>) -> Vec<String> {
    match output {
        Err(error) => return vec![format!("{NO_VERSION}: bash: {error}")],
        Ok(output) if output.status.success() => {
            return vec![format!(
                "cargo::rustc-env=LOKALDRIVE_BUILD={}",
                String::from_utf8_lossy(&output.stdout).trim()
            )];
        }
        Ok(output) => {
            let failed = format!(
                "{NO_VERSION}: mise-tasks/local/version failed ({})",
                output.status
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reasons = stderr.lines().map(|line| return format!("{NO_VERSION}: {line}"));
            return iter::once(failed).chain(reasons).collect();
        }
    }
}

/// The directives of a build out of a checkout: 0.0.0. A release gets a warning: it needs a
/// checkout. An empty `RELEASE_VERSION` is no release, as in the tasks.
pub(super) fn without_checkout(release_version: Option<&OsStr>) -> Vec<String> {
    if release_version.is_some_and(|value| return !value.is_empty()) {
        return vec![format!(
            "{NO_VERSION}: RELEASE_VERSION needs a git checkout"
        )];
    }
    return Vec::new();
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;

    #[test]
    fn a_failed_script_gives_its_reason_in_warnings() {
        let lines = version_directives(Ok(output(
            256,
            "",
            "bad version\nsecond line\n",
        )));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines.iter().all(|line| return line.starts_with(NO_VERSION)));
        assert!(lines[0].contains("mise-tasks/local/version failed"));
        assert!(lines[1].ends_with(": bad version"));
        assert!(lines[2].ends_with(": second line"));
        let silent = version_directives(Ok(output(256, "", "")));
        assert_eq!(
            silent.len(),
            1,
            "a failure with no text: {silent:?}"
        );
        assert!(silent[0].starts_with(NO_VERSION));
        let missing = version_directives(Err(io::Error::other("no bash")));
        assert_eq!(
            missing,
            [format!("{NO_VERSION}: bash: no bash")]
        );
    }

    #[test]
    fn a_release_out_of_a_checkout_gets_a_warning() {
        assert_eq!(
            without_checkout(None),
            Vec::<String>::new()
        );
        assert_eq!(
            without_checkout(Some(OsStr::new(""))),
            Vec::<String>::new()
        );
        let lines = without_checkout(Some(OsStr::new("1.3.0")));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(NO_VERSION));
    }

    #[test]
    fn a_successful_script_gives_the_version() {
        let lines = version_directives(Ok(output(0, "1.3.0-1\n", "")));
        assert_eq!(
            lines,
            ["cargo::rustc-env=LOKALDRIVE_BUILD=1.3.0-1"]
        );
    }

    #[test]
    fn only_the_top_folder_of_git_is_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let sources = dir.path().join("sources");
        fs::create_dir_all(&sources).unwrap();
        let top = format!("{}\n", dir.path().display());
        assert!(is_checkout(dir.path(), &top));
        assert!(
            !is_checkout(&sources, &top),
            "an archive in another repository"
        );
        assert!(!is_checkout(
            dir.path(),
            "/a/missing/folder"
        ));
    }

    /// The output of a script that ends with `status`, a raw wait status.
    fn output(
        status: i32,
        stdout: &str,
        stderr: &str,
    ) -> Output {
        return Output {
            status: ExitStatus::from_raw(status),
            stderr: stderr.as_bytes().to_vec(),
            stdout: stdout.as_bytes().to_vec(),
        };
    }
}
