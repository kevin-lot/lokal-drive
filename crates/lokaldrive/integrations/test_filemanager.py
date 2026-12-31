# Tests of the extension without a file manager: a fake `gi` replaces the bindings and D-Bus.
# `mise run local:check` runs them: python3 -m unittest discover -s crates/lokaldrive/integrations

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
    """Records D-Bus calls and answers them at once. Sends the signals that a test gives."""

    def __init__(self):
        self.calls = []
        self.subscriptions = []

    def call(self, bus, path, interface, method, parameters, *rest):
        self.calls.append((bus, path, interface, method, parameters))
        done = rest[-1]  # (reply type, flags, timeout, cancellable, callback)
        done(self, None)

    def call_finish(self, _result):
        return None

    def emit(self, member, *arguments):
        """Sends the signal `member` to its subscribers, as the bus would."""
        parameters = types.SimpleNamespace(unpack=lambda: arguments)
        for _, interface, name, path, _, _, callback in self.subscriptions:
            if name == member:
                callback(self, ":1.1", path, interface, member, parameters)

    def signal_subscribe(self, *subscription):
        self.subscriptions.append(subscription)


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
    # The files that the file manager shows, by path.
    gi.shown = {}
    host = types.SimpleNamespace(
        Column=lambda **kwargs: kwargs,
        ColumnProvider=type("ColumnProvider", (), {}),
        FileInfo=types.SimpleNamespace(lookup=gi.shown.get),
        InfoProvider=type("InfoProvider", (), {}),
        MenuItem=FakeMenuItem,
        MenuProvider=type("MenuProvider", (), {}),
    )
    bus = FakeBus()
    repository = types.ModuleType("gi.repository")
    repository.Gio = types.SimpleNamespace(
        BusType=types.SimpleNamespace(SESSION="session"),
        DBusCallFlags=types.SimpleNamespace(NONE=0),
        DBusSignalFlags=types.SimpleNamespace(NONE=0),
        File=types.SimpleNamespace(new_for_path=lambda path: path),
        bus_get_sync=lambda *_: bus,
    )
    repository.GLib = types.SimpleNamespace(
        Error=type("Error", (Exception,), {}),
        Variant=lambda signature, value: (signature, value),
    )
    repository.GObject = types.SimpleNamespace(GObject=type("GObject", (), {"__init__": object.__init__}))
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
            ("me.kevinlot.LokalDrive.Daemon", "/me/kevinlot/LokalDrive/Daemon", "me.kevinlot.LokalDrive.Daemon1"),
        )
        self.assertTrue(all(f.invalidated for f in files))


class Refresh(unittest.TestCase):
    def setUp(self):
        self.module, self.bus, self.gi = load()
        self.extension = self.module.LokalDriveExtension()

    def show(self, *paths):
        """The file manager shows `paths`, and the extension gives their state."""
        files = [FakeFile(path) for path in paths]
        with states({path: "online" for path in paths}):
            for file in files:
                self.gi.shown[file.path] = file
                self.extension.update_file_info(file)
        return files

    def test_a_change_refreshes_only_the_files_shown_and_changed(self):
        a, b = self.show("/drive/a.txt", "/drive/b.txt")
        self.bus.emit("StatesChanged", ["/drive/a.txt", "/drive/not-shown.txt"])
        self.assertEqual((a.invalidated, b.invalidated), (True, False))

    def test_a_file_shown_through_a_symbolic_link_is_refreshed(self):
        real = {"/home/u/Drive": "/var/home/u/Drive"}
        with mock.patch.object(os.path, "realpath", lambda p: real.get(p, p)):
            (a,) = self.show("/home/u/Drive/a.txt")
        self.bus.emit("StatesChanged", ["/var/home/u/Drive/a.txt"])
        self.assertTrue(a.invalidated)

    def test_a_new_daemon_refreshes_every_file_shown_once_it_is_ready(self):
        a, b = self.show("/drive/a.txt", "/drive/b.txt")
        outside = FakeFile("/home/u/c.txt")
        self.gi.shown[outside.path] = outside
        with states({}):
            self.extension.update_file_info(outside)
        self.bus.emit("NameOwnerChanged", "me.kevinlot.LokalDrive.Daemon", "", ":1.2")
        self.assertEqual((a.invalidated, b.invalidated), (False, False), "not mounted yet")
        self.bus.emit("StatusChanged", "{}")
        self.assertEqual((a.invalidated, b.invalidated, outside.invalidated), (True, True, False))
        a.invalidated = False
        self.bus.emit("StatusChanged", "{}")
        self.assertFalse(a.invalidated, "only the first status after the start")

    def test_a_stop_of_the_daemon_refreshes_every_file_shown_at_once(self):
        (a,) = self.show("/drive/a.txt")
        self.bus.emit("NameOwnerChanged", "me.kevinlot.LokalDrive.Daemon", ":1.1", "")
        self.assertTrue(a.invalidated)

    def test_files_that_the_file_manager_forgot_are_forgotten(self):
        self.show("/drive/a.txt")
        del self.gi.shown["/drive/a.txt"]
        self.bus.emit("NameOwnerChanged", "me.kevinlot.LokalDrive.Daemon", ":1.1", "")
        self.assertEqual(self.extension._shown, {})

    def test_it_subscribes_to_the_daemon_and_to_its_restarts(self):
        self.assertEqual(
            [s[:5] for s in self.bus.subscriptions],
            [
                (
                    "me.kevinlot.LokalDrive.Daemon",
                    "me.kevinlot.LokalDrive.Daemon1",
                    "StatesChanged",
                    "/me/kevinlot/LokalDrive/Daemon",
                    None,
                ),
                (
                    "me.kevinlot.LokalDrive.Daemon",
                    "me.kevinlot.LokalDrive.Daemon1",
                    "StatusChanged",
                    "/me/kevinlot/LokalDrive/Daemon",
                    None,
                ),
                (
                    "org.freedesktop.DBus",
                    "org.freedesktop.DBus",
                    "NameOwnerChanged",
                    "/org/freedesktop/DBus",
                    "me.kevinlot.LokalDrive.Daemon",
                ),
            ],
        )

    def test_many_shown_paths_are_pruned(self):
        self.module.PRUNE_AT = 2
        self.extension._prune_at = 2
        self.show("/drive/a.txt", "/drive/b.txt")
        del self.gi.shown["/drive/a.txt"]
        self.show("/drive/c.txt")
        self.assertEqual(set(self.extension._shown), {"/drive/b.txt", "/drive/c.txt"})


if __name__ == "__main__":
    unittest.main()
