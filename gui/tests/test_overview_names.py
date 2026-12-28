#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests that the chart of the overview names a row after the program now.

The daemon freezes the identity of a subject when it first sees it, and for a
service it starts on demand that first identity is the executor that replaced
itself with the program a moment later. The history therefore calls such a
subject ``systemd-executor`` forever, while every later profile names the
program that is running. The overview reads those profiles anyway to order
the chart, so it remembers the names they give and the rows carry them; a
subject that has ended keeps the last name it was seen with instead of
falling back to the frozen identity. The mock scene checks that the names of
the design still win, which is the path the table uses.

The cases build a real window, so the module skips itself without a display
and belongs under ``xvfb-run``, like the rest of the UI tests.
"""

import unittest

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")

from kleinia_workloads import catalogue, model  # noqa: E402
from kleinia_workloads.backend import BackendError, MockBackend  # noqa: E402
from kleinia_workloads.window import MainWindow  # noqa: E402

from gui.tests.test_ui_smoke import (  # noqa: E402
    CLOCK,
    application,
    have_display,
    run_loop_until,
    set_language,
)

NOW = int(CLOCK * 1_000)
WINDOW = 3_600_000
UNIT = "app-org.kleinia.Workloads-1.scope"
EXECUTOR = "/usr/lib/systemd/systemd-executor"
PROGRAM = "/usr/bin/python3.14"


def _system_state():
    return model.SystemState(
        schema=model.SCHEMA_VERSION,
        dominant=model.Dominant(scenario="build", unit=UNIT, stable_ms=60_000),
        focus=UNIT,
        subjects=1,
        tasks=0,
        sources={"focus": model.SourceStatus(health="ok", detail="")},
        rules=model.RuleStatus(
            loaded=("io.kleinia.core",), rejected=(), builtin_only=True
        ),
    )


def _profile(exe):
    return model.Profile(
        schema=model.SCHEMA_VERSION,
        unit=UNIT,
        identity=model.Identity(
            launch="user-app",
            desktop_id=None,
            desktop_categories=(),
            flatpak_id=None,
            steam_appid=None,
            rpm=None,
            exe=(exe,),
            exe_count=1,
            names=(exe,),
            names_count=1,
            agent_class=None,
        ),
        attention=model.Attention(state="focused", fullscreen=False),
        axes=model.Axes(
            cpu=model.Axis(
                value="interactive", confidence=0.9, source=None, stable_ms=60_000
            ),
            io=model.Axis(
                value="latency", confidence=0.9, source=None, stable_ms=60_000
            ),
            mem=model.Axis(
                value="stable", confidence=0.5, source=None, stable_ms=60_000
            ),
        ),
        devices=model.Devices(gpu=None, audio=None),
        scenario="build",
        stable_ms=60_000,
        evidence=(),
    )


class FirstIdentityBackend(MockBackend):
    """A backend whose history names a program by the executor that ran it.

    The mock's own name tables are empty, as they are for the real backend, so
    every name comes from the identity of the profile or of the history. The
    history subject keeps ``systemd-executor`` as its executable; the profile
    names ``python3.14``, the program that is running now.
    """

    def __init__(self) -> None:
        super().__init__("call", clock=lambda: CLOCK)
        self.live = True

    @property
    def display_names(self):
        return {}

    @property
    def desktop_names(self):
        return {}

    def system_state(self):
        return _system_state()

    def history(self, window_ms: int = WINDOW):
        return model.History(
            schema=model.SCHEMA_VERSION,
            window_ms=window_ms,
            now_ms=NOW,
            truncated=False,
            system=(
                model.SystemSegment(
                    start_ms=NOW - 600_000, end_ms=NOW, scenario="build", unit=UNIT
                ),
            ),
            subjects=(
                model.HistorySubject(
                    unit=UNIT,
                    desktop_id=None,
                    exe=EXECUTOR,
                    live=self.live,
                    segments=(
                        model.HistorySegment(
                            start_ms=NOW - 600_000,
                            end_ms=NOW,
                            scenario="build",
                            focused=True,
                        ),
                    ),
                ),
            ),
        )

    def profile(self, unit: str):
        if unit != UNIT:
            raise BackendError("invalid", f"no subject {unit!r} is tracked")
        return _profile(PROGRAM)


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class OverviewNameTest(unittest.TestCase):
    """What the overview calls the rows of its chart."""

    @classmethod
    def setUpClass(cls):
        cls.app = application()

    def setUp(self):
        set_language("C")

    def make_window(self, backend):
        window = MainWindow(self.app, backend, language="C", open_page="overview")
        self.addCleanup(self.close_window, window)
        window.present()
        page = window.page("overview")
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        self.assertEqual(page.view.state, page.view.CONTENT)
        return page

    def close_window(self, window):
        window.destroy()
        set_language(None)

    def row(self, page):
        chart = page.timeline_widget.timeline
        self.assertIsNotNone(chart)
        rows = [row for row in chart.rows if row.unit == UNIT]
        self.assertEqual(len(rows), 1, chart.rows)
        return rows[0]

    def test_a_row_takes_the_name_of_the_profile_of_now(self):
        page = self.make_window(FirstIdentityBackend())
        page.render(page.fetch())
        self.assertEqual(self.row(page).name, "python3.14")

    def test_a_row_of_an_ended_subject_keeps_its_last_name(self):
        backend = FirstIdentityBackend()
        page = self.make_window(backend)
        page.render(page.fetch())
        self.assertEqual(self.row(page).name, "python3.14")
        backend.live = False
        page.render(page.fetch())
        row = self.row(page)
        self.assertFalse(row.live)
        self.assertEqual(row.name, "python3.14")

    def test_the_mock_scene_keeps_the_names_of_the_design(self):
        page = self.make_window(MockBackend("call", clock=lambda: CLOCK))
        chart = page.timeline_widget.timeline
        self.assertIsNotNone(chart)
        self.assertEqual(chart.rows[0].name, catalogue.system_track_name())
        self.assertEqual(
            [row.name for row in chart.rows[1:]],
            ["Jitsi Meet", "cargo build", "Decibels", "rsync"],
        )


if __name__ == "__main__":
    unittest.main()
