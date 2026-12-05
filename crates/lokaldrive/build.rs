//! The version of this build, for `lokaldrive` and `lokaldrive-gui`: `LOKALDRIVE_BUILD` if set.
//! Else the last git tag, as `mise-tasks/version` describes it. Else `0.0.0`.

use std::path::Path;
use std::process::Command;

/// The output of `git args` in `root`, if git runs there.
fn git(args: &[&str], root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8(output.stdout).ok()
}

fn main() {
    println!("cargo::rerun-if-env-changed=LOKALDRIVE_BUILD");
    if std::env::var_os("LOKALDRIVE_BUILD").is_some() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Run again after a commit, a new tag or a staged change. Only paths that exist:
    // Cargo runs again at each build for a missing path. Git gives them: a worktree has its own.
    let mut args = vec!["rev-parse"];
    for name in ["HEAD", "index", "packed-refs", "refs/tags"] {
        args.extend(["--git-path", name]);
    }
    for path in git(&args, &root).unwrap_or_default().lines() {
        let path = root.join(path);
        if path.exists() {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }
    // …or any change to a tracked file: a build with uncommitted changes gets a new `.dirty`
    // time each time they change.
    for file in git(&["ls-files", "-z"], &root)
        .unwrap_or_default()
        .split('\0')
    {
        if !file.is_empty() {
            println!("cargo::rerun-if-changed={}", root.join(file).display());
        }
    }
    let described = Command::new("bash")
        .arg(root.join("mise-tasks/version"))
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let version = match described.map(|v| v.trim().to_owned()) {
        None => {
            return; // no git (an archive of the sources): 0.0.0
        }
        Some(version) => version,
    };
    println!("cargo::rustc-env=LOKALDRIVE_BUILD={version}");
}
