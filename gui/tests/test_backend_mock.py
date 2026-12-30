# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the in-process backend the window uses without a service."""

import time
import unittest

from gi.repository import GLib

from kleinia_workloads import backend, model

CLOCK = 1_766_931_600.0
NOW = int(CLOCK * 1_000)


class Recorder:
    def __init__(self, instance):
        self.connections = []
        self.changes = []
        instance.connect(
            "connection-changed",
            lambda _obj, state, detail: self.connections.append((state, detail)),
        )
        instance.connect(
            "changed", lambda _obj, kind, unit: self.changes.append((kind, unit))
        )


def started(scenario, **kwargs):
    instance = backend.MockBackend(scenario, clock=lambda: CLOCK, **kwargs)
    recorder = Recorder(instance)
    instance.start()
    return instance, recorder


class StartTest(unittest.TestCase):
    def test_call_scenario(self):
        instance, recorder = started("call")
        self.assertEqual(recorder.connections, [("connected", "")])
        units = instance.subjects()
        self.assertEqual(len(units), 6)
        self.assertEqual(units[0], "app-org.jitsi.JitsiMeet.scope")
        profile = instance.profile(units[0])
        self.assertEqual(profile.schema, model.SCHEMA_VERSION)
        self.assertEqual(profile.scenario, "video-call")
        self.assertEqual(profile.attention.state, "focused")
        self.assertTrue(profile.devices.audio.capturing)
        state = instance.system_state()
        self.assertEqual(state.dominant.scenario, "video-call")
        self.assertEqual(state.subjects, 6)
        self.assertEqual(len(state.rules.loaded), 5)
        self.assertEqual(len(instance.scenarios()), 9)
        instance.stop()
        with self.assertRaises(backend.BackendError) as caught:
            instance.subjects()
        self.assertEqual(caught.exception.kind, "unavailable")

    def test_every_scenario_serves_parseable_profiles(self):
        expected = {
            "call": 6,
            "game": 6,
            "build": 6,
            "none": 4,
            "no-focus": 6,
            "rule-error": 6,
            "empty": 0,
        }
        for scenario, count in expected.items():
            with self.subTest(scenario=scenario):
                instance, recorder = started(scenario)
                self.assertEqual(recorder.connections, [("connected", "")])
                units = instance.subjects()
                self.assertEqual(len(units), count)
                for unit in units:
                    profile = instance.profile(unit)
                    self.assertEqual(profile.unit, unit)
                    self.assertEqual(profile.schema, 3)
                    self.assertIn(
                        profile.axes.cpu.value,
                        {None, "interactive", "throughput", "background", "idle"},
                    )
                instance.system_state()
                instance.history()
                instance.stop()

    def test_game_and_build_focus(self):
        game, _ = started("game")
        self.assertEqual(game.system_state().dominant.scenario, "game")
        self.assertEqual(game.profile("app-steam-game.scope").attention.fullscreen, True)
        build, _ = started("build")
        self.assertEqual(build.system_state().dominant.scenario, "build")
        self.assertAlmostEqual(build.profile("app-org.gnome.Console-2.scope").stable_ms, 160_000)

    def test_none_scenario_has_no_dominant(self):
        instance, _ = started("none")
        state = instance.system_state()
        self.assertIsNone(state.dominant)
        self.assertEqual(state.focus, "dbus-:1.2-org.gnome.Nautilus@0.service")
        self.assertEqual(instance.profile(state.focus).scenario, None)

    def test_no_focus_scenario(self):
        instance, _ = started("no-focus")
        state = instance.system_state()
        self.assertIsNone(state.focus)
        self.assertIsNone(state.dominant)
        self.assertEqual(state.sources["focus"].health, "unavailable")
        for unit in instance.subjects():
            self.assertEqual(instance.profile(unit).attention.state, "unknown")
        history = instance.history()
        self.assertEqual(history.system, ())
        for subject in history.subjects:
            for segment in subject.segments:
                self.assertFalse(segment.focused)

    def test_rule_error_scenario(self):
        instance, recorder = started("rule-error")
        rejected = instance.system_state().rules.rejected
        self.assertEqual(len(rejected), 1)
        self.assertEqual(rejected[0].pack, "my-tools")
        self.assertTrue(
            rejected[0].path.startswith(
                GLib.get_user_data_dir() + "/kleinia/wident/rules.d/"
            )
        )
        self.assertEqual(rejected[0].reason, "line 12: invalid regular expression")
        instance.reload()
        self.assertEqual(instance.system_state().rules.rejected, ())
        self.assertEqual(recorder.changes, [("system", None)])

    def test_empty_scenario(self):
        instance, _ = started("empty")
        self.assertEqual(instance.subjects(), [])
        self.assertEqual(instance.system_state().subjects, 0)
        self.assertIsNone(instance.system_state().dominant)
        history = instance.history()
        self.assertEqual(history.subjects, ())
        self.assertEqual(history.system, ())

    def test_down_scenario(self):
        instance = backend.MockBackend("down", clock=lambda: CLOCK)
        recorder = Recorder(instance)
        instance.start()
        self.assertEqual(recorder.connections[0][0], "disconnected")
        with self.assertRaises(backend.BackendError) as caught:
            instance.subjects()
        self.assertEqual(caught.exception.kind, "unavailable")
        instance.start_service()
        self.assertEqual(
            [state for state, _detail in recorder.connections],
            ["disconnected", "connected"],
        )
        self.assertEqual(recorder.changes, [("system", None)])
        self.assertEqual(len(instance.subjects()), 6)
        self.assertEqual(instance.system_state().dominant.scenario, "video-call")

    def test_slow_scenario_sleeps(self):
        instance, _ = started("slow", delay_s=0.02)
        began = time.monotonic()
        instance.subjects()
        instance.system_state()
        instance.history()
        self.assertGreaterEqual(time.monotonic() - began, 0.06)

    def test_unknown_scenario_is_refused(self):
        with self.assertRaises(backend.BackendError) as caught:
            backend.MockBackend("bogus")
        self.assertEqual(caught.exception.kind, "invalid")
        with self.assertRaises(ValueError):
            backend.MockBackend("call", delay_s=-1.0)

    def test_profile_of_unknown_unit(self):
        instance, _ = started("call")
        with self.assertRaises(backend.BackendError) as caught:
            instance.profile("app-nope.scope")
        self.assertEqual(caught.exception.kind, "invalid")

    def test_start_is_needed(self):
        instance = backend.MockBackend("call", clock=lambda: CLOCK)
        with self.assertRaises(backend.BackendError) as caught:
            instance.system_state()
        self.assertEqual(caught.exception.kind, "unavailable")


