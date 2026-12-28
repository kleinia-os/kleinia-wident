# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the vocabulary tables."""

import glob
import json
import os
import unittest

from kleinia_workloads import catalogue, i18n

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
RULES = os.path.join(ROOT, "rules.d")


def _rule_ids(node):
    """Every ``id`` of a rule object below ``node``, in file order.

    A rule object is a mapping that carries both an ``id`` and the rest of
    its declaration; condition objects carry no id, so descending into the
    values of an id-bearing mapping and into lists finds the scenarios,
    profiles, fallbacks and apps of a pack without guessing key names.
    """
    found = []
    if isinstance(node, dict):
        if isinstance(node.get("id"), str):
            found.append(node["id"])
        for key, value in node.items():
            if key != "id":
                found.extend(_rule_ids(value))
    elif isinstance(node, list):
        for item in node:
            found.extend(_rule_ids(item))
    return found


def shipped_rule_keys():
    """The ``<pack id>/<rule id>`` of every rule the shipped packs declare."""
    keys = set()
    for path in sorted(glob.glob(os.path.join(RULES, "*.json"))):
        with open(path, encoding="utf-8") as handle:
            pack = json.load(handle)
        pack_id = pack["id"]
        for name, value in pack.items():
            if name == "id":
                continue
            for rule_id in _rule_ids(value):
                keys.add("%s/%s" % (pack_id, rule_id))
    return keys


class UpperMessages:
    """A translation object that marks every message it sees."""

    def gettext(self, message):
        return message.upper()

    def ngettext(self, singular, plural, n):
        return singular.upper()


class CatalogueTest(unittest.TestCase):
    def setUp(self):
        i18n.set_language("en")

    def tearDown(self):
        i18n.set_language(None)

    def test_scene_names(self):
        self.assertEqual(catalogue.scene_name("video-call"), "Video call")
        self.assertEqual(catalogue.scene_name("build"), "Compilation")
        self.assertEqual(catalogue.scene_name("virtual-machine"), "Virtual machines")
        self.assertEqual(catalogue.scene_name("quantum-tea"), "quantum-tea")

    def test_scene_descriptions_and_phrases(self):
        self.assertIn("Build tools", catalogue.scene_description("build"))
        self.assertEqual(catalogue.scene_description("unknown-id"), "")
        self.assertEqual(
            catalogue.scene_phrase("video-call"), "You are on a video call"
        )
        self.assertIsNone(catalogue.scene_phrase("unknown-id"))

    def test_scenes_are_complete(self):
        scenes = catalogue.scenes()
        self.assertEqual(len(scenes), 9)
        self.assertEqual(tuple(scene.code for scene in scenes), catalogue.SCENES)
        for scene in scenes:
            self.assertTrue(scene.name)
            self.assertTrue(scene.description)
            self.assertTrue(scene.icon and scene.icon.endswith("-symbolic"))

    def test_icons(self):
        self.assertEqual(catalogue.scene_icon("build"), "applications-engineering-symbolic")
        self.assertIsNone(catalogue.scene_icon("quantum-tea"))

    def test_series_follow_the_design(self):
        self.assertEqual(catalogue.series_index("build"), 1)
        self.assertEqual(catalogue.series_index("audio-playback"), 2)
        self.assertEqual(catalogue.series_index("game"), 3)
        self.assertEqual(catalogue.series_index("video-call"), 3)
        self.assertIsNone(catalogue.series_index("batch-compute"))
        self.assertIsNone(catalogue.series_index(None))

    def test_pack_names(self):
        self.assertEqual(catalogue.pack_name("io.kleinia.core"), "Core rules")
        self.assertEqual(catalogue.pack_name("io.kleinia.apps.games"), "Games")
        self.assertEqual(catalogue.pack_name("org.example.pack"), "org.example.pack")

    def test_lane_names(self):
        self.assertEqual(catalogue.lane_name("cpu", "interactive"), "Interactive")
        self.assertEqual(catalogue.lane_name("cpu", "realtime"), "Realtime")
        self.assertEqual(catalogue.lane_name("io", "stream-read"), "Sequential read")
        self.assertEqual(catalogue.lane_name("io", "none"), "Almost none")
        self.assertEqual(catalogue.lane_name("mem", "streaming"), "Caching")
        self.assertEqual(catalogue.lane_name("mem", "growing"), "Growing")
        self.assertEqual(catalogue.lane_name("mem", None), "Unknown")
        self.assertEqual(catalogue.lane_name("cpu", "unknown"), "Unknown")
        self.assertEqual(catalogue.lane_name("cpu", "turbo"), "turbo")
        with self.assertRaises(ValueError):
            catalogue.lane_name("gpu", "busy")

    def test_rule_reasons(self):
        self.assertEqual(
            catalogue.rule_reason("io.kleinia.core/video-call"),
            "A call app that is capturing audio",
        )
        self.assertEqual(
            catalogue.rule_reason("io.kleinia.apps.dev/build"),
            "Build tools such as make, ninja or cargo are running",
        )
        self.assertEqual(catalogue.rule_reason("org.example/rule"), "org.example/rule")

    def test_every_shipped_rule_has_a_reason(self):
        keys = shipped_rule_keys()
        self.assertIn("io.kleinia.core/io-none", keys)
        self.assertIn("io.kleinia.apps.dev/build-tools", keys)
        for key in sorted(keys):
            with self.subTest(rule=key):
                reason = catalogue.rule_reason(key)
                self.assertNotEqual(
                    reason, key,
                    "%s reaches the evidence list as a bare id; add its "
                    "sentence to catalogue._rule_reasons" % key,
                )
                self.assertTrue(reason.strip())

    def test_names_follow_the_installed_translation(self):
        i18n.install_translations(UpperMessages())
        self.assertEqual(catalogue.scene_name("build"), "COMPILATION")
        self.assertEqual(catalogue.pack_name("io.kleinia.core"), "CORE RULES")
        self.assertEqual(catalogue.steam_game(), "STEAM GAME")
        self.assertEqual(catalogue.unknown_program(), "UNKNOWN PROGRAM")
        self.assertEqual(catalogue.system_track_name(), "SCENES")
        i18n.set_language("en")
        self.assertEqual(catalogue.scene_name("build"), "Compilation")


if __name__ == "__main__":
    unittest.main()
