# Tests of the Nautilus/Nemo extension, without a file manager: a fake `gi` stands in for
# nautilus-python, nemo-python and D-Bus. Run by `mise run check`:
#   python3 -m unittest discover -s crates/lokaldrive/integrations

import importlib
import os
import sys
import types
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))


class FakeMenuItem:
    def __init__(self, name, label):
        self.name = name
        self.label = label
        self.handlers = []

    def connect(self, signal, handler, *args):
        self.handlers.append((signal, handler, args))

    def activate(self):
        for signal, handler, args in self.handlers:
            if signal == "activate":
                handler(self, *args)


class FakeFile:
    """A `FileInfo` of the file manager: a path, and what the extension adds to it."""

    def __init__(self, path):
        self.path = path
        self.attributes = {}
        self.emblems = []
        self.invalidated = False

    def get_location(self):
        return types.SimpleNamespace(get_path=lambda: self.path)

    def add_string_attribute(self, name, value):
        self.attributes[name] = value

    def add_emblem(self, emblem):
        self.emblems.append(emblem)

    def invalidate_extension_info(self):
        self.invalidated = True


class FakeBus:
    """Records D-Bus calls and answers them at once."""

    def __init__(self):
        self.calls = []

    def call(self, bus, path, interface, method, parameters, *rest):
        self.calls.append((bus, path, interface, method, parameters))
        done = rest[-1]  # (reply type, flags, timeout, cancellable, callback)
        done(self, None)

    def call_finish(self, _result):
        return None


def fake_gi(host_namespace, available):
    """A `gi` module offering `host_namespace` in the `available` versions."""
    gi = types.ModuleType("gi")
    required = []

    def require_version(namespace, version):
        if namespace != host_namespace or version not in available:
            raise ValueError(f"{namespace} {version} not available")
        required.append((namespace, version))

    gi.require_version = require_version
    gi.required = required
    host = types.SimpleNamespace(
        Column=lambda **kwargs: kwargs,
        ColumnProvider=type("ColumnProvider", (), {}),
        InfoProvider=type("InfoProvider", (), {}),
        MenuItem=FakeMenuItem,
        MenuProvider=type("MenuProvider", (), {}),
    )
    bus = FakeBus()
    repository = types.ModuleType("gi.repository")
    repository.Gio = types.SimpleNamespace(
        BusType=types.SimpleNamespace(SESSION="session"),
        DBusCallFlags=types.SimpleNamespace(NONE=0),
        bus_get_sync=lambda *_: bus,
    )
    repository.GLib = types.SimpleNamespace(
        Error=type("Error", (Exception,), {}),
        Variant=lambda signature, value: (signature, value),
    )
    repository.GObject = types.SimpleNamespace(GObject=type("GObject", (), {}))
    setattr(repository, host_namespace, host)
    gi.repository = repository
    return gi, bus


def load(host="nautilus", namespace="Nautilus", available=("4.1",), lang="en_US.UTF-8"):
    """Imports the extension afresh as `host` would; returns it with the fake bus and `gi`."""
    gi, bus = fake_gi(namespace, available)
    modules = {"gi": gi, "gi.repository": gi.repository}
    environment = {"LOKALDRIVE_HOST": host, "LANG": lang, "LANGUAGE": ""}
    with mock.patch.dict(sys.modules, modules), mock.patch.dict(os.environ, environment):
        sys.modules.pop("filemanager", None)
        sys.path.insert(0, HERE)
        try:
            module = importlib.import_module("filemanager")
        finally:
            sys.path.remove(HERE)
            sys.modules.pop("filemanager", None)
    return module, bus, gi


def states(mapping):
    """Replaces the extended attribute read: `mapping` gives each path's state."""

    def getxattr(path, name):
        if name != "user.lokaldrive.state" or path not in mapping:
            raise OSError(61, "No data available")
        return mapping[path].encode()

    return mock.patch("os.getxattr", getxattr)


class Loading(unittest.TestCase):
    def test_nautilus_takes_the_newest_api_available(self):
        _, _, gi = load(available=("4.0",))
        self.assertEqual(gi.required, [("Nautilus", "4.0")])
        _, _, gi = load(available=("4.0", "4.1"))
        self.assertEqual(gi.required, [("Nautilus", "4.1")])

    def test_nemo_loads_its_own_api(self):
        module, _, gi = load(host="nemo", namespace="Nemo", available=("3.0",))
        self.assertEqual(gi.required, [("Nemo", "3.0")])
        self.assertIs(module.FileManager, gi.repository.Nemo)

    def test_a_missing_api_fails_the_import(self):
        with self.assertRaises(ImportError):
            load(available=("3.0",))