class HistoryTest(unittest.TestCase):
    def test_history_is_anchored_to_the_clock(self):
        instance, _ = started("call")
        history = instance.history()
        self.assertEqual(history.now_ms, NOW)
        self.assertEqual(history.window_ms, 3_600_000)
        self.assertFalse(history.truncated)
        self.assertEqual(len(history.subjects), 4)
        self.assertEqual(len(history.system), 3)
        for subject in history.subjects:
            for segment in subject.segments:
                self.assertGreaterEqual(segment.start_ms, NOW - 3_600_000)
                self.assertLessEqual(segment.end_ms, NOW)
        call = history.subjects[0]
        self.assertEqual(call.unit, "app-org.jitsi.JitsiMeet.scope")
        self.assertEqual(call.segments[0].start_ms, NOW - 780_000)
        self.assertTrue(call.segments[0].focused)
        self.assertEqual(len(call.segments), 1)

    def test_window_is_clamped(self):
        instance, _ = started("call")
        self.assertEqual(instance.history(1_000).window_ms, 60_000)
        self.assertEqual(instance.history(10_000_000).window_ms, 3_600_000)
        self.assertEqual(instance.history(0).window_ms, 60_000)
        narrow = instance.history(60_000)
        self.assertTrue(narrow.subjects)
        for subject in narrow.subjects:
            for segment in subject.segments:
                self.assertGreaterEqual(segment.start_ms, NOW - 60_000)
                self.assertLessEqual(segment.end_ms, NOW)

    def test_none_history_keeps_the_ended_build(self):
        instance, _ = started("none")
        history = instance.history()
        by_unit = {subject.unit: subject for subject in history.subjects}
        self.assertIn("app-org.gnome.Console-2.scope", by_unit)
        self.assertFalse(by_unit["app-org.gnome.Console-2.scope"].live)
        self.assertTrue(by_unit["app-org.gnome.Console-2.scope"].segments[0].scenario, "build")


class ResolveTest(unittest.TestCase):
    def resolve(self, keys):
        instance, _ = started("call")
        return instance.resolve(keys)

    def test_commands(self):
        self.assertEqual(self.resolve({"comm": "cargo"}).scenario, "build")
        self.assertEqual(self.resolve({"comm": "rsync"}).scenario, "backup-transfer")
        self.assertEqual(self.resolve({"comm": "ollama"}).scenario, "inference")
        self.assertIsNone(self.resolve({"comm": "bash"}).scenario)

    def test_steam_ids(self):
        self.assertIsNone(self.resolve({"steam_appid": "365670"}).scenario)
        self.assertEqual(self.resolve({"steam_appid": "123"}).scenario, "game")
        self.assertIsNone(self.resolve({"steam_appid": "not-a-number"}).scenario)

    def test_desktop_id_alone_is_not_a_scenario(self):
        profile = self.resolve({"desktop_id": "org.gnome.Console"})
        self.assertIsNone(profile.scenario)
        self.assertEqual(profile.schema, 3)


if __name__ == "__main__":
    unittest.main()
