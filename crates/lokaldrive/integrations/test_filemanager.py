"""Tests of the file manager extension's menu logic: python3 -m unittest, from this folder."""

import importlib.util
import pathlib
import sys
import types
import unittest
from unittest import mock


def _load():
    """Imports the extension with a stand-in for PyGObject and Nautilus."""
    gi = types.ModuleType("gi")
    gi.require_version = lambda *_: None
    repository = types.ModuleType("gi.repository")
    for name in ("Gio", "GLib", "Nautilus", "Nemo"):
        setattr(repository, name, mock.MagicMock())
    repository.GObject = types.SimpleNamespace(GObject=type("GObject", (), {}))
    for name in ("MenuProvider", "InfoProvider", "ColumnProvider"):
        setattr(repository.Nautilus, name, type(name, (), {}))
    gi.repository = repository
    sys.modules.update({"gi": gi, "gi.repository": repository})
    path = pathlib.Path(__file__).with_name("filemanager.py")
    spec = importlib.util.spec_from_file_location("filemanager", path)
    module = importlib.util.module_from_spec(spec)
    with mock.patch.dict("os.environ", {"LOKALDRIVE_HOST": "nautilus"}):
        spec.loader.exec_module(module)
    return module


menu_entries = _load().menu_entries


class MenuEntries(unittest.TestCase):
    def test_an_online_file_can_be_kept_and_has_nothing_to_free(self):
        self.assertEqual(menu_entries(["online"], ["inherit"], False, False), [("pin", "pinned")])

    def test_a_cached_file_can_be_kept_or_freed(self):
        self.assertEqual(
            menu_entries(["cached"], ["inherit"], False, False),
            [("pin", "pinned"), ("free", "online-only")],
        )

    def test_unchecking_a_pinned_folder_follows_its_parent_again(self):
        self.assertEqual(
            menu_entries(["pinned"], ["pinned"], False, True),
            [("pinned-on", "inherit"), ("free", "online-only")],
        )

    def test_unchecking_inside_a_kept_folder_frees_the_item(self):
        self.assertEqual(
            menu_entries(["pinned"], ["inherit"], True, False)[0], ("pinned-on", "online-only")
        )
        self.assertEqual(
            menu_entries(["pinned"], ["pinned"], True, False)[0], ("pinned-on", "online-only")
        )

    def test_a_folder_may_hold_copies_to_free(self):
        self.assertIn(("free", "online-only"), menu_entries(["online"], ["inherit"], False, True))

    def test_a_mixed_selection_offers_to_keep_everything(self):
        self.assertEqual(
            menu_entries(["pinned", "online"], ["pinned", "inherit"], False, False)[0],
            ("pin", "pinned"),
        )



class Emblems(unittest.TestCase):
    def test_only_items_on_this_device_get_an_emblem(self):
        emblems = _load().EMBLEMS
        self.assertEqual(set(emblems), {"pinned", "pinned-pending", "cached"})
        self.assertNotIn("online", emblems)


if __name__ == "__main__":
    unittest.main()
