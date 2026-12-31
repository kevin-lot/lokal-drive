//! The version of this build, for `lokaldrive` and `lokaldrive-gui`: `LOKALDRIVE_BUILD` if set.
//! Else the output of `mise-tasks/local/version`. Else `0.0.0`.

#[path = "build/version.rs"]
mod version;

use std::env;
use std::io;
use std::io::Write as _;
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
    let in_checkout = git(&["rev-parse", "--show-toplevel"], &root)
        .is_some_and(|toplevel| return version::is_checkout(&root, &toplevel));
    // Without a checkout of its own (an archive of the sources): 0.0.0.
    if !in_checkout {
        lines.extend(version::without_checkout(
            env::var_os("RELEASE_VERSION").as_deref(),
        ));
        return lines;
    }
    // Run again after a commit or a staged change. Only paths that exist: Cargo runs again at
    // each build for a missing path. Git gives them: a worktree has its own.
    let branch = git(
        &[
            "rev-parse",
            "--symbolic-full-name",
            "HEAD",
        ],
        &root,
    )
    .unwrap_or_default();
    // A commit or a reset changes the ref of the branch, not HEAD.
    let refs = branch.lines().filter(|name| return name.starts_with("refs/"));
    let mut args = vec!["rev-parse"];
    // The reflog of HEAD changes at each move, also when the ref of the branch was packed.
    for name in [
        "HEAD",
        "index",
        "logs/HEAD",
        "packed-refs",
    ]
    .into_iter()
    .chain(refs)
    {
        args.extend(["--git-path", name]);
    }
    for name in git(&args, &root).unwrap_or_default().lines() {
        let path = root.join(name);
        if path.exists() {
            lines.push(format!(
                "cargo::rerun-if-changed={}",
                path.display()
            ));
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
    let output = Command::new("bash").arg(root.join("mise-tasks/local/version")).output();
    lines.extend(version::version_directives(output));
    return lines;
}

/// The output of `git args` in `root`, if git runs there.
fn git(
    args: &[&str],
    root: &Path,
) -> Option<String> {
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
