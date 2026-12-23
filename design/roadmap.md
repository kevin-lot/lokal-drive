# Roadmap

## The daemon and D-Bus

The files go through FUSE and the synchronization through HTTPS. The window, the tray icon, the
notifications, the commands and the menu of the file manager go through D-Bus.

- **Restart when the bus closes.** Today the daemon continues without its bus: the folder works, but
  the window and the commands cannot reach the daemon until its restart. The daemon must unmount and
  exit with an error (`Connection::closed()`), and systemd starts it again. The drawback: the open
  files are cut.
- **Time limit of `GetCapabilities`.** The daemon asks the desktop what its notifications can do, and
  waits with no limit. Give up after 2 s.
- **One definition of `Status`, `Prefs` and `TrashItem`.** The daemon and the window each have their
  own copy. Move them to a small shared crate.
