# Lokal Drive extension for Nautilus and Nemo: emblems, an "Availability" column, menu items.
# It only shows and forwards: states come from extended attributes, and the daemon decides.
# The daemon signals the changed files: the extension reads their state again.

import os

import gi


def _host():
    """The file manager that loads this extension. Both can be installed with their bindings,
    so the process name decides. `LOKALDRIVE_HOST` overrides it."""
    override = os.environ.get("LOKALDRIVE_HOST")
    if override:
        return override
    try:
        with open("/proc/self/comm", encoding="utf-8") as comm:
            name = comm.read().strip()
    except OSError:
        return "nautilus"
    if name.startswith("nemo"):
        return "nemo"
    return "nautilus"


def _require(namespace, versions):
    """Accepts the first available version: Nautilus 43-50 ship API 4.0, Nautilus 51+ 4.1."""
    for version in versions:
        try:
            gi.require_version(namespace, version)
            return
        except ValueError:
            continue
    raise ImportError(f"{namespace} {' or '.join(versions)} not available")


def _file_manager():
    """The extension API of the file manager loading this extension."""
    if _host() == "nemo":
        _require("Nemo", ("3.0",))
        from gi.repository import Nemo

        return Nemo
    _require("Nautilus", ("4.1", "4.0"))
    from gi.repository import Nautilus

    return Nautilus


FileManager = _file_manager()

from gi.repository import Gio, GLib, GObject  # noqa: E402

BUS_NAME = "org.lokaldrive.Daemon"
DBUS_INTERFACE = "org.freedesktop.DBus"
DBUS_PATH = "/org/freedesktop/DBus"
INTERFACE = "org.lokaldrive.Daemon1"
OBJECT_PATH = "/org/lokaldrive/Daemon"
# The shown paths are checked again when there are more than this.
PRUNE_AT = 4096
XATTR_STATE = "user.lokaldrive.state"

EMBLEMS = {
    "cached": "emblem-lokaldrive-cached",
    "online": "emblem-lokaldrive-online",
    "pinned": "emblem-lokaldrive-kept",
    "pinned-pending": "emblem-lokaldrive-downloading",
}
KEPT = ("pinned", "pinned-pending")
# D-Bus signatures of the daemon methods the menu calls.
SIGNATURES = {"SetKept": "(asb)", "SetPin": "(ass)"}

_FRENCH = any(os.environ.get(v, "").startswith("fr") for v in ("LANG", "LANGUAGE"))
_TEXT = {
    "cached": ("On this device", "Sur cet appareil"),
    "column": ("Availability", "Disponibilité"),
    "column_help": ("Where the content of the file is", "Où se trouve le contenu du fichier"),
    "free": ("Free up space", "Libérer de l'espace"),
    "keep": ("Always keep on this device", "Toujours garder sur cet appareil"),
    "kept": ("✓ Always keep on this device", "✓ Toujours garder sur cet appareil"),
    "online": ("Online only", "En ligne uniquement"),
    "pinned": ("Always on this device", "Toujours sur cet appareil"),
    "pinned-pending": ("Downloading…", "Téléchargement…"),
}


def _(key):
    return _TEXT[key][int(_FRENCH)]


def _state(path):
    """The item's availability, or None outside the mount."""
    if not path:
        return None
    try:
        return os.getxattr(path, XATTR_STATE).decode()
    except OSError:
        return None


def _path(file):
    location = file.get_location()
    if not location:
        return None
    return location.get_path()


def _keep_entry(paths, states):
    """ "Always keep on this device", checked when every item already is."""
    if all(s in KEPT for s in states):
        return ("kept", "SetKept", (paths, False))
    return ("keep", "SetKept", (paths, True))


