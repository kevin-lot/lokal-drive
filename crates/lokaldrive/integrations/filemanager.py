# Lokal Drive extension for Nautilus (GNOME Files) and Nemo (Cinnamon Files).
#
# Adds, for items inside the Lokal Drive mount:
#   - discreet grey emblems: kept, temporary, downloading, online (icons installed with it);
#   - an "Availability" column (list view);
#   - "Always keep on this device" (checkable) and "Free up space" in the context menu.
# Requires nautilus-python or nemo-python: Python is the only scripting language both accept.
# It only displays and forwards: states come from extended attributes, every decision is made
# by the daemon (D-Bus `SetKept`, `SetPin`).

import os

import gi


def _host():
    """The file manager loading this extension: both may be installed side by side, with
    both Python bindings, so the process name decides (`LOKALDRIVE_HOST` overrides it)."""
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
INTERFACE = "org.lokaldrive.Daemon1"
OBJECT_PATH = "/org/lokaldrive/Daemon"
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
        state = _state(_path(file))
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
