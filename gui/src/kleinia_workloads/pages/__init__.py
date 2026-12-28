# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The pages of the Workloads window and the protocol they follow.

A page is a `Gtk.Box` subclass that the window puts below a header bar and
inside the sidebar's content stack:

* class attributes ``name`` (the id the window, ``--open`` and the sidebar
  use: ``overview``, ``loads``, ``scenes``, ``rules``), ``title`` (the
  **English msgid** of the title, translated by the window) and
  ``icon_name`` (a symbolic icon);
* ``bind(ctx)`` — called once before the window shows the page. ``ctx`` is
  the window's `WindowContext`: it carries ``backend``, ``formatter``,
  ``toast(message)``, ``open_detail(unit)``, ``set_badge(page, text)``,
  ``connection``, ``is_suspended``, ``run(fn, on_done, on_error)`` and
  ``on_changed(kind, unit)``. Every backend method blocks, so it may only be
  called inside a callable handed to ``ctx.run``;
* ``refresh()`` — fetch what the page shows and show it. The window calls it
  when the connection comes up, when the backend reports a change and when
  a page is shown after it was marked dirty. Implementations fetch on a
  worker thread through ``ctx.run`` and render in the callbacks;
* ``on_connection(state)`` — react to ``connecting``, ``connected``,
  ``reconnecting`` and ``disconnected``: the banner, the state of the data
  view and, while reconnecting, the "last updated" line. Data that is still
  usable survives ``reconnecting``; ``disconnected`` turns the data view into
  the unavailable state with the Start Service button;
* ``tick()`` — called once a second by the window's only timer. It may only
  advance the "now" of the page and the relative times on screen; it must
  not talk to the backend. The default implementation refreshes the "last
  updated" line;
* ``command_line()`` — the command line that stands for this page, which the
  window copies for ``Copy Command Line``.

`Page` implements all of that for the common case: it owns the connection
banner, the `DataView`, a scrolling `Adw.Clamp` body and the "last updated"
line, turns ``refresh`` into a background fetch plus a render call and turns
a failed fetch into the error state with a Retry button. A page subclass
overrides `build` to fill the body and `fetch` / `render` to show data.

`PlaceholderPage` is the registered but not yet built page: it has its
sidebar entry, its title and the connection behaviour, and its data view
shows the empty state with the sentence that the page arrives in a later
build.

