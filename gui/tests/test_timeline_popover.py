#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of where the hover bubble of the chart lands.

The chart of the overview shows a bubble with the moment under the pointer
and the programs running then. It is an arrowless `Gtk.Popover`, which GTK
places against the rectangle it points to rather than against the pointer, so
the widget computes that rectangle itself: the bubble hangs below the pointer
with its centre on it, flips above the pointer when the window has no room
below, and is shifted until both of its edges lie inside the window. A
rectangle built with keyword arguments instead of fields is silently all
zeroes in PyGObject, which pins the bubble over the label column of the chart
and out of the window; the first case here fails on that.

The cases drive the motion handler of a real chart in a real window, so the
module skips itself without a display and belongs under ``xvfb-run``. Each
case starts a window of its own, because the popover is placed afresh when it
is shown and a bubble that is already up is only moved by events GTK delivers
from the pointer of the display, which no test drives.
"""

import unittest

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")

from kleinia_workloads.backend import MockBackend  # noqa: E402
from kleinia_workloads.window import MainWindow  # noqa: E402

from gui.tests.test_ui_smoke import (  # noqa: E402
    CLOCK,
    application,
    have_display,
    pump,
    run_loop_until,
    set_language,
)

# The bubble is expected within this many pixels of the pointer across, and
# within this many pixels of the place it should sit above or below it.
ACROSS = 4
ALONG = 2


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class TimelinePopoverTest(unittest.TestCase):
    """Where the hover bubble of the overview chart sits."""

    @classmethod
    def setUpClass(cls):
        cls.app = application()

    def setUp(self):
        set_language("C")

    def open_overview(self):
        window = MainWindow(
            self.app,
            MockBackend("call", clock=lambda: CLOCK),
            language="C",
            open_page="overview",
        )
        self.addCleanup(self.close_window, window)
        window.present()
        page = window.page("overview")
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        self.assertEqual(page.view.state, page.view.CONTENT)
        # Let the pointer of the display, which Xvfb leaves in the middle of
        # the screen and so over the chart, be reported before the cases drive
        # the chart themselves.
        pump(0.6)
        self.window = window
        self.chart = page.timeline_widget
        self.assertIsNotNone(self.chart.timeline)

    def close_window(self, window):
        window.destroy()
        set_language(None)

    def hover(self, x, y):
        """Hover the chart at ``(x, y)`` of the widget; the pointer in the window."""
        self.chart._on_motion(None, x, y)
        pump(0.3)
        found, bounds = self.chart.compute_bounds(self.window)
        self.assertTrue(found, "the chart is not laid out in the window")
        return bounds.get_x() + x, bounds.get_y() + y

    def bubble(self):
        """The bounds of the bubble in the window, which has to be up."""
        popover = self.chart._popover
        self.assertIsNotNone(popover, "hovering did not build a bubble")
        self.assertTrue(popover.get_visible(), "hovering did not show a bubble")
        found, bounds = popover.compute_bounds(self.window)
        self.assertTrue(found, "the bubble is not laid out in the window")
        return bounds

    def test_the_bubble_hangs_below_the_pointer_centred_on_it(self):
        self.open_overview()
        pointer_x, pointer_y = self.hover(300, 40)
        bounds = self.bubble()
        self.assertLessEqual(
            abs(bounds.get_x() + bounds.get_width() / 2 - pointer_x), ACROSS
        )
        self.assertLessEqual(abs(bounds.get_y() - (pointer_y + 5)), ALONG)

    def test_the_bubble_flips_above_a_pointer_with_no_room_below(self):
        # The right of the chart runs all the programs of the mock scene at
        # once, so its bubble is tall enough that a window of 1000 by 700 has
        # no room for it below a pointer near the bottom of the chart.
        self.open_overview()
        pointer_x, pointer_y = self.hover(700, 200)
        bounds = self.bubble()
        self.assertGreaterEqual(bounds.get_x(), 0)
        self.assertLessEqual(
            bounds.get_x() + bounds.get_width(), self.window.get_width()
        )
        self.assertGreaterEqual(bounds.get_y(), 0)
        self.assertLessEqual(
            bounds.get_y() + bounds.get_height(), self.window.get_height()
        )
        self.assertLessEqual(
            abs(bounds.get_y() + bounds.get_height() - (pointer_y - 5)), ALONG
        )

    def test_the_bubble_stays_inside_the_window_across(self):
        self.open_overview()
        for x in (660, 140):
            with self.subTest(x=x):
                self.hover(x, 40)
                bounds = self.bubble()
                self.assertGreaterEqual(bounds.get_x(), 0)
                self.assertLessEqual(
                    bounds.get_x() + bounds.get_width(), self.window.get_width()
                )

    def test_the_label_column_has_no_bubble(self):
        self.open_overview()
        self.chart._on_motion(None, 60, 40)
        pump(0.3)
        popover = self.chart._popover
        if popover is not None:
            self.assertFalse(popover.get_visible())


if __name__ == "__main__":
    unittest.main()
