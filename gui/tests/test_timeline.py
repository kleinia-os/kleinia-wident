# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the chart model built from a history snapshot."""

import unittest

from kleinia_workloads import catalogue, fmt, i18n, model, timeline

NOW = 1_766_931_600_000
WINDOW = 3_600_000
START = NOW - WINDOW


def segment(start_minute, end_minute, scenario, focused=False):
    return model.HistorySegment(
        start_ms=START + int(start_minute * 60_000),
        end_ms=START + int(end_minute * 60_000),
        scenario=scenario,
        focused=focused,
    )


def subject(unit, segments, live=True, desktop_id=None, exe=None):
    return model.HistorySubject(
        unit=unit,
        desktop_id=desktop_id,
        exe=exe,
        live=live,
        segments=tuple(segments),
    )


def system_segment(start_minute, end_minute, scenario, unit="u.scope"):
    return model.SystemSegment(
        start_ms=START + int(start_minute * 60_000),
        end_ms=START + int(end_minute * 60_000),
        scenario=scenario,
        unit=unit,
    )


def history(subjects, system=(), window_ms=WINDOW, truncated=False):
    return model.History(
        schema=2,
        window_ms=window_ms,
        now_ms=NOW,
        truncated=truncated,
        system=tuple(system),
        subjects=tuple(subjects),
    )


def unnamed(_desktop_id):
    return None


