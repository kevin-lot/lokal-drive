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
    "pin": ("Always keep on this device", "Toujours garder sur cet appareil"),
    "pinned-on": ("✓ Always keep on this device", "✓ Toujours garder sur cet appareil"),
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


_KEPT = ("pinned", "pinned-pending")

# Icons drawn over items, so each one tells where its content is at a glance (like OneDrive's
# check marks): always kept, downloading, here for now. Online-only items have none.
EMBLEMS = {
    "pinned": "emblem-default",
    "pinned-pending": "emblem-synchronizing",
    "cached": "emblem-downloads",
}


def menu_entries(states, pins, parent_kept, has_folder):
    """The choices offered for a selection, as (label key, new pin setting), like OneDrive:
    a checkable "Always keep on this device", and "Free up space" when there is something
    to free.

    `states` and `pins` are the items' `user.lokaldrive.state` and `user.lokaldrive.pin`;
    `parent_kept` tells whether their folder is itself always kept.
    """
    entries = []
    if states and all(s in _KEPT for s in states):
        # Unchecking: stop pinning; inside a kept folder, only freeing them stops it.
        explicit = all(p == "pinned" for p in pins)
        entries.append(("pinned-on", "inherit" if explicit and not parent_kept else "online-only"))
    else:
        entries.append(("pin", "pinned"))
    if has_folder or any(s != "online" for s in states):
        entries.append(("free", "online-only"))
    return entries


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
        if state in EMBLEMS:
            file.add_emblem(EMBLEMS[state])

    def get_file_items(self, *args):
        # Nautilus 43+: (files); Nemo: (window, files).
        files = args[-1]
        paths = _drive_paths(files)
        if not paths:
            return []
        entries = menu_entries(
            states=[_xattr(p, XATTR_STATE) for p in paths],
            pins=[_xattr(p, XATTR_PIN) for p in paths],
            parent_kept=_xattr(os.path.dirname(paths[0]), XATTR_STATE) in _KEPT,
            has_folder=any(os.path.isdir(p) for p in paths),
        )
        items = []
        for key, pin in entries:
            item = FileManager.MenuItem(name=f"LokalDrive::{key}", label=_(key))
            item.connect("activate", self._set_pin, files, paths, pin)
            items.append(item)
        return items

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