class Display(unittest.TestCase):
    def setUp(self):
        self.module, _, _ = load()
        self.extension = self.module.LokalDriveExtension()

    def shown(self, state):
        file = FakeFile("/drive/a.txt")
        with states({"/drive/a.txt": state} if state else {}):
            self.extension.update_file_info(file)
        return file

    def test_each_state_has_its_emblem_and_column_text(self):
        expected = {
            "cached": ("emblem-lokaldrive-cached", "On this device"),
            "online": ("emblem-lokaldrive-online", "Online only"),
            "pinned": ("emblem-lokaldrive-kept", "Always on this device"),
            "pinned-pending": ("emblem-lokaldrive-downloading", "Downloading…"),
        }
        for state, (emblem, text) in expected.items():
            file = self.shown(state)
            self.assertEqual(file.emblems, [emblem], state)
            self.assertEqual(file.attributes, {"lokaldrive_availability": text}, state)

    def test_items_outside_the_mount_are_left_alone(self):
        file = self.shown(None)
        self.assertEqual((file.emblems, file.attributes), ([], {}))

    def test_texts_follow_the_language(self):
        module, _, _ = load(lang="fr_FR.UTF-8")
        file = FakeFile("/drive/a.txt")
        with states({"/drive/a.txt": "online"}):
            module.LokalDriveExtension().update_file_info(file)
        self.assertEqual(file.attributes, {"lokaldrive_availability": "En ligne uniquement"})

    def test_the_column_is_offered(self):
        (column,) = self.extension.get_columns()
        self.assertEqual(column["attribute"], "lokaldrive_availability")


class Menu(unittest.TestCase):
    def setUp(self):
        self.module, self.bus, _ = load()
        self.extension = self.module.LokalDriveExtension()

    def menu(self, mapping, *, window=False):
        files = [FakeFile(path) for path in mapping]
        args = (object(), files) if window else (files,)
        with states({p: s for p, s in mapping.items() if s}):
            return self.extension.get_file_items(*args), files

    def test_keep_and_free_up_space_on_a_temporary_copy(self):
        items, _ = self.menu({"/drive/a.txt": "cached"})
        self.assertEqual(
            [i.label for i in items], ["Always keep on this device", "Free up space"]
        )

    def test_the_keep_entry_is_checked_when_every_item_is_kept(self):
        items, _ = self.menu({"/drive/a.txt": "pinned", "/drive/b.txt": "pinned-pending"})
        self.assertEqual(items[0].label, "✓ Always keep on this device")
        items, _ = self.menu({"/drive/a.txt": "pinned", "/drive/b.txt": "cached"})
        self.assertEqual(items[0].label, "Always keep on this device")

    def test_no_free_up_space_for_files_already_online_only(self):
        items, _ = self.menu({"/drive/a.txt": "online"})
        self.assertEqual([i.name for i in items], ["LokalDrive::keep"])

    def test_nothing_when_something_outside_the_mount_is_selected(self):
        items, _ = self.menu({"/drive/a.txt": "cached", "/home/u/b.txt": None})
        self.assertEqual(items, [])

    def test_nemo_passes_the_window_first(self):
        items, _ = self.menu({"/drive/a.txt": "cached"}, window=True)
        self.assertEqual(len(items), 2)

    def test_entries_call_the_daemon_and_refresh_the_items(self):
        items, files = self.menu({"/drive/a.txt": "cached", "/drive/b.txt": "pinned"})
        keep, free = items
        keep.activate()
        free.activate()
        paths = ["/drive/a.txt", "/drive/b.txt"]
        self.assertEqual(
            [(method, parameters) for *_, method, parameters in self.bus.calls],
            [
                ("SetKept", ("(asb)", (paths, True))),
                ("SetPin", ("(ass)", (paths, "online-only"))),
            ],
        )
        bus, path, interface, _, _ = self.bus.calls[0]
        self.assertEqual(
            (bus, path, interface),
            ("org.lokaldrive.Daemon", "/org/lokaldrive/Daemon", "org.lokaldrive.Daemon1"),
        )
        self.assertTrue(all(f.invalidated for f in files))


if __name__ == "__main__":
    unittest.main()