class TimelineTest(unittest.TestCase):
    def setUp(self):
        i18n.set_language("en")
        self.formatter = fmt.Formatter("en")

    def tearDown(self):
        i18n.set_language(None)

    def build(self, value, **kwargs):
        return timeline.build_timeline(
            value, NOW, self.formatter, catalogue, lookup=unnamed, **kwargs
        )

    def build_at(self, value, now_ms, **kwargs):
        return timeline.build_timeline(
            value, now_ms, self.formatter, catalogue, lookup=unnamed, **kwargs
        )

    def test_system_row_comes_first(self):
        built = self.build(
            history(
                [subject("app-a.scope", [segment(0, 30, "build")])],
                [system_segment(0, 30, "build")],
            )
        )
        self.assertEqual(built.rows[0].unit, None)
        self.assertEqual(built.rows[0].name, "Scenes")
        self.assertEqual(len(built.rows), 2)
        self.assertEqual(built.rows[0].segments[0].scenario, "build")
        self.assertEqual(built.rows[0].segments[0].label, "Compilation")
        self.assertEqual(built.window_ms, WINDOW)

    def test_adjacent_equal_segments_merge(self):
        built = self.build(
            history(
                [
                    subject(
                        "app-a.scope",
                        [
                            segment(0, 10, "build", True),
                            segment(10, 20, "build", True),
                            segment(20, 30, "build", False),
                        ],
                    )
                ]
            )
        )
        segments = built.rows[1].segments
        self.assertEqual(len(segments), 2)
        self.assertEqual(segments[0].x, 0.0)
        self.assertAlmostEqual(segments[0].width, 20 / 60)
        self.assertTrue(segments[0].focused)
        self.assertFalse(segments[1].focused)
        self.assertEqual(built.rows[1].total_ms, 30 * 60_000)

    def test_segments_are_clipped_to_the_window(self):
        built = self.build(
            history(
                [
                    subject(
                        "app-a.scope",
                        [
                            segment(-30, 10, "build"),
                            segment(50, 70, "build"),
                            segment(61, 70, "build"),
                        ],
                    )
                ]
            )
        )
        segments = built.rows[1].segments
        self.assertEqual(len(segments), 2)
        self.assertEqual(segments[0].x, 0.0)
        self.assertAlmostEqual(segments[0].width, 10 / 60)
        self.assertAlmostEqual(segments[1].x, 50 / 60)
        self.assertAlmostEqual(segments[1].width, 10 / 60)
        for item in segments:
            self.assertGreaterEqual(item.x, 0.0)
            self.assertLessEqual(item.x + item.width, 1.0)

    def test_attention_order_beats_duration(self):
        built = self.build(
            history(
                [
                    subject("app-back.scope", [segment(0, 30, "build")]),
                    subject("app-focus.scope", [segment(0, 5, "game")]),
                    subject("app-visible.scope", [segment(0, 20, "build")]),
                ]
            ),
            attention={
                "app-focus.scope": "focused",
                "app-visible.scope": "visible",
                "app-back.scope": "background",
            },
        )
        self.assertEqual(
            [row.unit for row in built.rows[1:]],
            ["app-focus.scope", "app-visible.scope", "app-back.scope"],
        )

    def test_ended_subjects_come_after_every_live_one(self):
        built = self.build(
            history(
                [
                    subject("app-ended.scope", [segment(0, 50, "build")], live=False),
                    subject("app-back.scope", [segment(0, 10, "build")]),
                    subject("app-focus.scope", [segment(0, 5, "game")]),
                ]
            ),
            attention={"app-focus.scope": "focused", "app-back.scope": "background"},
        )
        self.assertEqual(
            [row.unit for row in built.rows[1:]],
            ["app-focus.scope", "app-back.scope", "app-ended.scope"],
        )
        self.assertEqual(built.rows[-1].attention, "unknown")

    def test_one_group_sorts_by_duration_then_by_name(self):
        built = self.build(
            history(
                [
                    subject("app-b.scope", [segment(0, 10, "build")]),
                    subject("app-a.scope", [segment(10, 20, "build")]),
                    subject("app-long.scope", [segment(0, 30, "build")]),
                ]
            ),
            attention={
                "app-a.scope": "background",
                "app-b.scope": "background",
                "app-long.scope": "background",
            },
        )
        self.assertEqual(
            [row.unit for row in built.rows[1:]],
            ["app-long.scope", "app-a.scope", "app-b.scope"],
        )

    def test_open_segment_decides_without_a_mapping(self):
        built = self.build(
            history(
                [
                    subject("app-old.scope", [segment(0, 10, "build", True)]),
                    subject("app-open.scope", [segment(55, 60, "game", True)]),
                ]
            )
        )
        self.assertEqual(built.rows[1].unit, "app-open.scope")
        self.assertEqual(built.rows[1].attention, "focused")

    def test_subject_rows_are_capped(self):
        subjects = [
            subject(f"app-{index}.scope", [segment(0, 10, "build")])
            for index in range(12)
        ]
        built = self.build(history(subjects))
        self.assertEqual(len(built.rows), 1 + timeline.MAX_SUBJECT_ROWS)
        self.assertEqual(len(built.rows), 9)

    def test_ended_subjects_need_a_scenario(self):
        built = self.build(
            history(
                [
                    subject("app-ended-empty.scope", [segment(0, 10, None)], live=False),
                    subject("app-ended-build.scope", [segment(0, 10, "build")], live=False),
                    subject("app-live-empty.scope", [segment(0, 10, None)], live=True),
                ]
            )
        )
        self.assertEqual(
            [row.unit for row in built.rows[1:]],
            ["app-ended-build.scope", "app-live-empty.scope"],
        )

    def test_unknown_scenario_keeps_its_id(self):
        built = self.build(
            history([subject("app-a.scope", [segment(0, 10, "quantum-tea")])])
        )
        item = built.rows[1].segments[0]
        self.assertEqual(item.label, "quantum-tea")
        self.assertIsNone(item.series)

    def test_ticks(self):
        built = self.build(history([]))
        self.assertEqual(len(built.ticks), 5)
        self.assertEqual([tick.x for tick in built.ticks], [0.0, 0.25, 0.5, 0.75, 1.0])
        self.assertEqual(built.ticks[0].label, self.formatter.clock(START))
        self.assertTrue(built.ticks[-1].is_now)
        self.assertEqual(built.ticks[-1].label, "Now")
        self.assertFalse(built.ticks[0].is_now)

    def test_summary(self):
        built = self.build(
            history(
                [
                    subject("app-build.scope", [segment(0, 21, "build")]),
                    subject("app-music.scope", [segment(10, 46, "audio-playback")]),
                ]
            )
        )
        self.assertEqual(
            timeline.summary(built, self.formatter, catalogue),
            "Past hour: Audio playback 36 min, Compilation 21 min",
        )

    def test_summary_without_scenarios(self):
        built = self.build(history([subject("app-a.scope", [segment(0, 10, None)])]))
        self.assertEqual(
            timeline.summary(built, self.formatter, catalogue),
            "Past hour: nothing was recognized",
        )

    def test_the_running_segment_follows_the_clock(self):
        built = self.build_at(
            history(
                [subject("app-a.scope", [segment(55, 60, "build")])],
                [system_segment(55, 60, "build")],
            ),
            NOW + 10 * 60_000,
        )
        item = built.rows[1].segments[-1]
        self.assertEqual(item.end_ms, NOW + 10 * 60_000)
        self.assertAlmostEqual(item.x, 45 / 60)
        self.assertAlmostEqual(item.x + item.width, 1.0)
        track = built.rows[0].segments[-1]
        self.assertEqual(track.end_ms, NOW + 10 * 60_000)
        self.assertAlmostEqual(track.x + track.width, 1.0)

    def test_a_running_segment_fills_the_window_it_reaches(self):
        built = self.build_at(
            history([subject("app-a.scope", [segment(0, 60, "build")])]),
            NOW + 30 * 60_000,
        )
        item = built.rows[1].segments[-1]
        self.assertEqual(item.start_ms, START + 30 * 60_000)
        self.assertEqual(item.end_ms, NOW + 30 * 60_000)
        self.assertEqual((item.x, item.width), (0.0, 1.0))

    def test_an_ended_subject_does_not_follow_the_clock(self):
        built = self.build_at(
            history([subject("app-a.scope", [segment(55, 60, "build")], live=False)]),
            NOW + 10 * 60_000,
        )
        item = built.rows[1].segments[-1]
        self.assertEqual(item.end_ms, NOW)
        self.assertLess(item.x + item.width, 1.0)

    def test_a_subject_whose_last_segment_stopped_does_not_follow_the_clock(self):
        built = self.build_at(
            history([subject("app-a.scope", [segment(45, 50, "build")])]),
            NOW + 10 * 60_000,
        )
        item = built.rows[1].segments[-1]
        self.assertEqual(item.end_ms, START + 50 * 60_000)
        self.assertLess(item.x + item.width, 1.0)

    def test_the_summary_grows_with_the_clock(self):
        snapshot = history([subject("app-build.scope", [segment(39, 60, "build")])])
        self.assertEqual(
            timeline.summary(self.build(snapshot), self.formatter, catalogue),
            "Past hour: Compilation 21 min",
        )
        self.assertEqual(
            timeline.summary(
                self.build_at(snapshot, NOW + 10 * 60_000), self.formatter, catalogue
            ),
            "Past hour: Compilation 31 min",
        )

    def test_narrow_window(self):
        narrow = model.HistorySegment(
            start_ms=NOW - 600_000, end_ms=NOW, scenario="build", focused=False
        )
        built = timeline.build_timeline(
            history([subject("app-a.scope", [narrow])], window_ms=600_000),
            NOW,
            self.formatter,
            catalogue,
            lookup=unnamed,
        )
        self.assertEqual(built.window_ms, 600_000)
        segments = built.rows[1].segments
        self.assertEqual(len(segments), 1)
        self.assertAlmostEqual(segments[0].width, 1.0)


if __name__ == "__main__":
    unittest.main()
