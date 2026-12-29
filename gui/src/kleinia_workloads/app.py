# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The application object, the command line and the screenshot runner.

``kleinia-workloads`` takes the options of the design: ``--mock SCENARIO``
runs against the in-process backend of the prototype scenes, ``--open PAGE``
chooses the page the window starts on (``loads:<unit>`` opens the detail page
of a program), ``--locale`` switches the catalogue, ``--theme`` forces the
colour scheme, ``--dbus-address`` points the real backend at another bus and
``--version`` prints the version.

``--screenshot FILE`` opens the window at its default 1000×700, waits for the
first frames, renders the widget tree with `Gtk.WidgetPaintable` and
`Gsk.Renderer.render_texture`, writes the PNG and quits. The snapshot is
taken again every frame while the widget tree has no node to render, and the
run gives up with the reason on the error stream after 10 s. ``--size
WIDTHxHEIGHT`` gives that window another size, so the narrow layouts and the
minimum window can be captured; it belongs to ``--screenshot`` and is
rejected without it. A screenshot needs a display (CI and the screenshot
matrix use Xvfb); the theme defaults to light so a run without ``--theme`` is
still deterministic.

The application is `NON_UNIQUE`, so several instances can run side by side in
a test, and it handles the command line itself, because the options have to
be applied before the window is built.
"""

from __future__ import annotations

import gettext
import locale
import sys

import gi

gi.require_version("Adw", "1")
gi.require_version("Gio", "2.0")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk

from . import i18n
from .backend import DBusBackend, MockBackend
from .i18n import _
from .window import APP_ID, PAGE_CLASSES, VERSION, MainWindow

__all__ = [
    "SCREENSHOT_DELAY_MS",
    "SCREENSHOT_RETRY_MS",
    "SCREENSHOT_TIMEOUT_MS",
    "WorkloadsApp",
    "main",
]

# How long after the window is presented the first snapshot is taken, how
# often that snapshot is taken again while it has no node, and how long the
# wait for a rendered frame may last before the run gives up.
SCREENSHOT_DELAY_MS = 600
SCREENSHOT_RETRY_MS = 16
SCREENSHOT_TIMEOUT_MS = 10_000
DEFAULT_WIDTH = 1000
DEFAULT_HEIGHT = 700


class WorkloadsApp(Adw.Application):
    """The GTK application of the Workloads window."""

    def __init__(self) -> None:
        super().__init__(
            application_id=APP_ID,
            flags=Gio.ApplicationFlags.NON_UNIQUE
            | Gio.ApplicationFlags.HANDLES_COMMAND_LINE,
        )
        self.window: MainWindow | None = None
        self.screenshot_ok: bool | None = None
        self._screenshot: str | None = None
        self._mock: str | None = None
        self._open: str | None = None
        self._language: str | None = None
        self._dbus_address: str | None = None
        self._width: int = DEFAULT_WIDTH
        self._height: int = DEFAULT_HEIGHT
        self._screenshot_deadline_ms: int | None = None
        self._add_options()

    def _add_options(self) -> None:
        self.add_main_option(
            "mock",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Run against the mock backend of the given scenario",
            "SCENARIO",
        )
        self.add_main_option(
            "open",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Open a page, or a detail page with PAGE:UNIT",
            "PAGE",
        )
        self.add_main_option(
            "screenshot",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Render the window to FILE and exit",
            "FILE",
        )
        self.add_main_option(
            "locale",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Use the catalogue of LANG for this run",
            "LANG",
        )
        self.add_main_option(
            "theme",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Force the light or the dark colour scheme",
            "light|dark",
        )
        self.add_main_option(
            "size",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Open the screenshot window at WIDTHxHEIGHT instead of 1000x700",
            "WIDTHxHEIGHT",
        )
        self.add_main_option(
            "dbus-address",
            "\0",
            GLib.OptionFlags.NONE,
            GLib.OptionArg.STRING,
            "Talk to the service on ADDRESS instead of the system bus",
            "ADDRESS",
        )
        self.add_main_option(
            "version",
            0,
            GLib.OptionFlags.NONE,
            GLib.OptionArg.NONE,
            "Print the version and exit",
            None,
        )

    # -- the command line --------------------------------------------------

    def do_command_line(self, command_line: Gio.ApplicationCommandLine) -> int:
        options = command_line.get_options_dict()

        def value(name: str) -> str | None:
            if not options.contains(name):
                return None
            variant = options.lookup_value(name, None)
            return None if variant is None else variant.get_string()

        if options.contains("version"):
            command_line.print_literal(f"{_('Kleinia Workloads')} {VERSION}\n")
            return 0

        self._mock = value("mock")
        self._open = value("open")
        self._screenshot = value("screenshot")
        self._dbus_address = value("dbus-address")
        language = value("locale")
        theme = value("theme")
        size = value("size")

        if self._mock is not None and self._mock not in MOCK_SCENARIOS:
            command_line.printerr_literal(
                f"kleinia-workloads: unknown scenario {self._mock!r}; "
                f"expected one of {', '.join(MOCK_SCENARIOS)}\n"
            )
            return 2
        page = (self._open or "").split(":", 1)[0]
        if page and page not in PAGE_NAMES:
            command_line.printerr_literal(
                f"kleinia-workloads: unknown page {page!r}; "
                f"expected one of {', '.join(PAGE_NAMES)}\n"
            )
            return 2
        if theme is not None and theme not in ("light", "dark"):
            command_line.printerr_literal(
                f"kleinia-workloads: unknown theme {theme!r}; expected light or dark\n"
            )
            return 2
        if size is not None:
            if self._screenshot is None:
                command_line.printerr_literal(
                    "kleinia-workloads: --size needs --screenshot\n"
                )
                return 2
            try:
                self._width, self._height = parse_size(size)
            except ValueError as error:
                command_line.printerr_literal(f"kleinia-workloads: {error}\n")
                return 2

        if language is not None:
            self._language = language
            i18n.set_language(language)
        if theme is None and self._screenshot is not None:
            theme = "light"
        if theme is not None:
            manager = Adw.StyleManager.get_default()
            manager.set_color_scheme(
                Adw.ColorScheme.FORCE_LIGHT
                if theme == "light"
                else Adw.ColorScheme.FORCE_DARK
            )

        self.activate()
        return 0

    # -- the window --------------------------------------------------------

    def do_activate(self) -> None:
        if self.window is not None:
            self.window.present()
            return
        if self._mock is not None:
            backend = MockBackend(self._mock)
        else:
            backend = DBusBackend(self._dbus_address)
        self.window = MainWindow(
            self, backend, language=self._language, open_page=self._open
        )
        self.window.set_default_size(self._width, self._height)
        self.window.present()
        if self._screenshot is not None:
            GLib.timeout_add(SCREENSHOT_DELAY_MS, self._capture)

    def _capture(self) -> bool:
        """Write the PNG of the window once it has a rendered frame.

        `Gtk.WidgetPaintable.snapshot` can hand back a widget tree with
        nothing in it — `Gtk.Snapshot.to_node()` returns `None` — while the
        window is still being allocated, which a fresh window under Xvfb
        hits. Rendering that node raises "Argument 1 does not allow None as
        a value", so the snapshot is taken again every frame until it has a
        node. If the window has produced none within `SCREENSHOT_TIMEOUT_MS`
        of the first attempt, the run prints why, sets `screenshot_ok` to
        False (the process then exits 1) and quits. An empty PNG is never
        written and a missing frame is never passed off as a success.
        """
        window = self.window
        path = self._screenshot
        if window is None or path is None:
            return False
        try:
            width, height = window.get_default_size()
            if not width or not height:
                width = window.get_width() or DEFAULT_WIDTH
                height = window.get_height() or DEFAULT_HEIGHT
            paintable = Gtk.WidgetPaintable.new(window)
            snapshot = Gtk.Snapshot()
            paintable.snapshot(snapshot, width, height)
            node = snapshot.to_node()
            if node is None:
                return self._wait_for_frame()
            native = window.get_native()
            if native is None:
                raise RuntimeError("the window has no surface yet")
            texture = native.get_renderer().render_texture(node, None)
            if not texture.save_to_png(path):
                raise RuntimeError("the PNG could not be written")
        except Exception as error:
            print(f"kleinia-workloads: cannot write {path}: {error}", file=sys.stderr)
            self.screenshot_ok = False
        else:
            self.screenshot_ok = True
        self.quit()
        return False

    def _wait_for_frame(self) -> bool:
        """Take another snapshot one frame later, or give up on the timeout."""
        now_ms = GLib.get_monotonic_time() // 1000
        if self._screenshot_deadline_ms is None:
            self._screenshot_deadline_ms = now_ms + SCREENSHOT_TIMEOUT_MS
        elif now_ms >= self._screenshot_deadline_ms:
            print(
                f"kleinia-workloads: cannot write {self._screenshot}: "
                f"the window rendered no frame within "
                f"{SCREENSHOT_TIMEOUT_MS // 1000} s (the snapshot has no node)",
                file=sys.stderr,
            )
            self.screenshot_ok = False
            self.quit()
            return False
        GLib.timeout_add(SCREENSHOT_RETRY_MS, self._capture)
        return False


def parse_size(text: str) -> tuple[int, int]:
    """The ``WIDTHxHEIGHT`` of ``--size``, as two positive integers.

    Raises `ValueError` with a sentence naming the offending text; the caller
    prints it and exits non-zero, because a size the window cannot take is a
    mistake in the command line and not something to fall back from.
    """
    parts = text.lower().split("x")
    if len(parts) != 2:
        raise ValueError(f"--size {text!r} is not WIDTHxHEIGHT")
    try:
        width, height = int(parts[0]), int(parts[1])
    except ValueError:
        raise ValueError(f"--size {text!r} is not WIDTHxHEIGHT") from None
    if width <= 0 or height <= 0:
        raise ValueError(f"--size {text!r} is not WIDTHxHEIGHT")
    return width, height


PAGE_NAMES = tuple(page_class.name for page_class in PAGE_CLASSES)
MOCK_SCENARIOS = (
    "call",
    "game",
    "build",
    "none",
    "no-focus",
    "rule-error",
    "empty",
    "down",
    "slow",
)


def main(argv: list[str] | None = None) -> int:
    """Run the application; returns the process exit status."""
    try:
        i18n.configure()
    except locale.Error as error:
        # A locale the C library does not know (a language pack that is not
        # installed) must not stop the window: gettext still resolves the
        # catalogue from LANGUAGE, and numbers fall back to the C rules.
        print(f"kleinia-workloads: {error}; the process keeps the C locale",
              file=sys.stderr)
    gettext.bindtextdomain(i18n.DOMAIN, i18n.localedir())
    app = WorkloadsApp()
    status = app.run(sys.argv if argv is None else list(argv))
    if app.screenshot_ok is False:
        return 1
    return status
