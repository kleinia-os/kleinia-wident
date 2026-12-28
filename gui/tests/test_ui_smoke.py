#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Interface smoke tests of the Workloads window against the mock backend.

Every mock scenario is built into a real window: the test drives the main
loop by hand, waits for the worker threads and asserts what the user would
see — the connection banner, the state of the data view, the sentence at the
top of the overview, the sidebar and its badges, the chart, and that no view
offers more than one suggested action. The suite runs twice, once in English
and once in Chinese, by setting ``LANG`` and rebuilding the translation, the
way the launcher's ``--locale`` does.

The screenshot test starts the launcher as a child process and checks the
PNG it writes; both need a display, so the whole module skips itself when
``DISPLAY`` and ``WAYLAND_DISPLAY`` are both unset. Run it under ``xvfb-run``.
"""

import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gio", "2.0")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk

from kleinia_workloads import i18n
from kleinia_workloads.app import WorkloadsApp
from kleinia_workloads.backend import BackendError, MockBackend
from kleinia_workloads.pages import loads as loads_page
from kleinia_workloads.pages.detail import DetailPage
from kleinia_workloads.pages.rules import RulesPage
from kleinia_workloads.window import MainWindow

HERE = os.path.dirname(os.path.abspath(__file__))
GUI = os.path.dirname(HERE)
ROOT = os.path.dirname(GUI)
SRC = os.path.join(GUI, "src")
LAUNCHER = os.path.join(GUI, "kleinia-workloads")
LOCALE_DIR = os.path.join(ROOT, "build-out", "locale")

CLOCK = 1_766_931_600.0
NOW = int(CLOCK * 1_000)

LANGUAGES = ("C", "zh_CN")

# What each scenario has to show on the overview page, per language.
EXPECTED = {
    "call": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": False,
        "headline": ("You are on a video call", "你正在视频通话"),
    },
    "game": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": False,
        "headline": ("You are playing a game", "你正在玩游戏"),
    },
    "build": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": False,
        "headline": ("You are compiling code", "你正在编译代码"),
    },
    "none": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": False,
        "headline": ("No particular workload", "没有特定场景"),
    },
    "no-focus": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": True,
        "headline": ("Can't tell which app you are using", "不知道你正在用哪个应用"),
    },
    "rule-error": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": False,
        "headline": ("You are on a video call", "你正在视频通话"),
    },
    "empty": {
        "connection": "connected",
        "view": "empty",
        "connection_banner": None,
        "focus_banner": False,
        "headline": None,
    },
    "down": {
        "connection": "disconnected",
        "view": "unavailable",
        "connection_banner": ("Disconnected", "已断开"),
        "focus_banner": False,
        "headline": None,
    },
}


def have_display():
    return bool(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"))


def pump(seconds=0.0):
    """Iterate the default main context for ``seconds``."""
    context = GLib.MainContext.default()
    deadline = time.monotonic() + seconds
    while True:
        while context.pending():
            context.iteration(False)
        if time.monotonic() >= deadline:
            return


def run_loop_until(predicate, timeout=15.0):
    """Iterate the main context until ``predicate()`` is true or time is up."""
    context = GLib.MainContext.default()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        if predicate():
            return True
        time.sleep(0.005)
    return predicate()


def walk(widget):
    """Every descendant of ``widget``, depth first."""
    child = widget.get_first_child()
    while child is not None:
        yield child
        yield from walk(child)
        child = child.get_next_sibling()


def centre_of(window, widget):
    """The point in the coordinates of ``window`` at the centre of ``widget``."""
    found, bounds = widget.compute_bounds(window)
    if not found:
        raise AssertionError("%r is not laid out inside the window" % (widget,))
    return (
        bounds.get_x() + bounds.get_width() / 2,
        bounds.get_y() + bounds.get_height() / 2,
    )


def picked_at(window, widget):
    """What the pointer reaches at the centre of ``widget``, as GTK picks it."""
    x, y = centre_of(window, widget)
    return window.pick(x, y, Gtk.PickFlags.DEFAULT)


def reaches(picked, target):
    """Whether ``picked`` is ``target`` itself or one of its descendants."""
    while picked is not None:
        if picked is target:
            return True
        picked = picked.get_parent()
    return False


def suggested_buttons(root):
    """The mapped buttons of ``root`` that carry the suggested-action class."""
    return [
        widget
        for widget in walk(root)
        if isinstance(widget, Gtk.Button)
        and widget.get_visible()
        and widget.get_mapped()
        and widget.has_css_class("suggested-action")
    ]


def labels_in(widget):
    """The text of every label below ``widget``, in tree order."""
    return [
        item.get_label() for item in walk(widget) if isinstance(item, Gtk.Label)
    ]


def adw_rows(box):
    """The `Adw.ActionRow` children of a `Gtk.ListBox`."""
    return [row for row in walk(box) if isinstance(row, Adw.ActionRow)]


def png_size(path):
    """The width and height of a PNG file, read from its header."""
    with open(path, "rb") as handle:
        header = handle.read(24)
    if header[:8] != b"\x89PNG\r\n\x1a\n" or header[12:16] != b"IHDR":
        raise AssertionError("%s is not a PNG file" % path)
    return struct.unpack(">II", header[16:24])


def set_language(language):
    """Switch the process to ``language`` the way ``--locale`` does."""
    if language == "zh_CN":
        os.environ["LANG"] = "zh_CN.UTF-8"
    else:
        os.environ["LANG"] = "C.UTF-8"
    os.environ.pop("LANGUAGE", None)
    i18n.set_language(language if language != "C" else None)


_APPLICATION = None


def application():
    """The one application object every window of the tests is built with."""
    global _APPLICATION
    if _APPLICATION is not None:
        return _APPLICATION
    Gtk.init()
    result = subprocess.run(
        ["bash", os.path.join(GUI, "locale", "po.sh"), "compile"],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if result.returncode != 0:
        raise AssertionError("po.sh compile failed:\n%s" % result.stderr)
    os.environ["KLEINIA_WORKLOADS_LOCALEDIR"] = LOCALE_DIR
    Adw.StyleManager.get_default().set_color_scheme(Adw.ColorScheme.FORCE_LIGHT)
    _APPLICATION = WorkloadsApp()
    _APPLICATION.register(None)
    return _APPLICATION


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class WindowTest(unittest.TestCase):
    """The window of every mock scenario, in both languages."""

    @classmethod
    def setUpClass(cls):
        cls.app = application()

    def make_window(
        self,
        scenario,
        language="C",
        open_page="overview",
        delay_s=0.0,
        present=True,
        width=1000,
    ):
        set_language(language)
        backend = MockBackend(scenario, clock=lambda: CLOCK, delay_s=delay_s)
        window = MainWindow(self.app, backend, language=language, open_page=open_page)
        self.addCleanup(self.close_window, window)
        if width != 1000:
            window.set_default_size(width, 700)
        if present:
            window.present()
        return window

    def close_window(self, window):
        window.destroy()
        pump(0.05)

    def overview(self, window):
        return window.page("overview")

    # -- the scenarios -----------------------------------------------------

    def test_every_scenario_shows_its_state(self):
        for language in LANGUAGES:
            index = 0 if language == "C" else 1
            for scenario, expected in EXPECTED.items():
                with self.subTest(scenario=scenario, language=language):
                    window = self.make_window(scenario, language)
                    page = self.overview(window)
                    state = expected["view"]
                    run_loop_until(
                        lambda page=page, state=state: page.view.state == state
                    )
                    self.assertEqual(page.view.state, state)
                    self.assertEqual(window.connection, expected["connection"])
                    banner = expected["connection_banner"]
                    self.assertEqual(page.banner.revealed, banner is not None)
                    if banner is not None:
                        self.assertEqual(page.banner.title, banner[index])
                    self.assertEqual(
                        page.focus_banner.get_revealed(), expected["focus_banner"]
                    )
                    if expected["headline"] is not None:
                        self.assertEqual(
                            page.headline.get_label(), expected["headline"][index]
                        )
                    self.assertLessEqual(len(suggested_buttons(window)), 1)

    def test_sidebar_has_the_four_pages(self):
        titles = {
            "C": ["Overview", "Loads", "Scenes", "Rules"],
            "zh_CN": ["概览", "负载", "场景", "规则"],
        }
        for language in LANGUAGES:
            with self.subTest(language=language):
                window = self.make_window("call", language)
                run_loop_until(lambda: window.connection == "connected")
                self.assertEqual(len(window.sidebar_items), 4)
                self.assertEqual(
                    [item.get_title() for item in window.sidebar_items],
                    titles[language],
                )
                self.assertEqual(window.sidebar.get_selected(), 0)
                self.assertEqual(
                    window.navigation.get_visible_page(),
                    window.pages[0].get_ancestor(Adw.NavigationPage),
                )

    def test_pages_switch_and_show_their_data(self):
        window = self.make_window("call")
        for index in (1, 2, 3):
            window.show_page(index)
            page = window.pages[index]
            run_loop_until(lambda page=page: page.view.state == page.view.CONTENT)
            self.assertEqual(window.sidebar.get_selected(), index)
            self.assertEqual(
                page.view.state, page.view.CONTENT, "page %s shows data" % page.name
            )
            window.show_page(0)
            run_loop_until(
                lambda: self.overview(window).view.state == self.overview(window).view.CONTENT
            )

    def test_call_scenario_fills_the_overview(self):
        window = self.make_window("call")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        self.assertEqual(page.view.state, page.view.CONTENT)
        self.assertFalse(page.banner.revealed)
        self.assertEqual(window.badge_text("loads"), "6")
        self.assertIsNone(window.badge_text("rules"))
        self.assertEqual(
            page.timeline_widget.get_accessible_role(), Gtk.AccessibleRole.IMG
        )
        self.assertTrue(page.timeline_widget.label)
        self.assertIn("Past hour:", page.timeline_widget.label)
        chart = page.timeline_widget.timeline
        self.assertIsNotNone(chart)
        self.assertIsNone(chart.rows[0].unit)
        self.assertEqual(
            [row.name for row in chart.rows[1:]],
            ["Jitsi Meet", "cargo build", "Decibels", "rsync"],
        )
        self.assertEqual(page.need_strip.cpu.value_label.get_label(), "Interactive")
        self.assertEqual(page.need_strip.disk.value_label.get_label(), "Low latency")
        self.assertEqual(page.evidence_button.get_label(), "Evidence")

    def test_the_running_segment_of_the_chart_follows_the_clock(self):
        clock = [CLOCK]
        backend = MockBackend("call", clock=lambda: clock[0])
        window = MainWindow(self.app, backend, language="C", open_page="overview")
        self.addCleanup(self.close_window, window)
        window.present()
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        first = self.jitsi_end(page)
        self.assertGreaterEqual(first, NOW)
        clock[0] = CLOCK + 60.0
        monotonic = time.monotonic
        with mock.patch.object(time, "monotonic", lambda: monotonic() + 60.0):
            before = page.now_ms()
            page.tick()
            after = page.now_ms()
        later = self.jitsi_end(page)
        self.assertGreaterEqual(later, before)
        self.assertLessEqual(later, after)
        self.assertGreater(later - first, 59_000)
        self.assertGreaterEqual(later, NOW + 60_000)

    def jitsi_end(self, page):
        """The end of the last segment of the Jitsi Meet row, in ms."""
        chart = page.timeline_widget.timeline
        row = next(row for row in chart.rows if row.name == "Jitsi Meet")
        return row.segments[-1].end_ms

    def test_rule_error_badges_the_rules_page(self):
        window = self.make_window("rule-error")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        run_loop_until(lambda: window.badge_text("rules") is not None)
        self.assertEqual(window.badge_text("rules"), "1")

    def test_empty_scenario_shows_the_empty_state(self):
        window = self.make_window("empty")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.EMPTY)
        self.assertEqual(page.view.state, page.view.EMPTY)
        self.assertEqual(page.view.empty_page.get_title(), "Nothing is running yet")
        self.assertEqual(window.badge_text("loads"), None)

    def test_down_scenario_starts_the_service(self):
        window = self.make_window("down")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.UNAVAILABLE)
        self.assertEqual(window.connection, "disconnected")
        self.assertTrue(page.banner.revealed)
        self.assertEqual(page.banner.title, "Disconnected")
        status_page = page.view.unavailable_page
        self.assertEqual(status_page.get_title(), "Workload identification is not running")
        button = status_page.get_child()
        self.assertEqual(button.get_label(), "Start Service")
        pump(0.5)
        self.assertTrue(
            reaches(picked_at(window, button), button),
            "the pointer reaches the Start Service button",
        )
        button.emit("clicked")
        run_loop_until(lambda: window.connection == "connected")
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        self.assertEqual(window.connection, "connected")
        self.assertEqual(page.view.state, page.view.CONTENT)
        self.assertFalse(page.banner.revealed)

    # -- what the pointer reaches after a change of state ------------------

    def test_the_start_button_is_hit_after_content_gives_way(self):
        # The view had shown the overview and the layer of the content is the
        # one underneath the one of the unavailable page, or the other way
        # round, depending on how many times the view has switched; the layer
        # that has faded out must not take the click of the layer on top.
        window = self.make_window("call")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        window.backend.emit(
            "connection-changed", "disconnected", "the service has stopped"
        )
        run_loop_until(lambda: page.view.state == page.view.UNAVAILABLE)
        pump(0.5)
        self.assertEqual(page.view.state, page.view.UNAVAILABLE)
        button = page.view.unavailable_page.get_child()
        self.assertEqual(button.get_label(), "Start Service")
        self.assertTrue(
            reaches(picked_at(window, button), button),
            "the pointer reaches the Start Service button",
        )

    def test_the_retry_button_is_hit_after_content_gives_way(self):
        window = self.make_window("call")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        page.view.set_error(
            "Can't read the workload list",
            "The service reported an error.",
            page.refresh,
        )
        page.view.set_state(page.view.ERROR)
        pump(0.5)
        self.assertEqual(page.view.state, page.view.ERROR)
        retry = page.view.error_page.get_child()
        self.assertEqual(retry.get_label(), "Retry")
        self.assertTrue(
            reaches(picked_at(window, retry), retry),
            "the pointer reaches the Retry button",
        )

    def test_the_content_is_hit_after_the_unavailable_page_gives_way(self):
        window = self.make_window("down")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.UNAVAILABLE)
        pump(0.5)
        page.view.unavailable_page.get_child().emit("clicked")
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        pump(0.5)
        self.assertEqual(page.view.state, page.view.CONTENT)
        evidence = page.evidence_button
        self.assertEqual(evidence.get_label(), "Evidence")
        self.assertTrue(
            reaches(picked_at(window, evidence), evidence),
            "the pointer reaches the Evidence button of the overview",
        )

    def test_slow_scenario_shows_the_spinner_after_three_hundred_ms(self):
        window = self.make_window("slow", present=False)
        page = self.overview(window)
        self.assertEqual(page.view.state, page.view.LOADING)
        self.assertFalse(page.view.spinner_visible)
        window.present()
        run_loop_until(lambda: page.view.spinner_visible, 2.0)
        self.assertTrue(page.view.spinner_visible)
        run_loop_until(lambda: page.view.state == page.view.CONTENT, 20.0)
        self.assertEqual(page.view.state, page.view.CONTENT)
        self.assertFalse(page.view.spinner_visible)

    def test_actions_and_about_dialog(self):
        window = self.make_window("call")
        self.assertIsNotNone(window.action_group.lookup_action("copy-command-line"))
        self.assertIsNotNone(window.action_group.lookup_action("about"))
        dialog = window.build_about_dialog()
        self.assertEqual(dialog.get_application_name(), "Kleinia Workloads")
        self.assertEqual(dialog.get_version(), "0.1.0")
        window.action_group.lookup_action("copy-command-line").activate(None)
        pump(0.05)

    def test_detail_page_pushes_and_pops(self):
        window = self.make_window("call")
        page = self.overview(window)
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        window.open_detail("app-org.jitsi.JitsiMeet.scope")
        pump(0.1)
        detail = window.navigation.get_visible_page()
        self.assertIsInstance(detail, Adw.NavigationPage)
        run_loop_until(lambda: detail.get_title() == "Jitsi Meet")
        self.assertEqual(detail.get_title(), "Jitsi Meet")
        window.navigation.pop()
        pump(0.1)
        self.assertIs(window.navigation.get_visible_page(), page.get_ancestor(Adw.NavigationPage))

    def test_no_view_offers_more_than_one_suggested_action(self):
        for language in LANGUAGES:
            for scenario in ("call", "empty", "down"):
                with self.subTest(scenario=scenario, language=language):
                    window = self.make_window(scenario, language)
                    page = self.overview(window)
                    run_loop_until(lambda: window.connection != "connecting")
                    pump(0.1)
                    self.assertLessEqual(len(suggested_buttons(window)), 1)
                    self.assertLessEqual(len(suggested_buttons(page)), 1)


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class PagesTest(unittest.TestCase):
    """The loads, detail, scenes and rules pages against the mock backend."""

    @classmethod
    def setUpClass(cls):
        cls.app = application()

    make_window = WindowTest.make_window
    close_window = WindowTest.close_window

    def loads(self, window):
        return window.page("loads")

    def open_page(self, scenario, name, language="C", width=1000):
        window = self.make_window(scenario, language, open_page=name, width=width)
        page = window.page(name)
        run_loop_until(lambda page=page: page.view.state == page.view.CONTENT)
        return window, page

    # -- the loads page ----------------------------------------------------

    def test_loads_table_lists_the_programs_by_attention(self):
        window, page = self.open_page("call", "loads")
        self.assertEqual(page.view.state, page.view.CONTENT)
        self.assertEqual(page.headline.get_label(), "6 programs are running")
        self.assertEqual(page.model.get_n_items(), 6)
        self.assertEqual(
            page.model.sections,
            (("In use", 1), ("Window visible", 2), ("Background", 3)),
        )
        self.assertEqual(
            [page.model.get_item(i).name for i in range(3)],
            ["Jitsi Meet", "cargo build", "Files"],
        )
        self.assertEqual(
            [column.get_title() for column in page.table.get_columns()],
            ["Program", "Scene", "CPU", "Disk", "Memory", ""],
        )

    def test_a_single_program_is_named_in_the_singular(self):
        window, page = self.open_page("call", "loads")
        one = window.backend.subjects()[:1]
        window.backend.subjects = lambda: list(one)
        page.refresh()
        run_loop_until(lambda: page.headline.get_label() == "1 program is running")
        self.assertEqual(page.headline.get_label(), "1 program is running")
        self.assertEqual(page.model.get_n_items(), 1)

    def test_a_row_opens_the_detail_page(self):
        window, page = self.open_page("call", "loads")
        page.table.emit("activate", 0)
        pump(0.1)
        detail = window.navigation.get_visible_page()
        self.assertIsInstance(detail, DetailPage)
        self.assertEqual(detail.unit, "app-org.jitsi.JitsiMeet.scope")
        run_loop_until(lambda: detail.get_title() == "Jitsi Meet")
        self.assertEqual(detail.get_title(), "Jitsi Meet")

    def test_the_search_filters_the_table(self):
        window, page = self.open_page("call", "loads")
        page.search_entry.set_text("cargo")
        page.search_entry.emit("search-changed")
        self.assertEqual(page.model.get_n_items(), 1)
        self.assertEqual(page.model.sections, (("Window visible", 1),))
        page.search_entry.set_text("")
        page.search_entry.emit("search-changed")
        self.assertEqual(page.model.get_n_items(), 6)

    def test_the_memory_column_is_hidden_on_a_narrow_page(self):
        window, page = self.open_page("call", "loads", width=640)
        window.split.set_show_content(True)
        pump(0.3)
        page.tick()
        run_loop_until(lambda: page.table.get_width() > 0)
        self.assertLess(page.table.get_width(), 620)
        self.assertFalse(page.memory_column.get_visible())
        window.destroy()
        pump(0.05)
        window, page = self.open_page("call", "loads")
        run_loop_until(lambda: page.table.get_width() > 0)
        self.assertGreaterEqual(page.table.get_width(), 620)
        self.assertTrue(page.memory_column.get_visible())

    # -- the width of the table --------------------------------------------

    def visible_widths(self, page):
        """The fixed widths of the columns the table shows, in order."""
        return [
            column.get_fixed_width()
            for column in page.table.get_columns()
            if column.get_visible()
        ]

    def state_of_widths(self, window, page):
        """What the widths of the window, the body and the columns are."""
        return (
            window.get_surface().get_width() if window.get_surface() else 0,
            page.body.get_width(),
            page.table.get_width(),
            tuple(self.visible_widths(page)),
        )

    def settle(self, window, page):
        """Pump the loop until the widths have stood still for five samples.

        A resize that crosses the breakpoint of the sidebar animates the
        sidebar away, and the widths of the page wander while it does; the
        last state is the one the user sees.
        """
        stable = 0
        last = self.state_of_widths(window, page)
        for _ in range(100):
            pump(0.04)
            now = self.state_of_widths(window, page)
            stable = stable + 1 if now == last else 0
            last = now
            if stable >= 5:
                break
        return last

    def test_the_table_takes_the_width_of_the_page_and_nothing_more(self):
        window, page = self.open_page("call", "loads")
        surface, body, table, widths = self.settle(window, page)
        # The window keeps the width it was asked for. An Adw.Window draws
        # its shadow outside the widget, so the surface is the 1000 the
        # default size names; a table that asked for more room than the
        # window has would have pushed the surface wider than that.
        self.assertEqual(surface, 1000)
        self.assertEqual(table, body)
        self.assertEqual(sum(widths), table)
        # The table measures itself as one constant: the floor of the card,
        # not the widths its columns happen to have. That is what keeps the
        # window from asking for the room its columns were just given.
        minimum, natural, _, _ = page.table.measure(Gtk.Orientation.HORIZONTAL, -1)
        self.assertEqual(minimum, loads_page.MINIMUM_TABLE_WIDTH)
        self.assertEqual(natural, loads_page.MINIMUM_TABLE_WIDTH)
        self.assertEqual(window.measure(Gtk.Orientation.HORIZONTAL, -1)[0], 640)

    def test_the_columns_follow_a_window_that_grows_and_shrinks(self):
        window, page = self.open_page("call", "loads")
        self.settle(window, page)
        for size in ((1200, 800), (680, 700)):
            with self.subTest(size=size):
                window.set_default_size(*size)
                surface, body, table, widths = self.settle(window, page)
                self.assertEqual(surface, size[0])
                self.assertEqual(table, body)
                self.assertEqual(sum(widths), table)
                self.assertEqual(
                    page.memory_column.get_visible(),
                    window.get_width() > loads_page.NARROW_WIDTH,
                )
                self.assertEqual(len(widths), 6 if window.get_width() > 720 else 5)

    def test_a_running_window_complains_about_nothing(self):
        # The window of the defect: the default 1000 by 700, with the loads
        # page open. The table used to ask for two pixels more than the
        # window had and the window said so, over and over.
        environment = dict(os.environ)
        environment["KLEINIA_WORKLOADS_LOCALEDIR"] = LOCALE_DIR
        environment["GDK_BACKEND"] = "x11"
        environment["PYTHONPATH"] = SRC
        environment.pop("LANGUAGE", None)
        process = subprocess.Popen(
            [sys.executable, "-m", "kleinia_workloads", "--mock", "call", "--open", "loads"],
            cwd=ROOT,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            time.sleep(5)
        finally:
            process.terminate()
        _, stderr = process.communicate(timeout=30)
        self.assertNotIn("exceeds", stderr)
        self.assertNotIn("Trying to measure", stderr)

    def test_the_table_speaks_chinese(self):
        window, page = self.open_page("call", "loads", language="zh_CN")
        self.assertEqual(
            [column.get_title() for column in page.table.get_columns()],
            ["程序", "场景", "CPU", "磁盘", "内存", ""],
        )
        self.assertEqual(
            page.model.sections,
            (("正在使用", 1), ("窗口可见", 2), ("后台", 3)),
        )
        self.assertEqual(page.headline.get_label(), "6 个程序正在运行")

    # -- the detail page ---------------------------------------------------

    def test_the_detail_page_shows_evidence_devices_and_identity(self):
        window = self.make_window("call")
        window.open_detail("app-org.jitsi.JitsiMeet.scope")
        detail = window.navigation.get_visible_page()
        self.assertIsInstance(detail, DetailPage)
        run_loop_until(lambda: detail.view.state == detail.view.CONTENT)
        self.assertEqual(detail.view.state, detail.view.CONTENT)
        self.assertEqual(detail.headline.get_label(), "Video call")
        self.assertEqual(
            detail.subtitle.get_label(),
            "You are using it, and this has held for 13 min",
        )
        self.assertEqual(detail.need_strip.cpu.value_label.get_label(), "Interactive")
        rows = adw_rows(detail.evidence_list)
        self.assertGreaterEqual(len(rows), 1)
        self.assertEqual(rows[0].get_title(), "A call app that is capturing audio")
        self.assertIn(
            "Decided Scene, CPU, Disk · io.kleinia.core/video-call",
            rows[0].get_subtitle(),
        )
        self.assertTrue(
            any(
                isinstance(widget, Gtk.LevelBar) for widget in walk(rows[0])
            )
        )
        devices = [row.get_title() for row in adw_rows(detail.devices_list)]
        self.assertEqual(devices, ["Microphone", "Sound playback", "Graphics"])
        values = [text for text in labels_in(detail.devices_list) if text]
        self.assertEqual(
            values,
            [
                "Microphone",
                "Active",
                "Sound playback",
                "Active",
                "Graphics",
                "Active",
            ],
        )
        identity = labels_in(detail.identity_list)
        self.assertEqual(
            identity,
            [
                "System unit",
                "app-org.jitsi.JitsiMeet.scope",
                "App ID",
                "org.jitsi.JitsiMeet",
                "Program",
                "jitsi-meet",
            ],
        )

    def test_the_detail_page_of_a_vanished_program_shows_an_error(self):
        window = self.make_window("call")
        window.open_detail("app-gone.scope")
        detail = window.navigation.get_visible_page()
        run_loop_until(lambda: detail.view.state == detail.view.ERROR)
        self.assertEqual(detail.view.state, detail.view.ERROR)
        self.assertEqual(
            detail.view.error_page.get_title(), "This program is no longer running"
        )

    # -- the scenes page ---------------------------------------------------

    def test_the_scenes_page_shows_the_cards_of_the_call_scene(self):
        window, page = self.open_page("call", "scenes")
        self.assertEqual(page.headline.get_label(), "Recognizes 9 scenes")
        self.assertEqual(len(page.cards), 9)
        ongoing = [card.code for card in page.cards if card.ongoing]
        self.assertEqual(len(ongoing), 4)
        self.assertEqual(ongoing, [card.code for card in page.cards[:4]])
        self.assertEqual(
            sorted(ongoing), ["audio-playback", "backup-transfer", "build", "video-call"]
        )
        self.assertEqual(
            page.subtitle.get_label(),
            "4 are happening right now. Programs it can't recognize are judged "
            "by their runtime behavior.",
        )

    # -- the rules page ----------------------------------------------------

    def try_it(self, page, mode, text):
        page.toggle_group.set_active_name(mode)
        page.entry.set_text(text)
        page.entry.emit("changed")
        pump(0.45)
        return labels_in(page.result)

    def test_the_try_it_card_resolves_a_program(self):
        window, page = self.open_page("call", "rules")
        self.assertIsInstance(page, RulesPage)
        self.assertIsInstance(page.entry, Adw.EntryRow)
        self.assertEqual(page.entry.get_accessible_role(), Gtk.AccessibleRole.TEXT_BOX)
        self.assertEqual(
            labels_in(page.result), ["Type to see the result"]
        )
        for command in ("cargo", "ninja"):
            with self.subTest(command=command):
                labels = self.try_it(page, "comm", command)
                self.assertEqual(labels[0], "Compilation")
                self.assertEqual(labels[1], "Judged by the “Developer tools” rule pack")
        self.assertEqual(page._mode(), "comm")
        self.assertEqual(
            self.try_it(page, "steam_appid", "730")[0], "Games"
        )
        self.assertEqual(
            self.try_it(page, "steam_appid", "365670"),
            [
                "No particular workload",
                "No matching rule; it will be judged by its runtime behavior",
            ],
        )
        self.assertEqual(
            self.try_it(page, "desktop_id", "org.gnome.Nautilus"),
            [
                "No particular workload",
                "No matching rule; it will be judged by its runtime behavior",
            ],
        )

    def test_rule_error_lists_the_refused_pack_and_badges_the_page(self):
        window, page = self.open_page("rule-error", "rules")
        run_loop_until(lambda: window.badge_text("rules") == "1")
        self.assertEqual(window.badge_text("rules"), "1")
        rows = adw_rows(page.my_rules_list)
        self.assertEqual(rows[0].get_title(), "my-tools.json was not loaded")
        self.assertEqual(rows[0].get_subtitle(), "line 12: invalid regular expression")
        self.assertEqual(
            rows[-1].get_title(), "Open Rules Folder"
        )

    def test_reload_asks_for_administrator_rights_and_reports_the_result(self):
        window, page = self.open_page("call", "rules")
        toasts = []
        window.show_toast = toasts.append
        page.reload_button.emit("clicked")
        pump(0.1)
        dialog = page.reload_dialog
        self.assertIsNotNone(dialog)
        self.assertEqual(dialog.get_heading(), "Reload the system rules?")
        self.assertEqual(dialog.get_default_response(), "cancel")
        self.assertEqual(dialog.get_close_response(), "cancel")
        self.assertEqual(
            dialog.get_response_appearance("reload"), Adw.ResponseAppearance.SUGGESTED
        )
        dialog.emit("response", "reload")
        run_loop_until(lambda: toasts and toasts[-1] == "Loaded 5 rule packs", 5.0)
        self.assertEqual(toasts[-1], "Loaded 5 rule packs")

    def test_reload_denied_says_rights_are_required(self):
        window, page = self.open_page("call", "rules")
        toasts = []
        window.show_toast = toasts.append

        def denied():
            raise BackendError("denied", "authorization required")

        window.backend.reload = denied
        page.reload_button.emit("clicked")
        pump(0.1)
        page.reload_dialog.emit("response", "reload")
        run_loop_until(lambda: toasts, 5.0)
        self.assertEqual(toasts[-1], "Administrator rights are required")

    def test_reload_cancelled_says_so(self):
        window, page = self.open_page("call", "rules")
        toasts = []
        window.show_toast = toasts.append

        def cancelled():
            raise BackendError("cancelled", "authorization was not completed")

        window.backend.reload = cancelled
        page.reload_button.emit("clicked")
        pump(0.1)
        page.reload_dialog.emit("response", "reload")
        run_loop_until(lambda: toasts, 5.0)
        self.assertEqual(toasts[-1], "Reload was cancelled")


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class LoadsMeasureTest(unittest.TestCase):
    """The table measured before the page has fitted its columns.

    Until the page is allocated, no data column has a fixed width of its own,
    so the table has no fitted width to measure its rows at. The width it is
    given then may be narrower than what the columns and their headers need
    by content alone, which GTK reports as "Trying to measure ... for width
    of N, but it needs at least M". The table therefore takes the horizontal
    minimum of the column view itself as a floor for that measurement.
    """

    @classmethod
    def setUpClass(cls):
        Gtk.init()

    def make_table(self):
        """A loads page with headers and rows but no fitted column width."""
        page = loads_page.LoadsPage()
        page.build()
        page.model.set_rows(
            [
                loads_page.LoadsRow(
                    "app-org.jitsi.JitsiMeet.scope",
                    "Jitsi Meet",
                    "video-call",
                    "Interactive",
                    "Low latency",
                    "Steady",
                    "focused",
                ),
                loads_page.LoadsRow(
                    "app-org.gnome.Console-2.scope",
                    "cargo build",
                    "build",
                    "Throughput",
                    "Mixed",
                    "Growing",
                    "visible",
                ),
                loads_page.LoadsRow(
                    "app-org.gnome.Nautilus.scope",
                    "Files",
                    None,
                    "Idle",
                    "Almost none",
                    "Steady",
                    "background",
                ),
            ]
        )
        return page.table

    def test_an_unfitted_table_is_measured_no_narrower_than_its_columns(self):
        table = self.make_table()
        widths = [column.get_fixed_width() for column in table.get_columns()[:-1]]
        self.assertEqual(widths, [-1] * 5)
        content = Gtk.ColumnView.do_measure(
            table, Gtk.Orientation.HORIZONTAL, -1
        )[0]
        self.assertGreater(content, loads_page.MINIMUM_TABLE_WIDTH)
        narrow = table.measure(
            Gtk.Orientation.VERTICAL, loads_page.MINIMUM_TABLE_WIDTH
        )[0]
        self.assertEqual(narrow, table.measure(Gtk.Orientation.VERTICAL, content)[0])

    def test_measuring_an_unfitted_table_complains_about_nothing(self):
        # The defect was measured from GTK's side: a table that had not been
        # fitted yet was handed a width narrower than what its columns need
        # by content alone, and the column view inside it answered with a
        # warning about its rows. The heights are taken at the narrowest
        # width the table allows, at the content minimum of the columns and
        # at a width below both, which all have to agree: a row of the table
        # never wraps, so the width it is measured at cannot change its
        # height. Measuring the table itself at 16 also makes GTK warn that
        # the table needs its own 240; that line names the table, not the
        # column view, and comes from the caller of this test.
        script = (
            "import gi\n"
            "gi.require_version('Adw', '1')\n"
            "gi.require_version('Gtk', '4.0')\n"
            "from gi.repository import Gtk\n"
            "from kleinia_workloads.pages import loads\n"
            "Gtk.init()\n"
            "page = loads.LoadsPage()\n"
            "page.build()\n"
            "page.model.set_rows([\n"
            "    loads.LoadsRow('app-a.scope', 'Jitsi Meet', 'video-call',\n"
            "                   'Interactive', 'Low latency', 'Steady', 'focused'),\n"
            "    loads.LoadsRow('app-b.scope', 'cargo build', 'build',\n"
            "                   'Throughput', 'Mixed', 'Growing', 'visible'),\n"
            "])\n"
            "table = page.table\n"
            "fitted = [c.get_fixed_width() for c in table.get_columns()]\n"
            "content = Gtk.ColumnView.do_measure(\n"
            "    table, Gtk.Orientation.HORIZONTAL, -1)[0]\n"
            "heights = [table.measure(Gtk.Orientation.VERTICAL, width)[0]\n"
            "           for width in (16, loads.MINIMUM_TABLE_WIDTH, content)]\n"
            "print('unfitted', fitted)\n"
            "print('content', content)\n"
            "print('heights', *heights)\n"
        )
        environment = dict(os.environ)
        environment["KLEINIA_WORKLOADS_LOCALEDIR"] = LOCALE_DIR
        environment["GDK_BACKEND"] = "x11"
        environment["PYTHONPATH"] = SRC
        environment.pop("LANGUAGE", None)
        result = subprocess.run(
            [sys.executable, "-c", script],
            cwd=ROOT,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("unfitted [-1, -1, -1, -1, -1, 16]", result.stdout)
        content = int(
            next(
                line for line in result.stdout.splitlines() if line.startswith("content ")
            ).split()[1]
        )
        heights = [
            int(part)
            for part in next(
                line
                for line in result.stdout.splitlines()
                if line.startswith("heights ")
            ).split()[1:]
        ]
        self.assertGreater(content, loads_page.MINIMUM_TABLE_WIDTH)
        self.assertEqual(heights[0], heights[2])
        self.assertEqual(heights[1], heights[2])
        for line in result.stderr.splitlines():
            if "Trying to measure" in line:
                self.assertIn("KleiniaLoadsTable", line)


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class ScreenshotTest(unittest.TestCase):
    """The screenshot runner of the launcher."""

    def screenshot(self, language, theme, scenario="call", page="overview",
                   size=None, screenshot=True):
        """Run the launcher once; return the PNG path and the process result."""
        directory = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, directory, True)
        path = os.path.join(directory, "shot.png")
        environment = dict(os.environ)
        environment["KLEINIA_WORKLOADS_LOCALEDIR"] = LOCALE_DIR
        environment["GDK_BACKEND"] = "x11"
        environment["PYTHONPATH"] = SRC
        environment["LANG"] = "zh_CN.UTF-8" if language == "zh_CN" else "C.UTF-8"
        environment.pop("LANGUAGE", None)
        command = [
            sys.executable,
            "-m",
            "kleinia_workloads",
            "--mock",
            scenario,
            "--open",
            page,
            "--theme",
            theme,
            "--locale",
            language,
        ]
        if screenshot:
            command.extend(["--screenshot", path])
        if size is not None:
            command.extend(["--size", size])
        result = subprocess.run(
            command,
            cwd=ROOT,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=60,
        )
        return path, result

    def run_screenshot(self, language, theme, scenario="call", page="overview",
                       size=None):
        path, result = self.screenshot(language, theme, scenario, page, size)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(os.path.isfile(path))
        expected = (1000, 700)
        if size is not None:
            expected = tuple(int(part) for part in size.split("x"))
        self.assertEqual(png_size(path), expected)
        return path

    def test_screenshot_english_light(self):
        self.run_screenshot("C", "light")

    def test_screenshot_chinese_dark(self):
        self.run_screenshot("zh_CN", "dark")

    def test_screenshot_of_every_page(self):
        for page in ("overview", "loads", "scenes", "rules"):
            with self.subTest(page=page):
                self.run_screenshot("C", "light", "none", page)

    def test_screenshot_takes_the_size_it_is_given(self):
        # The half of a 1280 screen and the smallest window the app allows.
        for size in ("680x700", "640x480"):
            with self.subTest(size=size):
                self.run_screenshot("C", "light", size=size)

    def test_size_belongs_to_the_screenshot(self):
        path, result = self.screenshot(
            "C", "light", page="loads", screenshot=False, size="680x700"
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--size needs --screenshot", result.stderr)
        self.assertFalse(os.path.exists(path))


if __name__ == "__main__":
    unittest.main()
