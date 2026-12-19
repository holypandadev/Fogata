#!/usr/bin/env python3
"""Tests of app/linux/dev.holypanda.fogata.desktop, the entry the Flatpak installs: what
desktops read from it to show, find and group Fogata's window; and of the AppStream file
beside it, what software centres show.

    python3 -I -B tools/test_desktop_entry.py
"""

import configparser
import pathlib
import re
import sys
import unittest
import xml.etree.ElementTree as ElementTree

sys.dont_write_bytecode = True  # no __pycache__ in the repository
ROOT = pathlib.Path(__file__).resolve().parent.parent


def application_id():
    """The id the Linux runner gives its window (app/linux/CMakeLists.txt)."""
    cmake = (ROOT / "app/linux/CMakeLists.txt").read_text()
    return re.search(r'set\(APPLICATION_ID "([^"]+)"\)', cmake).group(1)


class DesktopEntry(unittest.TestCase):
    def setUp(self):
        self.app_id = application_id()
        path = ROOT / f"app/linux/{self.app_id}.desktop"
        entry = configparser.ConfigParser(interpolation=None, strict=True)
        entry.optionxform = str  # keys are case-sensitive
        entry.read_string(path.read_text(encoding="utf-8"))
        self.entry = entry["Desktop Entry"]

    def test_the_window_is_tied_to_its_entry(self):
        # The window's id is the entry's name, its icon and its class: the dock shows
        # Fogata's icon on its window, not a generic one beside a second launcher.
        self.assertEqual(self.entry["Icon"], self.app_id)
        self.assertEqual(self.entry["StartupWMClass"], self.app_id)
        self.assertEqual(self.entry["Type"], "Application")
        self.assertEqual(self.entry["Exec"], "fogata")
        self.assertEqual(self.entry["Terminal"], "false")

    def test_one_window_and_words_to_find_it(self):
        # One window: the desktop offers no "new window" that would start a second copy.
        self.assertEqual(self.entry["SingleMainWindow"], "true")
        for key in ("Keywords", "Categories"):
            with self.subTest(key=key):
                values = self.entry[key]
                self.assertTrue(values.endswith(";"), f"{key} must end with ;")
                self.assertTrue(all(values.split(";")[:-1]), f"{key} has an empty value")
        self.assertIn("chat", self.entry["Keywords"].split(";"))
        self.assertIn("Network", self.entry["Categories"].split(";"))


class Metainfo(unittest.TestCase):
    def setUp(self):
        self.app_id = application_id()
        path = ROOT / f"app/linux/{self.app_id}.metainfo.xml"
        self.root = ElementTree.parse(path).getroot()
        entry = configparser.ConfigParser(interpolation=None, strict=True)
        entry.optionxform = str
        entry.read_string(
            (ROOT / f"app/linux/{self.app_id}.desktop").read_text(encoding="utf-8")
        )
        self.entry = entry["Desktop Entry"]

    def test_it_names_the_application_and_its_entry(self):
        self.assertEqual(self.root.tag, "component")
        self.assertEqual(self.root.get("type"), "desktop-application")
        self.assertEqual(self.root.findtext("id"), self.app_id)
        self.assertEqual(self.root.findtext("name"), self.entry["Name"])
        self.assertEqual(
            self.root.findtext("launchable[@type='desktop-id']"), f"{self.app_id}.desktop"
        )
        self.assertEqual(
            [c.text for c in self.root.iterfind("categories/category")],
            self.entry["Categories"].split(";")[:-1],
        )

    def test_what_a_software_centre_needs(self):
        for tag in ("metadata_license", "project_license", "summary", "developer/name"):
            with self.subTest(tag=tag):
                self.assertTrue((self.root.findtext(tag) or "").strip())
        self.assertEqual(self.root.findtext("metadata_license"), "CC0-1.0")
        cargo = (ROOT / "Cargo.toml").read_text()
        self.assertIn(f'license = "{self.root.findtext("project_license")}"', cargo)
        # A summary is a phrase, without a period at its end.
        self.assertFalse(self.root.findtext("summary").endswith("."))
        self.assertIsNotNone(self.root.find("description/p"))
        self.assertIsNotNone(self.root.find("content_rating[@type='oars-1.1']"))
        for image in self.root.iterfind("screenshots/screenshot/image"):
            self.assertTrue(image.text.startswith("https://"))

    def test_its_latest_release_is_this_version(self):
        # Software centres show the first release as the version installed: it must be the
        # one the window says it is, so a new version needs its line here.
        version = re.search(
            r"const appVersion = '([^']+)';",
            (ROOT / "app/lib/src/version.dart").read_text(),
        ).group(1)
        releases = self.root.findall("releases/release")
        self.assertTrue(releases, "no <releases>")
        self.assertEqual(releases[0].get("version"), version)
        dates = [r.get("date") or "" for r in releases]
        for date in dates:
            self.assertRegex(date, r"^\d{4}-\d{2}-\d{2}$")
        self.assertEqual(dates, sorted(dates, reverse=True), "newest first")

    def test_the_flatpak_installs_it(self):
        script = (ROOT / "tools/beta/flatpak.sh").read_text()
        self.assertIn(
            f'"$repo_root/app/linux/{self.app_id}.metainfo.xml"', script
        )
        self.assertIn('"$files/share/metainfo/$APP_ID.metainfo.xml"', script)


if __name__ == "__main__":
    unittest.main()
