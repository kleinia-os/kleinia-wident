# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The main window: sidebar, navigation stack, actions and the page context.

The window is an `Adw.NavigationSplitView`: the sidebar holds the four pages
inside an `Adw.Sidebar` below a header bar that carries the application title
and the main menu, and the content side is an `Adw.NavigationView` whose top
page is the one the sidebar selected. Pages are pushed onto that same stack
— the detail page of a program is a push, so its header bar grows a back
button — and the sidebar collapses into a page on its own at the narrow
breakpoint.

`WindowContext` is the whole surface a page may use: the backend, the
formatter, a toast, opening a detail page, putting a badge on a sidebar item,
the connection state, the suspended flag, a worker-thread runner and the
change dispatcher. Nothing else of the window is public to the pages.

Threads: every backend method blocks and is therefore called through
``ctx.run(fn, on_done, on_error)``, which runs ``fn`` on a daemon thread and
marsches both callbacks back to the main loop with `GLib.idle_add`. The
backend's own signals are emitted from whichever thread produced them, so
the window re-emits them into the main loop too. Delivered callbacks are
dropped once the window is destroyed.

Refreshing: the page timer is one second long. It calls ``page.tick()``,
which may move relative times and the right edge of the chart but never asks
the service anything. Everything else is driven by the backend's ``changed``
signal. The sidebar badges follow the subject count through one coalescing
timeout of ``BADGE_COALESCE_MS``, armed by profile, subject-removed and system
changes and once after a connection comes up. Staleness is kept per page, in
``_stale``, keyed by the page name the page class carries (``overview``,
``loads``, ``scenes``, ``rules``; the detail page under its own key). A
``changed`` marks every page stale and, while the window is visible, refreshes
the page on top of the stack; that refresh clears the mark of that page alone.
Every other page keeps its mark, so a page that was away for a while still
fetches when `show_page` puts it back on top, and only then is its mark
cleared. The detail page of a program fetches as soon as it is pushed, so it
arrives with data and its mark dropped. While `Gtk.Window:suspended` is set
the timer stops and ``changed`` only marks the pages; becoming visible again
restarts the timer and refreshes the page on top. A connection that comes up
refreshes every page and clears every mark.
"""

from __future__ import annotations

import os
import threading

import gi

gi.require_version("Adw", "1")
gi.require_version("Gio", "2.0")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk

from . import names
from .backend import user_rule_dir
from .fmt import Formatter
from .i18n import _
from .pages.detail import DetailPage
from .pages.loads import LoadsPage
from .pages.overview import OverviewPage
from .pages.rules import RulesPage
from .pages.scenes import ScenesPage
from .pages import page_title

__all__ = ["APP_ID", "VERSION", "MainWindow", "WindowContext", "active_language"]

APP_ID = "io.kleinia.Workloads"
VERSION = "0.1.0"
SIDEBAR_WIDTH = 220
BADGE_HEIGHT = 16
BADGE_COALESCE_MS = 300
PAGE_CLASSES = (OverviewPage, LoadsPage, ScenesPage, RulesPage)


def active_language() -> str:
    """The language tag the process was started with, for the formatter."""
    for name in ("LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"):
        value = os.environ.get(name)
        if value:
            return value
    return "C"


class WindowContext:
    """What a page may use of the window.

    ``backend`` and ``formatter`` are the two collaborators of every page.
    ``run`` is the only way to call the backend: it takes a callable, runs it
    on a worker thread and delivers its result or its exception to the main
    loop. ``is_suspended`` tells a page that the window is hidden, and
    ``connection`` is the last state the backend reported.
    """

    def __init__(self, window: "MainWindow") -> None:
        self._window = window
        self.backend = window.backend
        self.formatter = window.formatter

    @property
    def connection(self) -> str:
        """The connection state the window last received."""
        return self._window.connection

    @property
    def is_suspended(self) -> bool:
        """Whether the window is hidden and must not start work."""
        return self._window.is_suspended()

    def toast(self, message: str) -> None:
        """Show ``message`` in a toast above the window content."""
        self._window.show_toast(message)

    def open_detail(self, unit: str, title: str | None = None) -> None:
        """Push the detail page of ``unit`` onto the navigation stack."""
        self._window.open_detail(unit, title)

    def display_name(self, subject) -> str:
        """What to call a subject: the backend's name first, then the lookup."""
        return self._window.display_name(subject)

    def unit_name(self, unit: str | None) -> str | None:
        """The name the backend gives ``unit``, or ``None`` when it has none."""
        return self._window.unit_name(unit)

    def lookup(self, desktop_id: str):
        """Resolve a desktop id to a name, preferring the backend's names."""
        return self._window.lookup(desktop_id)

    def set_badge(self, page: str, text: str | None, style: str = "badge") -> None:
        """Set or clear the small label after a sidebar item."""
        self._window.set_badge(page, text, style)

    def on_changed(self, kind: str, unit) -> None:
        """Tell the window that something it shows is stale."""
        self._window.dispatch_changed(kind, unit)

    def run(self, fn, on_done=None, on_error=None) -> None:
        """Run ``fn`` on a worker thread and deliver its outcome."""
        self._window.run_worker(fn, on_done, on_error)


