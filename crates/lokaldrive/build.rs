//! The version of this build, for `lokaldrive` and `lokaldrive-gui`: `LOKALDRIVE_BUILD` if set.
//! Else the output of `mise-tasks/local/version`. Else `0.0.0`.

use std::env;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::Command;

/// What Cargo reads: when to run again, and the version.
fn directives() -> Vec<String> {
    let mut lines = vec!["cargo::rerun-if-env-changed=LOKALDRIVE_BUILD".to_owned()];
    if env::var_os("LOKALDRIVE_BUILD").is_some() {
        return lines;
    }
    // `mise-tasks/local/version` reads it.
    lines.push("cargo::rerun-if-env-changed=RELEASE_VERSION".to_owned());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Run again after a commit or a staged change. Only paths that exist: Cargo runs again at
    // each build for a missing path. Git gives them: a worktree has its own.
    let mut args = vec!["rev-parse"];
    for name in ["HEAD", "index"] {
        args.extend(["--git-path", name]);
    }
    let git_paths = git(&args, &root);
    let in_git = git_paths.is_some();
    for name in git_paths.unwrap_or_default().lines() {
        let path = root.join(name);
        if path.exists() {
            lines.push(format!("cargo::rerun-if-changed={}", path.display()));
        }
    }
    // …or any change to a tracked file: a build with uncommitted changes gets a new `.dirty`
    // time each time they change.
    for file in git(&["ls-files", "-z"], &root)
        .unwrap_or_default()
        .split('\0')
        .filter(|file| return !file.is_empty())
    {
        lines.push(format!(
            "cargo::rerun-if-changed={}",
            root.join(file).display()
        ));
    }
    // Without git (an archive of the sources): 0.0.0, and no warning.
    if !in_git {
        return lines;
    }
    lines.extend(version_directives(&root));
    return lines;
}

/// The version of `mise-tasks/local/version`. If the script fails, the build is 0.0.0, and a
/// warning gives the reason: a bad `RELEASE_VERSION` is not silent.
fn version_directives(root: &Path) -> Vec<String> {
    let output = Command::new("bash")
        .arg(root.join("mise-tasks/local/version"))
        .output();
    match output {
        Err(error) => {
            return vec![format!(
                "cargo::warning=The version is 0.0.0: bash: {error}"
            )];
        }
        Ok(output) if output.status.success() => {
            return vec![format!(
                "cargo::rustc-env=LOKALDRIVE_BUILD={}",
                String::from_utf8_lossy(&output.stdout).trim()
            )];
        }
        Ok(output) => {
            return String::from_utf8_lossy(&output.stderr)
                .lines()
                .map(|line| return format!("cargo::warning=The version is 0.0.0: {line}"))
                .collect();
        }
    }
}

/// The output of `git args` in `root`, if git runs there.
fn git(args: &[&str], root: &Path) -> Option<String> {
    let output = match Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()
        .filter(|output| return output.status.success())
    {
        None => return None,
        Some(output) => output,
    };
    return String::from_utf8(output.stdout).ok();
}

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    for line in directives() {
        match writeln!(out, "{line}") {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
    }
    return Ok(());
}
