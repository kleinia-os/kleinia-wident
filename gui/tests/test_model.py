# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the parsers of the daemon's JSON."""

import dataclasses
import json
import unittest

from kleinia_workloads import model

PROFILE = {
    "schema": 2,
    "unit": "user-1000/wident-s2-build.scope",
    "identity": {
        "launch": "session",
        "desktop_id": None,
        "desktop_categories": [],
        "flatpak_id": None,
        "steam_appid": None,
        "rpm": None,
        "exe": ["/usr/lib/rust-1.97/bin/cargo"],
        "exe_count": 1,
        "names": ["cargo"],
        "names_count": 1,
        "agent_class": None,
    },
    "attention": {"state": "unknown", "fullscreen": False},
    "axes": {
        "cpu": {
            "value": "throughput",
            "confidence": 0.9,
            "source": "io.kleinia.apps.dev/build-tools",
            "stable_ms": 0,
        },
        "io": {
            "value": "latency",
            "confidence": 0.9,
            "source": "io.kleinia.apps.dev/build-tools",
            "stable_ms": 0,
        },
        "mem": {
            "value": "unknown",
            "confidence": 0.0,
            "source": None,
            "stable_ms": 0,
        },
    },
    "devices": {
        "gpu": None,
        "audio": {"playback": True, "capturing": True, "roles": ["Communication"]},
    },
    "scenario": "build",
    "stable_ms": 305,
    "evidence": [
        {
            "kind": "name",
            "rule": "io.kleinia.apps.dev/build-tools",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "mem", "scenario"],
        }
    ],
}

SYSTEM = {
    "schema": 2,
    "dominant": {"scenario": "build", "unit": "user-1000/x.scope", "stable_ms": 4000},
    "focus": "user-1000/x.scope",
    "subjects": 3,
    "tasks": 9,
    "sources": {
        "systemd": {"health": "ok", "detail": ""},
        "cgroup": {"health": "ok", "detail": ""},
        "drm": {"health": "degraded", "detail": "no GPU is reported"},
        "focus": {"health": "unavailable", "detail": "the extension is off"},
    },
    "rules": {
        "loaded": ["io.kleinia.core", "io.kleinia.apps.dev"],
        "rejected": [
            {
                "pack": "my-tools",
                "path": "~/.local/share/kleinia/wident/rules.d/my-tools.json",
                "reason": "line 12: invalid regular expression",
            }
        ],
        "builtin_only": False,
    },
}

HISTORY = {
    "schema": 2,
    "window_ms": 3_600_000,
    "now_ms": 1_766_931_600_000,
    "truncated": False,
    "system": [
        {
            "start_ms": 1_766_930_400_000,
            "end_ms": 1_766_931_600_000,
            "scenario": "build",
            "unit": "app-org.gnome.Console-2.scope",
        }
    ],
    "subjects": [
        {
            "unit": "app-org.gnome.Console-2.scope",
            "desktop_id": "org.gnome.Console",
            "exe": "cargo",
            "live": True,
            "segments": [
                {
                    "start_ms": 1_766_930_400_000,
                    "end_ms": 1_766_931_000_000,
                    "scenario": "build",
                    "focused": True,
                },
                {
                    "start_ms": 1_766_931_000_000,
                    "end_ms": 1_766_931_600_000,
                    "scenario": None,
                    "focused": False,
                },
            ],
        }
    ],
}


class ProfileTest(unittest.TestCase):
    def test_real_profile_parses(self):
        profile = model.parse_profile(json.dumps(PROFILE))
        self.assertEqual(profile.schema, 2)
        self.assertEqual(profile.unit, "user-1000/wident-s2-build.scope")
        self.assertEqual(profile.identity.exe, ("/usr/lib/rust-1.97/bin/cargo",))
        self.assertEqual(profile.identity.exe_count, 1)
        self.assertEqual(profile.attention.state, "unknown")
        self.assertFalse(profile.attention.fullscreen)
        self.assertEqual(profile.axes.cpu.value, "throughput")
        self.assertIsNone(profile.axes.mem.value, "the unknown sentinel is None")
        self.assertEqual(profile.axes.cpu.confidence, 0.9)
        self.assertIsNone(profile.axes.mem.source)
        self.assertEqual(profile.devices.audio.roles, ("Communication",))
        self.assertIsNone(profile.devices.gpu)
        self.assertEqual(profile.scenario, "build")
        self.assertEqual(profile.evidence[0].lanes, ("cpu", "io", "mem", "scenario"))

    def test_bytes_are_accepted(self):
        profile = model.parse_profile(json.dumps(PROFILE).encode())
        self.assertEqual(profile.unit, PROFILE["unit"])

    def test_schema_mismatch_is_refused(self):
        document = dict(PROFILE, schema=1)
        with self.assertRaises(model.ModelError) as caught:
            model.parse_profile(json.dumps(document))
        self.assertIn("schema", str(caught.exception))
        with self.assertRaises(model.ModelError):
            model.parse_system_state(json.dumps(dict(SYSTEM, schema=1)))
        with self.assertRaises(model.ModelError):
            model.parse_history(json.dumps(dict(HISTORY, schema=1)))

    def test_broken_json_is_refused(self):
        for text in ("{", "[]", "null", '"text"'):
            with self.assertRaises(model.ModelError):
                model.parse_profile(text)

    def test_missing_field_is_refused(self):
        document = json.loads(json.dumps(PROFILE))
        del document["identity"]["exe"]
        with self.assertRaises(model.ModelError) as caught:
            model.parse_profile(json.dumps(document))
        self.assertIn("identity.exe", str(caught.exception))

    def test_wrong_type_is_refused(self):
        document = json.loads(json.dumps(PROFILE))
        document["stable_ms"] = -1
        with self.assertRaises(model.ModelError):
            model.parse_profile(json.dumps(document))
        document = json.loads(json.dumps(PROFILE))
        document["attention"]["fullscreen"] = "no"
        with self.assertRaises(model.ModelError):
            model.parse_profile(json.dumps(document))

    def test_unknown_enum_values_are_kept(self):
        document = json.loads(json.dumps(PROFILE))
        document["axes"]["cpu"]["value"] = "turbo"
        document["attention"]["state"] = "peeking"
        document["identity"]["launch"] = "container"
        document["evidence"][0]["kind"] = "guess"
        profile = model.parse_profile(json.dumps(document))
        self.assertEqual(profile.axes.cpu.value, "turbo")
        self.assertEqual(profile.attention.state, "peeking")
        self.assertEqual(profile.identity.launch, "container")
        self.assertEqual(profile.evidence[0].kind, "guess")

    def test_profile_is_frozen(self):
        profile = model.parse_profile(json.dumps(PROFILE))
        with self.assertRaises(dataclasses.FrozenInstanceError):
            profile.unit = "other"


