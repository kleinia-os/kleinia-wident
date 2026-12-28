#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests that the window refreshes every page whose data a change left behind.

A change reported by the service makes every page stale, but only the page on
top of the stack fetches at that moment. The other pages keep their mark, so a
page that was away while the service changed still fetches the moment it comes
back on top: the overview reads the history again, the loads page its
subjects, and the detail page the profile of its program. The counters below
wrap the backend methods the pages call, so a refresh is visible as a call and
a page that stays stale shows up as no call at all.

The windows are real, so the module skips itself without a display and belongs
under ``xvfb-run``, like the rest of the UI tests.
"""

import unittest

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")

from kleinia_workloads.backend import MockBackend  # noqa: E402
from kleinia_workloads.pages.detail import DetailPage  # noqa: E402
from kleinia_workloads.window import MainWindow  # noqa: E402

from gui.tests.test_ui_smoke import (  # noqa: E402
    CLOCK,
    application,
    have_display,
    pump,
    run_loop_until,
    set_language,
)


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class RefreshTest(unittest.TestCase):
    """What the pages fetch when they come back on top of the stack."""

    @classmethod
    def setUpClass(cls):
        cls.app = application()

    def make_window(self, open_page="overview"):
        set_language("C")
        backend = MockBackend("call", clock=lambda: CLOCK)
        window = MainWindow(self.app, backend, language="C", open_page=open_page)
        self.addCleanup(self.close_window, window)
        window.present()
        return window

    def close_window(self, window):
        window.destroy()
        pump(0.05)

    def watch(self, backend, name):
        """Count the calls of ``backend.<name>`` from now on, without hiding it."""
        calls = []
        original = getattr(backend, name)

        def counted(*args, **kwargs):
            calls.append((args, kwargs))
            return original(*args, **kwargs)

        setattr(backend, name, counted)
        return calls

    def test_the_overview_fetches_again_when_it_comes_back_on_top(self):
        window = self.make_window()
        overview = window.page("overview")
        loads = window.page("loads")
        run_loop_until(lambda: overview.view.state == overview.view.CONTENT)

        history = self.watch(window.backend, "history")
        fetches = self.watch(window.backend, "subjects")

        window.show_page(1)
        run_loop_until(lambda: loads.view.state == loads.view.CONTENT)
        self.assertEqual(history, [], "the loads page reads no history")

        # A change arrives while the loads page is on top: it refreshes, the
        # overview behind it only keeps its mark.
        before = len(fetches)
        window.backend.emit("changed", "system", None)
        run_loop_until(lambda: len(fetches) > before)
        self.assertGreater(len(fetches), before, "the loads page refreshed")
        self.assertEqual(history, [], "the change refreshed the loads page only")

        window.show_page(0)
        run_loop_until(lambda: len(history) > 0, 1.0)
        self.assertGreater(
            len(history), 0, "the overview fetched again as it came back"
        )

    def test_the_detail_page_refreshes_on_top_and_after_coming_back(self):
        window = self.make_window()
        overview = window.page("overview")
        run_loop_until(lambda: overview.view.state == overview.view.CONTENT)

        profiles = self.watch(window.backend, "profile")
        window.open_detail("app-org.jitsi.JitsiMeet.scope")
        detail = window.navigation.get_visible_page()
        self.assertIsInstance(detail, DetailPage)
        run_loop_until(lambda: detail.view.state == detail.view.CONTENT)
        self.assertTrue(profiles, "opening the page fetched its profile")

        before = len(profiles)
        window.backend.emit("changed", "system", None)
        run_loop_until(lambda: len(profiles) > before, 1.0)
        self.assertGreater(
            len(profiles), before, "the detail page on top fetched again"
        )

        window.navigation.pop()
        run_loop_until(lambda: window.detail_page is None, 2.0)
        self.assertIsNone(window.detail_page, "the page left the stack")
        before = len(profiles)
        window.open_detail("app-org.jitsi.JitsiMeet.scope")
        again = window.navigation.get_visible_page()
        self.assertIsInstance(again, DetailPage)
        run_loop_until(lambda: again.view.state == again.view.CONTENT)
        self.assertGreater(
            len(profiles), before, "the detail page fetched as it was opened again"
        )


if __name__ == "__main__":
    unittest.main()
