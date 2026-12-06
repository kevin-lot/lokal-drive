//! The change events of the daemon. The file managers and the window get D-Bus signals. The
//! tray and the notifications get an internal signal. Nothing polls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use lokaldrive_core::{Inode, Store};
use tokio::sync::{Notify, watch};
use zbus::object_server::InterfaceRef;

use crate::dbus::Api;

/// The changes of this period make one signal: a pin of a large folder writes many rows.
const BATCH: Duration = Duration::from_millis(500);

/// What the events task follows, and where it sends.
pub struct Events {
    pub api: InterfaceRef<Api>,
    /// Woken by the store, the uploader, the keeper, the poll and the preferences.
    pub changed: Arc<Notify>,
    pub mount_point: PathBuf,
    pub online: watch::Receiver<bool>,
    pub store: Arc<Mutex<Store>>,
    /// For the tray and the notifications.
    pub updated: watch::Sender<()>,
}

impl Events {
    /// Sends the events until the daemon stops.
    pub async fn run(mut self) {
        let mut shown = Shown::default();
        let mut status = String::new();
        loop {
            tokio::select! {
                () = self.changed.notified() => {}
                changed = self.online.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            tokio::time::sleep(BATCH).await;
            self.emit(&mut status, &mut shown).await;
        }
    }

    async fn emit(&self, sent_status: &mut String, shown: &mut Shown) {
        let paths = {
            let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            let inodes = store.take_changed();
            shown.changed_paths(&inodes, &self.mount_point, &store)
        };
        let emitter = self.api.signal_emitter();
        match paths {
            Err(e) => tracing::warn!("cannot read the changed files: {e}"),
            Ok(paths) if paths.is_empty() => {}
            Ok(paths) => {
                if let Err(e) = Api::states_changed(emitter, paths).await {
                    tracing::warn!("cannot send StatesChanged: {e}");
                }
            }
        }
        let status = self.api.get().await.status_json();
        match status {
            Err(e) => tracing::warn!("cannot read the status: {e}"),
            Ok(status) if status == *sent_status => {}
            Ok(status) => {
                if let Err(e) = Api::status_changed(emitter, &status).await {
                    tracing::warn!("cannot send StatusChanged: {e}");
                }
                *sent_status = status;
            }
        }
        self.updated.send_replace(());
    }
}

/// The last availability sent for each file. A file not in the map is sent once: a signal too
/// many costs one read of an attribute.
#[derive(Default)]
struct Shown(HashMap<Inode, &'static str>);

impl Shown {
    /// The absolute paths of the files of `inodes` whose availability changed since the last call.
    fn changed_paths(
        &mut self,
        inodes: &[Inode],
        mount_point: &Path,
        store: &Store,
    ) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        for &inode in inodes {
            let node = match store.get(inode)? {
                None => {
                    self.0.remove(&inode);
                    continue;
                }
                Some(node) => node,
            };
            let availability = node.availability();
            if self.0.insert(inode, availability) == Some(availability) {
                continue;
            }
            // A file out of the tree (the trash of the desktop) has no path to send.
            let components = match store.path_of(inode)? {
                None => continue,
                Some(components) => components,
            };
            let mut path = mount_point.to_path_buf();
            path.extend(components);
            match path.into_os_string().into_string() {
                Err(path) => tracing::debug!("not valid UTF-8: {}", path.display()),
                Ok(path) => paths.push(path),
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lokaldrive_core::Pin;
    use lokaldrive_core::remote::FOLDER_MIME;
    use lokaldrive_core::testing::{ROOT_ID, item};

    #[test]
    fn only_the_files_whose_availability_changed_are_sent() {
        let mut store = Store::open_in_memory().unwrap();
        let items = vec![
            item("d", FOLDER_MIME, "Docs", ROOT_ID, 1),
            item("f", "text/plain", "a.txt", "d", 2),
        ];
        store.load_initial("t0", items, ROOT_ID).unwrap();
        let inode = |id: &str| store.get_by_file_id(id).unwrap().unwrap().inode;
        let (folder, file) = (inode("d"), inode("f"));
        store.take_changed();
        let mount_point = Path::new("/home/u/Drive");
        let mut shown = Shown::default();

        store.set_pin(folder, Pin::Pinned).unwrap();
        let mut paths = shown
            .changed_paths(&store.take_changed(), mount_point, &store)
            .unwrap();
        paths.sort();
        assert_eq!(paths, ["/home/u/Drive/Docs", "/home/u/Drive/Docs/a.txt"]);

        store.touch(file).unwrap();
        let paths = shown
            .changed_paths(&store.take_changed(), mount_point, &store)
            .unwrap();
        assert!(paths.is_empty(), "the state is the same: {paths:?}");

        let key = store.get(file).unwrap().unwrap().content_key().unwrap();
        store.set_cached(file, &key, 3).unwrap();
        let paths = shown
            .changed_paths(&store.take_changed(), mount_point, &store)
            .unwrap();
        assert_eq!(paths, ["/home/u/Drive/Docs/a.txt"]);
    }
}
