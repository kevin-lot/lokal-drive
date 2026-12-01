# Lokal Drive extension for Nautilus (GNOME Files) and Nemo (Cinnamon Files), installed by
# `lokaldrive install`.
#
# Adds, for items inside the Lokal Drive mount:
#   - a context menu: always keep on this device / follow the folder / free up space;
#   - an "Availability" column (list view) showing where the content is.
# Requires nautilus-python or nemo-python. Talks to the daemon over D-Bus; reads states from
# extended attributes.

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
            return "nemo" if comm.read().strip().startswith("nemo") else "nautilus"
    except OSError:
        return "nautilus"


HOST = _host()



def _require(namespace, versions):
    """Accepts the first available version: Nautilus 43-50 ship API 4.0, Nautilus 51+ 4.1."""
    for version in versions:
        try:
            gi.require_version(namespace, version)
            return
        except ValueError:
            continue
    raise ImportError(f"{namespace} {' or '.join(versions)} not available")


if HOST == "nemo":
    _require("Nemo", ("3.0",))
    from gi.repository import Nemo as FileManager  # noqa: E402
else:
    _require("Nautilus", ("4.1", "4.0"))
    from gi.repository import Nautilus as FileManager  # noqa: E402

from gi.repository import Gio, GLib, GObject  # noqa: E402

BUS_NAME = "org.lokaldrive.Daemon"
OBJECT_PATH = "/org/lokaldrive/Daemon"
INTERFACE = "org.lokaldrive.Daemon1"
XATTR_STATE = "user.lokaldrive.state"
XATTR_PIN = "user.lokaldrive.pin"

_FRENCH = os.environ.get("LANG", "").startswith("fr") or os.environ.get(
    "LANGUAGE", ""
).startswith("fr")

_TEXT = {
    "menu": ("Lokal Drive", "Lokal Drive"),
    "pin": ("Always keep on this device", "Toujours garder sur cet appareil"),
    "inherit": ("Follow the folder setting", "Suivre le réglage du dossier"),
    "free": ("Free up space", "Libérer de l'espace"),
    "column": ("Availability", "Disponibilité"),
    "column_help": (
        "Where the content of the file is",
        "Où se trouve le contenu du fichier",
    ),
    "pinned": ("Always on this device", "Toujours sur cet appareil"),
    "pinned-pending": ("Downloading…", "Téléchargement…"),
    "cached": ("On this device", "Sur cet appareil"),
    "online": ("Online only", "En ligne uniquement"),
}


def _(key):
    return _TEXT[key][1 if _FRENCH else 0]


def _xattr(path, name):
    try:
        return os.getxattr(path, name).decode()
    except OSError:
        return None


def _drive_paths(files):
    """Local paths of the selected items, or [] if any is outside the mount."""
    paths = []
    for file in files:
        location = file.get_location()
        path = location.get_path() if location else None
        if not path or _xattr(path, XATTR_STATE) is None:
            return []
        paths.append(path)
    return paths


class LokalDriveExtension(
    GObject.GObject,
    FileManager.MenuProvider,
    FileManager.InfoProvider,
    FileManager.ColumnProvider,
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
        location = file.get_location()
        path = location.get_path() if location else None
        state = _xattr(path, XATTR_STATE) if path else None
        if state in _TEXT:
            file.add_string_attribute("lokaldrive_availability", _(state))

    def get_file_items(self, *args):
        # Nautilus 43+: (files); Nemo: (window, files).
        files = args[-1]
        paths = _drive_paths(files)
        if not paths:
            return []
        top = FileManager.MenuItem(name="LokalDrive::menu", label=_("menu"))
        submenu = FileManager.Menu()
        top.set_submenu(submenu)
        for state, key in (("pinned", "pin"), ("inherit", "inherit"), ("online-only", "free")):
            item = FileManager.MenuItem(name=f"LokalDrive::{state}", label=_(key))
            item.connect("activate", self._set_pin, files, paths, state)
            submenu.append_item(item)
        return [top]

    def _set_pin(self, _item, files, paths, state):
        def done(connection, result):
            try:
                connection.call_finish(result)
            except GLib.Error as error:
                print(f"Lokal Drive: {error.message}")
            for file in files:
                file.invalidate_extension_info()

        Gio.bus_get_sync(Gio.BusType.SESSION, None).call(
            BUS_NAME,
            OBJECT_PATH,
            INTERFACE,
            "SetPin",
            GLib.Variant("(ass)", (paths, state)),
            None,
            Gio.DBusCallFlags.NONE,
            60_000,
            None,
            done,
        )
