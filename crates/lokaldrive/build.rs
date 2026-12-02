//! The version of this build, for `lokaldrive` and `lokaldrive-gui` (which uses this file too):
//! `LOKALDRIVE_BUILD` when set (`mise run package`), otherwise the last git tag as
//! `mise-tasks/version` describes it (a build from source), otherwise none: `0.0.0`.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-env-changed=LOKALDRIVE_BUILD");
    if std::env::var_os("LOKALDRIVE_BUILD").is_some() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Described again after a commit, a new tag, or a change staged.
    for watched in [".git/HEAD", ".git/index", ".git/refs/tags"] {
        println!("cargo::rerun-if-changed={}", root.join(watched).display());
    }
    let described = Command::new("bash")
        .arg(root.join("mise-tasks/version"))
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let Some(version) = described.map(|v| v.trim().to_owned()) else {
        return; // no git (an archive of the sources): 0.0.0
    };
    println!("cargo::rustc-env=LOKALDRIVE_BUILD={version}");
}