The detail page is the exception to the box rule: it is pushed onto the
window's `Adw.NavigationView`, so `pages.detail.DetailPage` is an
`Adw.NavigationPage` whose child carries the same banner, view and body.
"""

from __future__ import annotations

import time

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gtk

from ..i18n import _
from ..widgets import ConnectionBanner, DataView

__all__ = ["Page", "PlaceholderPage", "inset_action_row", "page_title"]


def _page_titles() -> dict[str, str]:
    """The translated page titles, by msgid.

    The msgids are spelled out here as literal calls even though the pages
    carry them as class attributes: the window translates the attribute at
    run time, and only a literal in a gettext call reaches the template.
    """
    return {
        "Overview": _("Overview"),
        "Loads": _("Loads"),
        "Scenes": _("Scenes"),
        "Rules": _("Rules"),
    }


def page_title(msgid: str) -> str:
    """The title of a page, translated for the language in use."""
    titles = _page_titles()
    if msgid in titles:
        return titles[msgid]
    return _(msgid)


def error_description(error) -> str:
    """A translated sentence for a failed backend call."""
    kind = getattr(error, "kind", "")
    if kind == "unavailable":
        return _("The workload identification service is not reachable.")
    if kind == "invalid":
        return _("The service answered with something this app does not understand.")
    return _("The service reported an error.")


def inset_action_row(row: Adw.ActionRow) -> None:
    """Give the lower line of an action row the twelve of the design.

    The padding the style gives a boxed row leaves the ink of the title and of
    the subtitle eleven pixels from the edges, one short of the twelve the
    design asks for. Two pixels under the subtitle line raise the lower edge to
    twelve; the row keeps the padding of the style itself, so the gap between
    two rows does not grow and a two-line row keeps the height the design
    draws.
    """
    subtitle = row.get_subtitle()
    if not subtitle:
        return
    stack = [row]
    while stack:
        widget = stack.pop()
        if isinstance(widget, Gtk.Label) and widget.get_label() == subtitle:
            widget.set_margin_bottom(2)
            return
        child = widget.get_first_child()
        while child is not None:
            stack.append(child)
            child = child.get_next_sibling()


class Page(Gtk.Box):
    """A page of the window: header, connection banner, data view and body."""

    name = ""
    title = ""
    icon_name = ""

    def __init__(self) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.ctx = None
        self._generation = 0
        self._fetched_ms: int | None = None

        self.banner = ConnectionBanner()
        self.append(self.banner)

        self.view = DataView()
        self.view.set_vexpand(True)
        self.append(self.view)

        self.body = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.body.set_hexpand(True)
        self.body.set_halign(Gtk.Align.FILL)
        self.body.set_spacing(36)
        self.body.set_margin_top(24)
        self.body.set_margin_bottom(24)
        self.body.set_margin_start(24)
        self.body.set_margin_end(24)

        self.status_label = Gtk.Label(xalign=0)
        self.status_label.add_css_class("caption")
        self.status_label.add_css_class("dimmed")
        self.status_label.set_visible(False)
        self.body.append(self.status_label)

        clamp = Adw.Clamp()
        clamp.set_maximum_size(780)
        clamp.set_tightening_threshold(780)
        clamp.set_child(self.body)
        scroller = Gtk.ScrolledWindow()
        scroller.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        scroller.set_hexpand(True)
        scroller.set_vexpand(True)
        scroller.set_child(clamp)
        self.view.set_content(scroller)

    # -- the protocol ------------------------------------------------------

    def bind(self, ctx) -> None:
        """Attach the page to its window and build its content."""
        self.ctx = ctx
        self.view.set_cancel_handler(self.cancel_load)
        self.view.set_start_handler(self.start_service)
        self.build()

    def build(self) -> None:
        """Fill `self.body`; called once, right after `bind`."""

    def refresh(self) -> None:
        """Fetch what the page shows and show it, off the main loop."""
        if self.ctx is None:
            return
        if self.ctx.is_suspended:
            return
        self._generation += 1
        generation = self._generation
        self.view.load()
        self.ctx.run(
            self.fetch,
            lambda data: self._delivered(generation, data),
            lambda error: self._failed(generation, error),
        )

    def fetch(self):
        """Do the blocking work of `refresh`; runs on a worker thread."""
        return None

    def render(self, data) -> None:
        """Show what `fetch` returned; runs on the main loop."""

    def on_connection(self, state: str) -> None:
        """Follow the state of the link to the service."""
        self.banner.set_state(state)
        if state == "connecting":
            self.status_label.set_visible(False)
            self.view.load()
        elif state == "connected":
            self.status_label.set_visible(False)
        elif state == "reconnecting":
            self.update_status()
        elif state == "disconnected":
            self.status_label.set_visible(False)
            self.view.set_state(DataView.UNAVAILABLE)

    def tick(self) -> None:
        """Advance the relative times; never talks to the backend."""
        self.update_status()

    def command_line(self) -> str:
        """The command line that stands for this page."""
        return "wident show"

    # -- what the protocol leaves to this class ----------------------------

    def _delivered(self, generation: int, data) -> None:
        if self.ctx is None or generation != self._generation:
            return
        if data is not None:
            self._fetched_ms = int(time.time() * 1000)
        self.render(data)

    def _failed(self, generation: int, error) -> None:
        if self.ctx is None or generation != self._generation:
            return
        self.show_error(error)

    def show_error(self, error) -> None:
        """Show the error state with a friendly reason and a Retry button."""
        self.view.set_error(
            _("Can't read the workload list"), error_description(error), self.refresh
        )
        self.view.set_state(DataView.ERROR)

    def update_status(self) -> None:
        """Show or hide the "Last updated ..." line of a reconnecting page."""
        if (
            self.ctx is None
            or self._fetched_ms is None
            or self.ctx.connection != "reconnecting"
        ):
            self.status_label.set_visible(False)
            return
        age = max(0, int(time.time() * 1000) - self._fetched_ms)
        self.status_label.set_label(
            _("Last updated {time}").format(time=self.ctx.formatter.relative(age))
        )
        self.status_label.set_visible(True)

    def cancel_load(self) -> None:
        """Stop waiting for a slow request: drop it and say so."""
        self._generation += 1
        if self.ctx is not None:
            self.ctx.toast(_("Stopped loading"))

    def start_service(self) -> None:
        """Ask systemd to start the service, off the main loop."""
        if self.ctx is None:
            return
        self.ctx.run(self.ctx.backend.start_service, None, self._start_failed)

    def _start_failed(self, error) -> None:
        if self.ctx is not None:
            self.ctx.toast(_("Could not start the service"))


class PlaceholderPage(Page):
    """A page that is registered and navigable but not built yet.

    It has its sidebar entry, its title and the connection behaviour of every
    page; its data view shows the empty state with a sentence saying that the
    page arrives in a later build.
    """

    def build(self) -> None:
        self.show_placeholder()

    def refresh(self) -> None:
        self.show_placeholder()

    def show_placeholder(self) -> None:
        """Put the "not built yet" empty state into the data view."""
        self.view.set_empty(
            _("This page is not built yet"),
            _("It arrives in a later build of the app."),
        )
        self.view.set_state(DataView.EMPTY)
