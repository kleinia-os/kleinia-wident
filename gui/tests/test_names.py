# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the name the window shows for a subject."""

import dataclasses
import json
import unittest

from kleinia_workloads import i18n, model, names

from .test_model import PROFILE


def profile(**changes):
    document = json.loads(json.dumps(PROFILE))
    for path, value in changes.items():
        section, _, key = path.partition("__")
        if key:
            document[section][key] = value
        else:
            document[section] = value
    return model.parse_profile(json.dumps(document))


class DisplayNameTest(unittest.TestCase):
    def setUp(self):
        i18n.set_language("en")

    def tearDown(self):
        i18n.set_language(None)

    def test_desktop_entry_wins(self):
        subject = profile(identity__desktop_id="org.gnome.Console")
        calls = []

        def lookup(desktop_id):
            calls.append(desktop_id)
            if desktop_id == "org.gnome.Console":
                return "Console", "utilities-terminal-symbolic"
            return None

        self.assertEqual(names.display_name(subject, lookup), "Console")
        self.assertEqual(calls, ["org.gnome.Console"])

    def test_flatpak_id_is_the_second_choice(self):
        subject = profile(
            identity__desktop_id="org.example.missing",
            identity__flatpak_id="org.example.App",
        )

        def lookup(desktop_id):
            return None if desktop_id == "org.example.missing" else ("App", None)

        self.assertEqual(names.display_name(subject, lookup), "App")

    def test_steam_before_executable(self):
        subject = profile(
            identity__desktop_id=None,
            identity__steam_appid="730",
            identity__exe=["/usr/bin/game.x86_64"],
            identity__exe_count=1,
        )
        self.assertEqual(names.display_name(subject, lambda _: None), "Steam game")

    def test_executable_file_name(self):
        subject = profile(identity__desktop_id=None)
        self.assertEqual(
            names.display_name(subject, lambda _: None), "cargo"
        )

    def test_unit_when_nothing_else_is_known(self):
        subject = profile(identity__desktop_id=None, identity__exe=[], identity__exe_count=0)
        self.assertEqual(
            names.display_name(subject, lambda _: None), subject.unit
        )

    def test_unknown_program_when_even_the_unit_is_empty(self):
        subject = profile(identity__desktop_id=None, identity__exe=[], identity__exe_count=0)
        subject = dataclasses.replace(subject, unit="")
        self.assertEqual(
            names.display_name(subject, lambda _: None), "Unknown program"
        )

    def test_history_subject_uses_desktop_then_executable(self):
        live = model.HistorySubject(
            unit="run-u7.service",
            desktop_id="org.gnome.Decibels",
            exe="/usr/bin/decibels",
            live=True,
            segments=(),
        )
        self.assertEqual(
            names.display_name(live, lambda _: ("Decibels", None)), "Decibels"
        )
        self.assertEqual(names.display_name(live, lambda _: None), "decibels")
        ended = model.HistorySubject(
            unit="run-u8.service", desktop_id=None, exe=None, live=False, segments=()
        )
        self.assertEqual(names.display_name(ended, lambda _: None), "run-u8.service")

    def test_default_lookup_is_lazy(self):
        try:
            from gi.repository import Gio  # noqa: F401
        except ImportError:
            self.skipTest("PyGObject is not installed")
        self.assertIsNone(names.default_lookup("io.kleinia.no-such-desktop-entry"))


if __name__ == "__main__":
    unittest.main()
