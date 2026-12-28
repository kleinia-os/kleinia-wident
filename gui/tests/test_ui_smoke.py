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
import struct
import subprocess
import sys
import tempfile
import time
import unittest

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gio", "2.0")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk

from kleinia_workloads import i18n
from kleinia_workloads.app import WorkloadsApp
from kleinia_workloads.backend import MockBackend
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
        "headline": ("No particular workload", "没有特定负载"),
    },
    "no-focus": {
        "connection": "connected",
        "view": "content",
        "connection_banner": None,
        "focus_banner": True,
        "headline": ("Can't tell which app you are using", "无法判断你正在使用哪个应用"),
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


@unittest.skipUnless(have_display(), "the UI tests need a display (run under xvfb-run)")
class WindowTest(unittest.TestCase):
    """The window of every mock scenario, in both languages."""

    @classmethod
    def setUpClass(cls):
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
        Adw.StyleManager.get_default().set_color_scheme(
            Adw.ColorScheme.FORCE_LIGHT
        )
        cls.app = WorkloadsApp()
        cls.app.register(None)

    def make_window(
        self, scenario, language="C", open_page="overview", delay_s=0.0, present=True
    ):
        set_language(language)
        backend = MockBackend(scenario, clock=lambda: CLOCK, delay_s=delay_s)
        window = MainWindow(self.app, backend, language=language, open_page=open_page)
        self.addCleanup(self.close_window, window)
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

    def test_pages_switch_and_placeholders_are_empty(self):
        window = self.make_window("call")
        for index in (1, 2, 3):
            window.show_page(index)
            page = window.pages[index]
            run_loop_until(lambda page=page: page.view.state == page.view.EMPTY)
            self.assertEqual(window.sidebar.get_selected(), index)
            self.assertEqual(
                page.view.state, page.view.EMPTY, "page %s is empty" % page.name
            )
            self.assertTrue(page.view.empty_page is not None)
            window.show_page(0)
            run_loop_until(
                lambda: self.overview(window).view.state == self.overview(window).view.CONTENT
            )
        self.assertEqual(self.overview(window).view.state, page.view.CONTENT)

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
        self.assertEqual(page.need_strip.cpu.value_label.get_label(), "Interactive")
        self.assertEqual(page.need_strip.disk.value_label.get_label(), "Low latency")
        self.assertEqual(page.evidence_button.get_label(), "Evidence")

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
        button.emit("clicked")
        run_loop_until(lambda: window.connection == "connected")
        run_loop_until(lambda: page.view.state == page.view.CONTENT)
        self.assertEqual(window.connection, "connected")
        self.assertEqual(page.view.state, page.view.CONTENT)
        self.assertFalse(page.banner.revealed)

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
        self.assertEqual(detail.get_title(), "app-org.jitsi.JitsiMeet.scope")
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
class ScreenshotTest(unittest.TestCase):
    """The screenshot runner of the launcher."""

    def run_screenshot(self, language, theme, scenario="call", page="overview"):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "shot.png")
            environment = dict(os.environ)
            environment["KLEINIA_WORKLOADS_LOCALEDIR"] = LOCALE_DIR
            environment["GDK_BACKEND"] = "x11"
            environment["PYTHONPATH"] = SRC
            if language == "zh_CN":
                environment["LANG"] = "zh_CN.UTF-8"
            else:
                environment["LANG"] = "C.UTF-8"
            environment.pop("LANGUAGE", None)
            result = subprocess.run(
                [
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
                    "--screenshot",
                    path,
                ],
                cwd=ROOT,
                env=environment,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(os.path.isfile(path))
            self.assertEqual(png_size(path), (1000, 700))

    def test_screenshot_english_light(self):
        self.run_screenshot("C", "light")

    def test_screenshot_chinese_dark(self):
        self.run_screenshot("zh_CN", "dark")

    def test_screenshot_of_every_page(self):
        for page in ("overview", "loads", "scenes", "rules"):
            with self.subTest(page=page):
                self.run_screenshot("C", "light", "none", page)


if __name__ == "__main__":
    unittest.main()