class MainWindow(Adw.ApplicationWindow):
    """The window of the Workloads app."""

    def __init__(
        self,
        application: Adw.Application,
        backend,
        *,
        language: str | None = None,
        open_page: str | None = None,
    ) -> None:
        super().__init__(application=application, title=_("Kleinia Workloads"))
        self.set_default_size(1000, 700)
        self.set_size_request(640, 480)
        self.set_icon_name(APP_ID)

        self.backend = backend
        self.formatter = Formatter(language or active_language())
        self.connection = "connecting"
        self.open_page = open_page or "overview"

        self._alive = True
        self._stale: set[str] = set()
        self._timer_id = 0
        self._badge_refresh_id: int | None = None
        self._page_index = 0
        self._pages: list = []
        self._nav_pages: list[Adw.NavigationPage] = []
        self._badges: dict[str, Gtk.Label] = {}
        self._name_cache: dict[str, tuple[str, str | None] | None] = {}
        self._detail_page: DetailPage | None = None
        self._pending_detail: str | None = None

        self._ctx = WindowContext(self)
        self._build_ui()
        self._mark_all_stale()
        self._install_actions()
        self._connect_backend()
        self._start_timer()
        self.show_page(self._initial_index(), refresh=False)
        self._pending_detail = self._open_detail_unit()

        self.connect("notify::suspended", self._on_suspended_changed)
        self.connect("close-request", self._on_close_request)
        self.connect("destroy", self._on_destroy)

    # -- the structure -----------------------------------------------------

    def _build_ui(self) -> None:
        self.split = Adw.NavigationSplitView()
        self.split.set_min_sidebar_width(SIDEBAR_WIDTH)
        self.split.set_max_sidebar_width(SIDEBAR_WIDTH)
        self.sidebar = Adw.Sidebar()

        section = Adw.SidebarSection()
        self.sidebar_items: list[Adw.SidebarItem] = []
        for page_class in PAGE_CLASSES:
            page = page_class()
            page.bind(self._ctx)
            self._pages.append(page)
            self._nav_pages.append(self._wrap_page(page))
            item = Adw.SidebarItem(title=page_title(page.title), icon_name=page.icon_name)
            section.append(item)
            self.sidebar_items.append(item)
        self.sidebar.append(section)
        self.sidebar.connect("activated", self._on_sidebar_activated)

        self.navigation = Adw.NavigationView()
        self.navigation.add(self._nav_pages[0])

        sidebar_page = Adw.NavigationPage(title=_("Kleinia Workloads"))
        sidebar_toolbar = Adw.ToolbarView()
        sidebar_header = Adw.HeaderBar()
        # The title of the sidebar is the app name at the leading edge of its
        # bar, not a centred window title: the automatic title is off and the
        # label is packed at the start, where the design puts it.
        sidebar_header.set_show_title(False)
        sidebar_title = Gtk.Label(label=_("Kleinia Workloads"), xalign=0)
        sidebar_title.set_hexpand(True)
        sidebar_title.set_halign(Gtk.Align.START)
        sidebar_title.set_valign(Gtk.Align.START)
        sidebar_title.set_margin_start(6)
        sidebar_title.add_css_class("heading")
        sidebar_header.pack_start(sidebar_title)
        sidebar_header.pack_end(self._menu_button())
        sidebar_toolbar.add_top_bar(sidebar_header)
        sidebar_toolbar.set_content(self.sidebar)
        sidebar_page.set_child(sidebar_toolbar)

        content_page = Adw.NavigationPage(title=_("Kleinia Workloads"))
        content_page.set_child(self.navigation)

        self.split.set_sidebar(sidebar_page)
        self.split.set_content(content_page)

        self.toast_overlay = Adw.ToastOverlay()
        self.toast_overlay.set_child(self.split)
        self.set_content(self.toast_overlay)

        narrow = Adw.Breakpoint.new(
            Adw.BreakpointCondition.parse("max-width: 720sp")
        )
        narrow.add_setter(self.split, "collapsed", True)
        self.add_breakpoint(narrow)
        self.split.connect("notify::collapsed", self._on_collapsed_changed)

    def _on_collapsed_changed(self, split: Adw.NavigationSplitView, pspec) -> None:
        """Keep the page on screen when the window is too narrow for the sidebar.

        In the collapsed state the split view shows one of its two pages. The
        design keeps the page visible and opens the sidebar over it from the
        header bar, so a window that collapses starts on the content.
        """
        if split.get_collapsed():
            split.set_show_content(True)

    def _wrap_page(self, page) -> Adw.NavigationPage:
        nav_page = Adw.NavigationPage(title=page_title(page.title))
        toolbar = Adw.ToolbarView()
        toolbar.add_top_bar(Adw.HeaderBar())
        toolbar.set_content(page)
        nav_page.set_child(toolbar)
        return nav_page

    def _menu_button(self) -> Gtk.MenuButton:
        button = Gtk.MenuButton()
        button.set_icon_name("open-menu-symbolic")
        button.set_tooltip_text(_("Main Menu"))
        menu = Gio.Menu()
        menu.append(_("Copy Command Line"), "win.copy-command-line")
        menu.append(_("About Kleinia Workloads"), "win.about")
        button.set_menu_model(menu)
        return button

    # -- actions -----------------------------------------------------------

    def _install_actions(self) -> None:
        self.action_group = Gio.SimpleActionGroup()
        copy_action = Gio.SimpleAction.new("copy-command-line", None)
        copy_action.connect("activate", self._on_copy_command_line)
        self.action_group.add_action(copy_action)
        about_action = Gio.SimpleAction.new("about", None)
        about_action.connect("activate", self._on_about)
        self.action_group.add_action(about_action)
        self.insert_action_group("win", self.action_group)

    def _on_copy_command_line(self, action: Gio.SimpleAction, parameter) -> None:
        command = self.current_page.command_line()
        self.get_clipboard().set(command)
        self.show_toast(_("Copied"))

    def build_about_dialog(self) -> Adw.AboutDialog:
        """The About dialog, built on demand so it follows the locale."""
        return Adw.AboutDialog(
            application_name=_("Kleinia Workloads"),
            application_icon=APP_ID,
            version=VERSION,
            developer_name=_("The Kleinia Authors"),
            comments=_(
                "Shows what the system is doing and what each program needs."
            ),
        )

    def _on_about(self, action: Gio.SimpleAction, parameter) -> None:
        self.build_about_dialog().present(self)

    # -- pages -------------------------------------------------------------

    @property
    def pages(self) -> tuple:
        """The four sidebar pages, in sidebar order."""
        return tuple(self._pages)

    @property
    def current_page(self):
        """The page the sidebar has selected."""
        return self._pages[self._page_index]

    def page(self, name: str):
        """The page with ``name``, or ``None``."""
        for page in self._pages:
            if page.name == name:
                return page
        return None

    def _initial_index(self) -> int:
        target = self.open_page.split(":", 1)[0]
        for index, page in enumerate(self._pages):
            if page.name == target:
                return index
        return 0

    def _open_detail_unit(self) -> str | None:
        """The unit ``--open loads:UNIT`` names, if the command line did."""
        _, sep, unit = self.open_page.partition(":")
        if not sep or not unit:
            return None
        return unit

    def show_page(self, index: int, refresh: bool = True) -> None:
        """Show the page at ``index`` and select it in the sidebar.

        A page that grew stale while another one was on top fetches again as
        it comes back, and that refresh clears its mark; a page whose data is
        current is left alone.
        """
        self._page_index = index
        self.sidebar.set_selected(index)
        nav_page = self._nav_pages[index]
        if self.navigation.get_visible_page() is not nav_page:
            self.navigation.replace([nav_page])
        page = self._pages[index]
        if refresh and page.name in self._stale:
            self._refresh_page(page)

    def _on_sidebar_activated(self, sidebar: Adw.Sidebar, index: int) -> None:
        if index < 0 or index >= len(self._pages):
            return
        self.show_page(index)
        self.split.set_show_content(True)

    def open_detail(self, unit: str, title: str | None = None) -> None:
        """Push the detail page of ``unit`` onto the navigation stack."""
        if not self._alive:
            return
        page = DetailPage(self._ctx, unit, title)
        self._detail_page = page
        page.connect("hidden", self._on_detail_hidden)
        self.navigation.push(page)
        # The page fetches as it is built, so it holds data as fresh as the
        # mark a change may have put on it while it did not exist yet.
        if not self.is_suspended():
            self._stale.discard(page.name)

    def _on_detail_hidden(self, page: DetailPage) -> None:
        if self._detail_page is page:
            self._detail_page = None

    @property
    def detail_page(self) -> DetailPage | None:
        """The detail page on top of the stack, or ``None``."""
        return self._detail_page

    @property
    def visible_page(self):
        """The page the user is looking at: a detail page or a sidebar page."""
        if self._detail_page is not None and (
            self.navigation.get_visible_page() is self._detail_page
        ):
            return self._detail_page
        return self.current_page

    # -- the names of subjects ---------------------------------------------

    def unit_name(self, unit: str | None) -> str | None:
        """The name the backend gives ``unit``, or ``None`` when it has none.

        The mock backend knows the programs of the design by name; the real
        one does not, and the window resolves their names through
        `names.display_name` instead.
        """
        if not unit:
            return None
        names_table = getattr(self.backend, "display_names", None)
        if not names_table:
            return None
        return names_table.get(unit)

    def lookup(self, desktop_id: str):
        """Resolve a desktop id to ``(name, icon)``, the backend's names first."""
        if desktop_id not in self._name_cache:
            self._name_cache[desktop_id] = names.default_lookup(desktop_id)
        override = getattr(self.backend, "desktop_names", None)
        if override and desktop_id in override:
            return (override[desktop_id], None)
        return self._name_cache[desktop_id]

    def display_name(self, subject) -> str:
        """The name of a `Profile` or a `HistorySubject` in this window."""
        name = self.unit_name(getattr(subject, "unit", None))
        if name:
            return name
        return names.display_name(subject, self.lookup)


    def set_badge(self, page: str, text: str | None, style: str = "badge") -> None:
        """Set the small label after a sidebar item, or remove it."""
        item = None
        for candidate, sidebar_item in zip(self._pages, self.sidebar_items):
            if candidate.name == page:
                item = sidebar_item
                break
        if item is None:
            raise ValueError(f"unknown page {page!r}")
        label = self._badges.get(page)
        if text is None:
            if label is not None:
                item.set_suffix(None)
                del self._badges[page]
            return
        if label is None:
            label = Gtk.Label(label=text)
            label.add_css_class(style)
            # The badge decorates the row and must not make it taller than
            # the rows without one: the label keeps its own height.
            label.set_valign(Gtk.Align.CENTER)
            label.set_size_request(-1, BADGE_HEIGHT)
            self._badges[page] = label
            item.set_suffix(label)
        label.set_label(text)

    def badge_text(self, page: str) -> str | None:
        """The text of the sidebar badge of ``page``, or ``None``."""
        label = self._badges.get(page)
        return None if label is None else label.get_label()

    # -- toasts ------------------------------------------------------------

    def show_toast(self, message: str) -> None:
        """Show ``message`` in a toast."""
        toast = Adw.Toast(title=message)
        toast.set_timeout(3)
        self.toast_overlay.add_toast(toast)

    # -- the backend -------------------------------------------------------

    def _connect_backend(self) -> None:
        self.backend.connect("connection-changed", self._on_backend_connection)
        self.backend.connect("changed", self._on_backend_changed)
        for page in self._pages:
            page.on_connection(self.connection)
        self.run_worker(self.backend.start, None, self._on_backend_start_failed)

    def _refresh_badges(self) -> None:
        """Bring the sidebar badges up to date with the system state.

        The badges are decoration: a failed refresh leaves them as they are,
        because the page that shows the data itself reports the failure with
        the error state and its Retry button.
        """
        self.run_worker(self.backend.system_state, self._apply_badges, None)

    def _schedule_badge_refresh(self) -> None:
        """Refresh the badges once, shortly after a change of the subject set.

        The loads badge shows how many subjects the service tracks. The
        service never announces a change of that number: it reports profile
        changes per subject, removals as they happen and system changes for
        focus, dominant, source status and rule packs. A daemon that has just
        taken its bus name enumerates its subjects only afterwards, so the
        count read at the moment the connection comes up can still be zero.
        Every profile change, subject removal and system change hence
        schedules a refresh; while such a burst lasts, one refresh runs per
        `BADGE_COALESCE_MS` at most, so the count follows the service without
        one `GetSystemState` call per change.
        """
        if self._badge_refresh_id is not None:
            return
        self._badge_refresh_id = GLib.timeout_add(
            BADGE_COALESCE_MS, self._on_badge_refresh_timeout
        )

    def _on_badge_refresh_timeout(self) -> bool:
        self._badge_refresh_id = None
        if not self._alive:
            return GLib.SOURCE_REMOVE
        self._refresh_badges()
        return GLib.SOURCE_REMOVE

    def _cancel_badge_refresh(self) -> None:
        """Drop the pending badge refresh, if there is one."""
        if self._badge_refresh_id is None:
            return
        GLib.source_remove(self._badge_refresh_id)
        self._badge_refresh_id = None

    def _apply_badges(self, state) -> None:
        rejected = sum(
            1
            for pack in state.rules.rejected
            if pack.path.startswith(user_rule_dir() + os.sep)
        )
        self.set_badge("rules", self.formatter.count(rejected) if rejected else None)
        self.set_badge(
            "loads", self.formatter.count(state.subjects) if state.subjects else None,
            "caption",
        )

    def _on_backend_start_failed(self, error) -> None:
        self.show_toast(_("The workload identification service is not reachable."))
        self._apply_connection("disconnected")

    def _on_backend_connection(self, backend, state: str, detail: str) -> None:
        GLib.idle_add(self._apply_connection, state)

    def _on_backend_changed(self, backend, kind: str, unit) -> None:
        GLib.idle_add(self._apply_changed, kind, unit)

    def _apply_connection(self, state: str) -> bool:
        if not self._alive:
            return False
        self._cancel_badge_refresh()
        self.connection = state
        for page in self._pages:
            page.on_connection(state)
        if self._detail_page is not None:
            self._detail_page.on_connection(state)
        if state == "connected":
            self._refresh_badges()
            self._schedule_badge_refresh()
            for page in self._pages:
                page.refresh()
            if self._detail_page is not None:
                self._detail_page.refresh()
            if self.is_suspended():
                self._mark_all_stale()
            else:
                self._stale.clear()
            if self._pending_detail is not None:
                unit, self._pending_detail = self._pending_detail, None
                self.open_detail(unit)
        elif state != "reconnecting":
            self.set_badge("rules", None)
            self.set_badge("loads", None)
        return False

    def _apply_changed(self, kind: str, unit) -> bool:
        if not self._alive:
            return False
        if kind in ("system", "profile", "subject-removed"):
            self._schedule_badge_refresh()
        self.dispatch_changed(kind, unit)
        return False

    def dispatch_changed(self, kind: str, unit) -> None:
        """Mark every page stale and refresh what is on top, if visible."""
        self._mark_all_stale()
        if self.is_suspended():
            return
        self._refresh_current()

    def _mark_all_stale(self) -> None:
        """Record that every page shows data older than the service's.

        The detail page is marked under its own key while one is open; it is
        built with a fetch of its own, so a mark it does not carry costs it
        nothing.
        """
        self._stale = {page.name for page in self._pages}
        if self._detail_page is not None:
            self._stale.add(self._detail_page.name)

    def _refresh_page(self, page) -> None:
        """Refresh ``page`` and clear its own staleness mark.

        A hidden window fetches nothing, so the mark stays until the page is
        refreshed for real.
        """
        if not self._alive or self.is_suspended():
            return
        page.refresh()
        self._stale.discard(page.name)

    def _refresh_current(self) -> None:
        """Refresh the page on top of the stack."""
        if not self._alive:
            return
        self._refresh_page(self.visible_page)

    # -- the worker thread -------------------------------------------------

    def run_worker(self, work, on_done=None, on_error=None) -> None:
        """Run ``work`` on a daemon thread and deliver the outcome to the loop."""

        def runner() -> None:
            try:
                result = work()
            except Exception as error:  # handed to the caller's handler
                GLib.idle_add(self._deliver_error, on_error, error)
            else:
                GLib.idle_add(self._deliver_done, on_done, result)

        threading.Thread(target=runner, daemon=True, name="kleinia-workloads").start()

    def _deliver_done(self, on_done, result) -> bool:
        if self._alive and on_done is not None:
            on_done(result)
        return False

    def _deliver_error(self, on_error, error) -> bool:
        if self._alive and on_error is not None:
            on_error(error)
        return False

    # -- the clock and visibility -----------------------------------------

    def _start_timer(self) -> None:
        if self._timer_id == 0:
            self._timer_id = GLib.timeout_add_seconds(1, self._on_tick)

    def _stop_timer(self) -> None:
        if self._timer_id:
            GLib.source_remove(self._timer_id)
            self._timer_id = 0

    def _on_tick(self) -> bool:
        if not self._alive:
            return False
        self.visible_page.tick()
        return True

    def _on_suspended_changed(self, window: Gtk.Window, pspec) -> None:
        if self.is_suspended():
            self._stop_timer()
            return
        self._start_timer()
        self._refresh_current()

    def _on_close_request(self, window: Gtk.Window) -> bool:
        self._shut_down()
        return False

    def _on_destroy(self, window: Gtk.Window) -> None:
        self._shut_down()

    def _shut_down(self) -> None:
        if not self._alive:
            return
        self._alive = False
        self._stop_timer()
        self._cancel_badge_refresh()
        self.backend.stop()