class LokalDriveExtension(
    GObject.GObject,
    FileManager.ColumnProvider,
    FileManager.InfoProvider,
    FileManager.MenuProvider,
):
    def __init__(self):
        super().__init__()
        # The paths whose state this extension gave, by real path: the daemon sends real paths.
        self._shown = {}
        self._prune_at = PRUNE_AT
        # The real path of each folder shown, without symbolic links.
        self._real_folders = {}
        # A new daemon mounts after it takes its name: its first status says that it is ready.
        self._restarted = False
        # Subscribe before the first read of a state: no change can come between them.
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        except GLib.Error as error:
            print(f"Lokal Drive: no session bus: {error.message}")
            return
        bus.signal_subscribe(
            BUS_NAME,
            INTERFACE,
            "StatesChanged",
            OBJECT_PATH,
            None,
            Gio.DBusSignalFlags.NONE,
            self._states_changed,
        )
        bus.signal_subscribe(
            BUS_NAME,
            INTERFACE,
            "StatusChanged",
            OBJECT_PATH,
            None,
            Gio.DBusSignalFlags.NONE,
            self._status_changed,
        )
        bus.signal_subscribe(
            DBUS_INTERFACE,
            DBUS_INTERFACE,
            "NameOwnerChanged",
            DBUS_PATH,
            BUS_NAME,
            Gio.DBusSignalFlags.NONE,
            self._owner_changed,
        )

    def get_columns(self):
        return [
            FileManager.Column(
                name="LokalDrive::availability",
                attribute="lokaldrive_availability",
                label=_("column"),
                description=_("column_help"),
            )
        ]

    def update_file_info(self, file):
        path = _path(file)
        state = _state(path)
        if state is not None:
            self._remember(path)
        if state in _TEXT:
            file.add_string_attribute("lokaldrive_availability", _(state))
        if state in EMBLEMS:
            file.add_emblem(EMBLEMS[state])

    def get_file_items(self, *args):
        # Nautilus 43+: (files); Nemo: (window, files).
        files = args[-1]
        paths = [_path(f) for f in files]
        states = [_state(p) for p in paths]
        if not paths or None in states:
            return []  # something outside the mount is selected
        entries = [_keep_entry(paths, states)]
        if any(s != "online" or os.path.isdir(p) for p, s in zip(paths, states)):
            entries.append(("free", "SetPin", (paths, "online-only")))
        items = []
        for key, method, arguments in entries:
            item = FileManager.MenuItem(name=f"LokalDrive::{key}", label=_(key))
            item.connect("activate", self._call, files, method, arguments)
            items.append(item)
        return items

    def _call(self, _item, files, method, arguments):
        def done(connection, result):
            try:
                connection.call_finish(result)
            except GLib.Error as error:
                print(f"Lokal Drive: {error.message}")
            for file in files:
                file.invalidate_extension_info()

        signature = SIGNATURES[method]
        Gio.bus_get_sync(Gio.BusType.SESSION, None).call(
            BUS_NAME,
            OBJECT_PATH,
            INTERFACE,
            method,
            GLib.Variant(signature, arguments),
            None,
            Gio.DBusCallFlags.NONE,
            60_000,
            None,
            done,
        )

    def _forget(self, path, real):
        paths = self._shown.get(real, set())
        paths.discard(path)
        if not paths:
            self._shown.pop(real, None)

    def _invalidate(self, real_paths):
        """Makes the file manager read the state of `real_paths` again, by each path it shows."""
        for real in real_paths:
            for path in list(self._shown.get(real, ())):
                file = FileManager.FileInfo.lookup(Gio.File.new_for_path(path))
                if file is None:
                    self._forget(path, real)
                    continue
                file.invalidate_extension_info()

    def _owner_changed(self, _bus, _sender, _path, _interface, _signal, parameters):
        _, _, owner = parameters.unpack()
        # The folders under the mount point can change with the daemon.
        self._real_folders.clear()
        if owner:
            self._restarted = True
            return
        # The daemon stopped: the folder is gone, each state too.
        self._invalidate(list(self._shown))

    def _real(self, path):
        """`path` without symbolic links: the daemon sends real paths."""
        folder, name = os.path.split(path)
        real = self._real_folders.get(folder)
        if real is None:
            real = os.path.realpath(folder)
            self._real_folders[folder] = real
        return os.path.join(real, name)

    def _remember(self, path):
        self._shown.setdefault(self._real(path), set()).add(path)
        if len(self._shown) <= self._prune_at:
            return
        for real, paths in list(self._shown.items()):
            for shown in list(paths):
                if FileManager.FileInfo.lookup(Gio.File.new_for_path(shown)) is None:
                    self._forget(shown, real)
        self._real_folders.clear()
        self._prune_at = max(PRUNE_AT, 2 * len(self._shown))

    def _states_changed(self, _bus, _sender, _path, _interface, _signal, parameters):
        (paths,) = parameters.unpack()
        self._invalidate(paths)

    def _status_changed(self, _bus, _sender, _path, _interface, _signal, _parameters):
        if not self._restarted:
            return
        self._restarted = False
        self._invalidate(list(self._shown))
