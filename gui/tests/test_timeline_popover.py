#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of where the hover bubble of the chart lands.

The chart of the overview shows a bubble with the moment under the pointer
and the programs running then. It is an arrowless `Gtk.Popover`, which GTK
anchors to a rectangle it points to rather than to the pointer: the north edge
of the visible panel on the south edge of the rectangle for ``BOTTOM``, the
south edge of the panel on the north edge of the rectangle for ``TOP``, and
centred on the rectangle across. The widget therefore computes that rectangle
itself — the bubble hangs below the pointer with its centre on it, flips above
the pointer when the window has no room below, and is shifted until both of
its edges lie inside the window. A rectangle built with keyword arguments
instead of fields is silently all zeroes in PyGObject, which pins the bubble
over the top left corner of the chart; the first case that drives a window
here fails on that.

The arithmetic is tested on its own, without a window, so the wanted place can
be compared exactly. The cases that drive the motion handler of a real chart
in a real window skip themselves without a display and belong under
``xvfb-run``; each of them starts a window of its own, because the popover is
placed afresh when it is shown and a bubble that is already up is only moved
by events GTK delivers from the pointer of the display, which no test drives.
"""

import unittest

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")

from kleinia_workloads.backend import MockBackend  # noqa: E402
from kleinia_workloads.widgets import Timeline  # noqa: E402
from kleinia_workloads.window import MainWindow  # noqa: E402

from gui.tests.test_ui_smoke import (  # noqa: E402
    CLOCK,
    application,
    have_display,
    pump,
    run_loop_until,
    set_language,
)


class PopoverGeometryTest(unittest.TestCase):
    """`Timeline.place` and `Timeline.rectangle`, away from any window.

    A window of 1000 by 700 and a panel of 200 by 100 unless a case says
    otherwise, so that every number below can be checked by hand.
    """

    def test_the_panel_hangs_below_a_pointer_with_room_below(self):
        # Centred on the pointer across (500 - 100 = 400) and 5 pixels under it.
        self.assertEqual(
            Timeline.place(500, 100, 200, 100, 1000, 700), (400, 105, False)
        )

    def test_the_panel_flips_above_a_pointer_with_no_room_below(self):
        # 650 + 5 + 100 + the slack does not fit in 700, so it grows upwards
        # from 5 pixels above the pointer.
        self.assertEqual(
            Timeline.place(500, 650, 200, 100, 1000, 700), (400, 545, True)
        )

    def test_the_panel_is_pushed_inside_the_window_on_both_axes(self):
        # Far right and low enough that the bubble flips above the pointer
        # and then has to stop short of the bottom of the window: 692 is 1000
        # less the panel less the slack, 592 is the same for the height.
        self.assertEqual(
            Timeline.place(980, 699, 300, 100, 1000, 700), (692, 592, True)
        )
        # A pointer near the left edge in the middle of the window keeps the
        # bubble below it and pins its left edge to the window.
        self.assertEqual(
            Timeline.place(50, 100, 300, 100, 1000, 700), (0, 105, False)
        )

    def test_the_bubble_is_kept_inside_the_window_whatever_the_pointer(self):
        for pointer_x, pointer_y in (
            (0, 0),
            (500, 100),
            (980, 100),
            (990, 690),
            (40, 660),
            (300, 350),
        ):
            with self.subTest(pointer=(pointer_x, pointer_y)):
                width, height = 240, 180
                left, top, above = Timeline.place(
                    pointer_x, pointer_y, width, height, 1000, 700
                )
                self.assertGreaterEqual(left, 0)
                self.assertLessEqual(left + width + Timeline.POPOVER_SLACK, 1000)
                self.assertGreaterEqual(top, 0)
                self.assertLessEqual(
                    top + height + Timeline.POPOVER_SLACK, 700
                )
                if above:
                    self.assertLessEqual(top + height, pointer_y)
                else:
                    self.assertGreaterEqual(top, pointer_y)

    def test_the_rectangle_stands_for_the_edge_the_panel_hangs_from(self):
        # Across, its centre is half a pixel right of its origin, so a panel
        # of 200 centred on 500 asks for 499.5 rounded, which is 500.
        below = Timeline.rectangle(400, 105, 200, 100, False)
        self.assertEqual((below.width, below.height), (1, 1))
        self.assertEqual(below.x, 500)
        # North edge on the north of the panel with TOP, north edge on the
        # south of the panel with BOTTOM: one pixel high either way, and the
        # panel touches it.
        self.assertEqual(below.y, 104)
        above = Timeline.rectangle(400, 545, 200, 100, True)
        self.assertEqual((above.x, above.y), (500, 645))

    def test_the_rectangle_rounds_the_half_pixel_away_even(self):
        # 100.5 + 107.5 - 0.5 is exactly 207.5, and round() breaks the tie to
        # the even number.
        self.assertEqual(Timeline.rectangle(100.5, 0, 215, 0, False).x, 208)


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
        """The bounds of the visible panel in the window, which has to be up."""
        popover = self.chart._popover
        self.assertIsNotNone(popover, "hovering did not build a bubble")
        self.assertTrue(popover.get_visible(), "hovering did not show a bubble")
        # The panel is the content widget of the popover, which is what GTK
        # anchors to the rectangle; the popover node around it adds a pixel of
        # shadow per side.
        panel = popover.get_child().get_parent()
        found, bounds = panel.compute_bounds(self.window)
        self.assertTrue(found, "the panel is not laid out in the window")
        return bounds

    def test_the_bubble_hangs_below_the_pointer_centred_on_it(self):
        self.open_overview()
        pointer_x, pointer_y = self.hover(300, 40)
        bounds = self.bubble()
        centre = bounds.get_x() + bounds.get_width() / 2
        # Both differences come from the X11 backend and are zero on Wayland,
        # which is what the product runs on: the layout asks for the panel to
        # be centred on the pointer and 5 pixels below it, and Xvfb puts the
        # very same panel four pixels to the right and five pixels lower than
        # that, so the centre lands 3 to 6 pixels right of the pointer and the
        # top 5 to 10 pixels below it. A bubble glued to the top left corner,
        # as a keyword-built rectangle would leave it, is outside both.
        self.assertGreaterEqual(centre - pointer_x, 3)
        self.assertLessEqual(centre - pointer_x, 6)
        self.assertGreaterEqual(bounds.get_y() - pointer_y, 5)
        self.assertLessEqual(bounds.get_y() - pointer_y, 10)

    def test_the_bubble_follows_the_pointer_across(self):
        self.open_overview()
        first = self.hover(300, 40)
        near = self.bubble()
        self.open_overview()
        second = self.hover(400, 40)
        far = self.bubble()
        # The panel is anchored to the rectangle, so moving the pointer 100
        # pixels right moves the panel 100 pixels right, whatever the offset
        # of the backend is.
        self.assertAlmostEqual(second[0] - first[0], 100)
        self.assertAlmostEqual(
            far.get_x() + far.get_width() / 2
            - (near.get_x() + near.get_width() / 2),
            100,
            delta=1,
        )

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
        # Above the pointer rather than over it: the panel ends 5 pixels above it
        # as the layout asks, less the few pixels X11 shifts it down by.
        self.assertLess(bounds.get_y() + bounds.get_height(), pointer_y)

    def test_the_panel_stays_inside_the_window_across(self):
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