class SystemStateTest(unittest.TestCase):
    def test_system_state_parses(self):
        state = model.parse_system_state(json.dumps(SYSTEM))
        self.assertEqual(state.dominant.scenario, "build")
        self.assertEqual(state.dominant.stable_ms, 4_000)
        self.assertEqual(state.focus, "user-1000/x.scope")
        self.assertEqual(state.subjects, 3)
        self.assertEqual(state.sources["drm"].health, "degraded")
        self.assertEqual(state.rules.loaded[0], "io.kleinia.core")
        self.assertEqual(state.rules.rejected[0].reason, "line 12: invalid regular expression")
        self.assertFalse(state.rules.builtin_only)

    def test_unknown_health_and_pack_are_kept(self):
        document = json.loads(json.dumps(SYSTEM))
        document["sources"]["cgroup"]["health"] = "flaky"
        document["rules"]["loaded"].append("org.example.custom")
        state = model.parse_system_state(json.dumps(document))
        self.assertEqual(state.sources["cgroup"].health, "flaky")
        self.assertEqual(state.rules.loaded[-1], "org.example.custom")

    def test_no_dominant_and_no_focus(self):
        document = json.loads(json.dumps(SYSTEM))
        document["dominant"] = None
        document["focus"] = None
        state = model.parse_system_state(json.dumps(document))
        self.assertIsNone(state.dominant)
        self.assertIsNone(state.focus)

    def test_sources_are_read_only(self):
        state = model.parse_system_state(json.dumps(SYSTEM))
        with self.assertRaises(TypeError):
            state.sources["drm"] = model.SourceStatus("ok", "")

    def test_rules_are_required(self):
        document = json.loads(json.dumps(SYSTEM))
        del document["rules"]
        with self.assertRaises(model.ModelError):
            model.parse_system_state(json.dumps(document))


class HistoryTest(unittest.TestCase):
    def test_history_parses(self):
        history = model.parse_history(json.dumps(HISTORY))
        self.assertEqual(history.window_ms, 3_600_000)
        self.assertEqual(history.now_ms, 1_766_931_600_000)
        self.assertFalse(history.truncated)
        self.assertEqual(history.system[0].scenario, "build")
        subject = history.subjects[0]
        self.assertTrue(subject.live)
        self.assertEqual(subject.desktop_id, "org.gnome.Console")
        self.assertEqual(len(subject.segments), 2)
        self.assertTrue(subject.segments[0].focused)
        self.assertIsNone(subject.segments[1].scenario)

    def test_empty_history(self):
        document = dict(HISTORY, system=[], subjects=[], truncated=True)
        history = model.parse_history(json.dumps(document))
        self.assertEqual(history.system, ())
        self.assertEqual(history.subjects, ())
        self.assertTrue(history.truncated)

    def test_unknown_scenario_is_kept(self):
        document = json.loads(json.dumps(HISTORY))
        document["subjects"][0]["segments"][0]["scenario"] = "quantum-tea"
        history = model.parse_history(json.dumps(document))
        self.assertEqual(history.subjects[0].segments[0].scenario, "quantum-tea")

    def test_reversed_segment_is_refused(self):
        document = json.loads(json.dumps(HISTORY))
        document["subjects"][0]["segments"][0]["end_ms"] = 1
        with self.assertRaises(model.ModelError):
            model.parse_history(json.dumps(document))
        document = json.loads(json.dumps(HISTORY))
        document["system"][0]["end_ms"] = document["system"][0]["start_ms"] - 1
        with self.assertRaises(model.ModelError):
            model.parse_history(json.dumps(document))

    def test_missing_segments_is_refused(self):
        document = json.loads(json.dumps(HISTORY))
        del document["subjects"][0]["segments"]
        with self.assertRaises(model.ModelError):
            model.parse_history(json.dumps(document))

    def test_extra_keys_are_ignored(self):
        document = json.loads(json.dumps(HISTORY))
        document["future"] = {"anything": True}
        document["subjects"][0]["color"] = "amber"
        history = model.parse_history(json.dumps(document))
        self.assertEqual(len(history.subjects), 1)


if __name__ == "__main__":
    unittest.main()
