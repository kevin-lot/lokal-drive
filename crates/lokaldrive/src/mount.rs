//! `lokaldrive mount`: the daemon (read-only in M1).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use lokaldrive_core::Store;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::sync::{initial_sync, poll_changes};
use lokaldrive_fs::{FsOptions, LokalFs};
use lokaldrive_gdrive::DriveClient;
use tokio::signal::unix::{SignalKind, signal};

use crate::config::{self, Config};

/// Long kernel cache lifetime: remote changes are invalidated explicitly.
const KERNEL_TTL: Duration = Duration::from_secs(3600);
const FUSE_THREADS: usize = 8;
const ENOTCONN: i32 = 107;

pub async fn run(client: DriveClient, mount_point: Option<PathBuf>) -> Result<()> {
    let config = Config::load(&config::config_dir()?.join("config.toml"))?;
    let mount_point = match mount_point {
        Some(path) => path,
        None => config.mount_point()?,
    };
    let poll_interval = config.poll_interval()?;
    prepare_mount_point(&mount_point)?;

    let data_dir = config::data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let store = Store::open(&data_dir.join("state.db")).context("cannot open the local state")?;
    let store = Arc::new(Mutex::new(store));
    let remote = Arc::new(client);

    let initialised = store.lock().expect("store").is_initialised()?;
    if !initialised {
        println!("First start: listing My Drive (this can take a while)…");
        initial_sync(&*remote, &store).await?;
    }
    let count = store.lock().expect("store").attached_count()?;
    println!("{count} items known.");

    let downloads = Arc::new(Downloads::new(
        Arc::clone(&remote),
        Arc::clone(&store),
        config::cache_dir()?.join("blobs"),
        config.cache_max_bytes()?,
        tokio::runtime::Handle::current(),
    )?);
    let owner = std::fs::metadata(&mount_point)?;
    let fs = LokalFs::new(
        Arc::clone(&store),
        downloads,
        FsOptions {
            ttl: KERNEL_TTL,
            uid: std::os::unix::fs::MetadataExt::uid(&owner),
            gid: std::os::unix::fs::MetadataExt::gid(&owner),
        },
    );
    let invalidator = fs.invalidator();

    let mut fuse_config = fuser::Config::default();
    fuse_config.mount_options.extend([
        fuser::MountOption::FSName("lokaldrive".to_owned()),
        fuser::MountOption::Subtype("lokaldrive".to_owned()),
        fuser::MountOption::RO,
        fuser::MountOption::NoAtime,
        fuser::MountOption::NoDev,
        fuser::MountOption::NoSuid,
        fuser::MountOption::DefaultPermissions,
    ]);
    fuse_config.n_threads = Some(FUSE_THREADS);
    let session = fuser::spawn_mount(fs, &mount_point, &fuse_config)
        .with_context(|| format!("cannot mount {}", mount_point.display()))?;
    let notifier = session.notifier();
    println!(
        "My Drive is mounted read-only at {} (Ctrl+C to unmount).",
        mount_point.display()
    );

    let mut terminate = signal(SignalKind::terminate())?;
    let mut ticker = tokio::time::interval(poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
            _ = ticker.tick() => {
                match poll_changes(&*remote, &store).await {
                    Ok(outcome) => {
                        if !outcome.invalidations.is_empty() {
                            tracing::info!(count = outcome.invalidations.len(), "remote changes applied");
                        }
                        let invalidator = invalidator.clone();
                        let notifier = notifier.clone();
                        // Kernel notifications are blocking writes to /dev/fuse.
                        tokio::task::spawn_blocking(move || invalidator.apply(&notifier, &outcome))
                            .await?;
                    }
                    Err(e) if e.is_transient() => tracing::warn!("sync postponed: {e}"),
                    Err(e) => tracing::error!("sync failed: {e}"),
                }
            }
        }
    }

    println!("Unmounting…");
    tokio::task::spawn_blocking(move || session.umount_and_join())
        .await?
        .with_context(|| {
            format!(
                "cannot unmount {}: close the programs using it, then run `fusermount3 -u {}`",
                mount_point.display(),
                mount_point.display()
            )
        })?;
    Ok(())
}

/// Creates the mount point, clears a stale mount left by a crash, and refuses to hide files.
fn prepare_mount_point(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Err(e) if e.raw_os_error() == Some(ENOTCONN) => {
            tracing::warn!("clearing a stale mount at {}", path.display());
            let status = std::process::Command::new("fusermount3")
                .arg("-uz")
                .arg(path)
                .status()
                .context("cannot run fusermount3 (is the fuse3 package installed?)")?;
            if !status.success() {
                bail!("cannot clear the stale mount at {}", path.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)?;
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot access {}", path.display())),
        Ok(meta) if !meta.is_dir() => bail!("{} is not a directory", path.display()),
        Ok(_) => {}
    }
    if std::fs::read_dir(path)?.next().is_some() {
        bail!(
            "{} is not empty: refusing to hide its content under the mount",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_point_is_created_and_must_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b");
        prepare_mount_point(&target).unwrap();
        assert!(target.is_dir());
        prepare_mount_point(&target).unwrap();

        std::fs::write(target.join("file"), b"x").unwrap();
        let err = prepare_mount_point(&target).unwrap_err();
        assert!(err.to_string().contains("not empty"));

        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        assert!(prepare_mount_point(&file).is_err());
    }
}
