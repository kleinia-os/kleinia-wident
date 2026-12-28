# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The widgets the window is built from.

`DataView` is the one container every page puts its data in. It has five
states — loading, content, empty, error and unavailable — and switches
between them by crossfading two `Gtk.Revealer` slots stacked in a
`Gtk.Overlay`, so the layout never jumps while a state changes. Entering
loading keeps the spinner back for 300 ms, because a reply that arrives
within one or two frames should not flash it; after two seconds a progress
bar and a sentence say that the wait is still going on, and after ten
seconds a Cancel button gives up on the request and returns to the state
the view was in before.

`ConnectionBanner` is the `Adw.Banner` above each page: it names the state
of the link to the service and stays hidden while the link is fine. The
banner itself is final in libadwaita, so this is the box that carries it.

`ColorDot` is the coloured circle of the chart legend and of the scene
cards. It draws with Cairo and carries the label as its accessible name, so
a screen reader reads "In front" and not "graphic".

`StatCell` and `NeedStrip` are the "what it needs" strip of the overview and
the detail page: three cells — a caption and a value in `title-2 numeric` —
between a hairline above and one below, with a vertical rule on each third.

`Timeline` draws the past hour by itself in `do_snapshot`: a label column,
one track per subject, rounded blocks per scenario interval and the wall
clock axis. Blocks of a subject that did not have the focus are drawn at
30% alpha, time without a recognized scenario in the dimmed foreground.
Rows can be clicked; hovering shows a popover with the time and what was
running then. Its accessible role is `img` and its label is the summary
`timeline.summary` builds.

`ConfidenceMeter` is the level bar and the percentage of one evidence row.

The series colours are not in this file: `load_series_colors` reads them
from ``data/series.json``, which carries the chart series colours of the
design (first series = the system accent colour, second amber, third jade,
everything else grey). The first series is taken from the
`Adw.StyleManager` accent colour at paint time, so the chart follows the
user's accent; the other two are looked up per appearance, which is why the
file carries a light and a dark value for each.
"""

from __future__ import annotations

import json
import os

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gsk", "4.0")
gi.require_version("Gtk", "4.0")
gi.require_version("Pango", "1.0")

from gi.repository import Adw, Gdk, GLib, Graphene, Gsk, Gtk, Pango

from . import catalogue, timeline as timeline_module
from .i18n import _

__all__ = [
    "ColorDot",
    "ConfidenceMeter",
    "ConnectionBanner",
    "DataView",
    "NeedStrip",
    "StatCell",
    "Timeline",
    "data_file",
    "load_series_colors",
    "series_palette",
]

SERIES_FILE = "series.json"
_DATA_INSTALLED = "/usr/share/kleinia-workloads/data"


# --- the series colours of the chart --------------------------------------


def data_file(name: str) -> str:
    """The path of a data file the window needs at run time.

    ``$KLEINIA_WORKLOADS_DATADIR`` names the directory to use; otherwise the
    source tree file next to this package wins while it exists, and the
    installed copy under ``/usr/share/kleinia-workloads/data`` is the last
    resort. A file that exists in none of them is reported as missing by the
    caller that opens it, never replaced by a built-in default.
    """
    override = os.environ.get("KLEINIA_WORKLOADS_DATADIR")
    if override:
        return os.path.join(override, name)
    source = os.path.abspath(
        os.path.join(os.path.dirname(__file__), os.pardir, os.pardir, "data", name)
    )
    if os.path.isfile(source):
        return source
    return os.path.join(_DATA_INSTALLED, name)


_series_cache: dict[str, dict[str, dict[str, Gdk.RGBA]]] = {}


def _parse_color(text: str) -> Gdk.RGBA:
    color = Gdk.RGBA()
    if not color.parse(text):
        raise ValueError(f"{SERIES_FILE}: {text!r} is not a colour")
    return color


def load_series_colors(path: str | None = None) -> dict[str, dict[str, Gdk.RGBA]]:
    """The chart series colours of the design, as RGBA values per appearance.

    The source is ``data/series.json``: the interface rules keep colour
    literals out of the code, and the design fixes the series as accent
    (first), amber (second), jade (third) and grey (everything else). The
    parsed values are cached per path; the file is a packaging input and does
    not change while the window runs.
    """
    location = path if path is not None else data_file(SERIES_FILE)
    if location in _series_cache:
        return _series_cache[location]
    with open(location, encoding="utf-8") as handle:
        document = json.load(handle)
    colors: dict[str, dict[str, Gdk.RGBA]] = {}
    for name, appearances in document.items():
        colors[name] = {
            appearance: _parse_color(value)
            for appearance, value in appearances.items()
        }
    _series_cache[location] = colors
    return colors


def series_palette(style_manager: Adw.StyleManager | None = None) -> dict[int | None, Gdk.RGBA]:
    """The colours the chart draws with, resolved for the current theme.

    Index 1 is the accent colour of the style manager, so the first series
    follows the user's accent; 2 and 3 are amber and jade from
    ``data/series.json``, and ``None`` — the "other" series — is its grey.
    """
    if style_manager is None:
        style_manager = Adw.StyleManager.get_default()
    colors = load_series_colors()
    appearance = "dark" if style_manager.get_dark() else "light"
    return {
        1: style_manager.get_accent_color_rgba(),
        2: colors["amber"][appearance],
        3: colors["jade"][appearance],
        None: colors["other"][appearance],
    }


def _with_alpha(color: Gdk.RGBA, alpha: float) -> Gdk.RGBA:
    result = color.copy()
    result.alpha = color.alpha * alpha
    return result


def _append_text(
    snapshot: Gtk.Snapshot, layout: Pango.Layout, color: Gdk.RGBA, x: float, y: float
) -> None:
    """Draw ``layout`` at ``x``, ``y``; `Gtk.Snapshot.append_layout` has no offsets."""
    snapshot.save()
    snapshot.translate(Graphene.Point().init(x, y))
    snapshot.append_layout(layout, color)
    snapshot.restore()


def _is_light(color: Gdk.RGBA) -> bool:
    luminance = 0.2126 * color.red + 0.7152 * color.green + 0.0722 * color.blue
    return luminance > 0.6


# --- the connection banner ------------------------------------------------


def connection_banner_title(state: str) -> str | None:
    """The sentence the connection banner shows for ``state``."""
    if state == "connecting":
        return _("Connecting…")
    if state == "reconnecting":
        return _("Reconnecting…")
    if state == "disconnected":
        return _("Disconnected")
    return None


class ConnectionBanner(Gtk.Box):
    """The `Adw.Banner` that reports the state of the link to the service.

    ``Adw.Banner`` is a final type, so this is the box that carries one: a
    page appends it like any other widget and drives it with `set_state`.
    The banner stays hidden while the link is fine; ``connecting``,
    ``reconnecting`` and ``disconnected`` each have their own sentence.
    """

    def __init__(self) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.banner = Adw.Banner()
        self.banner.set_revealed(False)
        self.append(self.banner)

    @property
    def revealed(self) -> bool:
        """Whether the banner is on screen."""
        return self.banner.get_revealed()

    @property
    def title(self) -> str:
        """The sentence the banner currently carries."""
        return self.banner.get_title()

    def set_state(self, state: str) -> None:
        """Show the sentence of ``state``, or hide the banner when there is none."""
        title = connection_banner_title(state)
        if title is None:
            self.banner.set_revealed(False)
            return
        self.banner.set_title(title)
        self.banner.set_revealed(True)


# --- the five state data container ----------------------------------------


class DataView(Gtk.Box):
    """A container that shows exactly one of five states at a time.

    The states are ``loading``, ``content``, ``empty``, ``error`` and
    ``unavailable``. The content widget belongs to the caller and is shown
    as it is; the other four are built and kept here, so switching back and
    forth neither rebuilds nor loses them. Switching crossfades the outgoing
    widget out and the incoming one in over 150 ms.

    The two states that crossfade live in two `Gtk.Revealer`s stacked in one
    `Gtk.Overlay`, and the one being shown alternates between them. Only the
    state being shown may answer the pointer and be read out, and `Gtk.Overlay`
    stacks its children in insertion order without any way to reorder them, so
    the view does not let that order decide: presenting a state makes its layer
    targetable (`Gtk.Widget.set_can_target(True)`) and takes the layer it
    replaces out of the hit test at once (`set_can_target(False)`), then hides
    that layer (`Gtk.Widget.set_visible(False)`) as soon as its fade out has
    finished, which is when `Gtk.Revealer:child-revealed` turns false. A hidden
    layer is neither hit nor read out, and the crossfade itself is untouched,
    because a layer only hides once its child is fully revealed-off. Showing a
    state unhides its layer first, then reveals the child. So a state that is
    leaving never takes a click that belongs to the state arriving, in either
    direction and whatever order the two layers happen to sit in.

    Loading reveals its parts on a timer: the spinner after 300 ms, a
    progress bar and a sentence after two seconds, a Cancel button after ten.
    Cancel calls the handler the caller installed, if any, and returns to the
    state the view was in before loading started, so a request that is given
    up on never leaves an empty box behind.
    """

    LOADING = "loading"
    CONTENT = "content"
    EMPTY = "empty"
    ERROR = "error"
    UNAVAILABLE = "unavailable"

    SPINNER_MS = 300
    PROGRESS_MS = 2_000
    CANCEL_MS = 10_000
    TRANSITION_MS = 150
    PULSE_MS = 300

    def __init__(self) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self._state = self.CONTENT
        self._restore_state = self.CONTENT
        self._front = 0
        self._timers: list[int] = []
        self._cancel_handler = None

        self._overlay = Gtk.Overlay()
        self._overlay.set_hexpand(True)
        self._overlay.set_vexpand(True)
        self.append(self._overlay)

        self._hosts: list[Gtk.Box] = []
        self._revealers: list[Gtk.Revealer] = []
        for index in (0, 1):
            revealer = Gtk.Revealer(
                transition_type=Gtk.RevealerTransitionType.CROSSFADE,
                transition_duration=self.TRANSITION_MS,
                reveal_child=False,
            )
            host = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            host.set_hexpand(True)
            host.set_vexpand(True)
            revealer.set_child(host)
            revealer.set_visible(False)
            revealer.connect("notify::child-revealed", self._on_child_revealed)
            if index == 0:
                self._overlay.set_child(revealer)
            else:
                self._overlay.add_overlay(revealer)
                self._overlay.set_measure_overlay(revealer, True)
            self._hosts.append(host)
            self._revealers.append(revealer)

        self._content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self._content.set_hexpand(True)
        self._content.set_vexpand(True)
        self._widgets: dict[str, Gtk.Widget] = {self.CONTENT: self._content}
        self._empty_page: Adw.StatusPage | None = None
        self._error_page: Adw.StatusPage | None = None
        self._error_retry: Gtk.Button | None = None
        self._retry_handler = None
        self._unavailable_page: Adw.StatusPage | None = None
        self._unavailable_button: Gtk.Button | None = None
        self._start_handler = None
        self._loading_page: Gtk.Box | None = None
        self._spinner_revealer: Gtk.Revealer | None = None
        self._progress_revealer: Gtk.Revealer | None = None
        self._cancel_revealer: Gtk.Revealer | None = None
        self._progress_bar: Gtk.ProgressBar | None = None

    # -- the state ---------------------------------------------------------

    @property
    def state(self) -> str:
        """The state the view is in."""
        return self._state

    @property
    def spinner_visible(self) -> bool:
        """Whether the spinner of the loading state has been revealed."""
        return self._spinner_revealer is not None and self._spinner_revealer.get_reveal_child()

    @property
    def progress_visible(self) -> bool:
        """Whether the progress bar of the loading state has been revealed."""
        return (
            self._progress_revealer is not None
            and self._progress_revealer.get_reveal_child()
        )

    @property
    def cancel_visible(self) -> bool:
        """Whether the Cancel button of the loading state has been revealed."""
        return self._cancel_revealer is not None and self._cancel_revealer.get_reveal_child()

    @property
    def empty_page(self) -> Adw.StatusPage | None:
        """The status page of the empty state, once it has been built."""
        return self._empty_page

    @property
    def error_page(self) -> Adw.StatusPage | None:
        """The status page of the error state, once it has been built."""
        return self._error_page

    @property
    def unavailable_page(self) -> Adw.StatusPage | None:
        """The status page of the unavailable state, once it has been built."""
        return self._unavailable_page

    def set_state(self, state: str) -> None:
        """Switch to ``state``, building its widget the first time."""
        if state == self.LOADING:
            self.load()
            return
        self._stop_timers()
        if self._state == self.LOADING:
            self._hide_loading_parts()
        if state != self._state or self._current_host_child() is not self._widget(state):
            self._state = state
            self._restore_state = state
            self._present(self._widget(state))

    def load(self) -> None:
        """Enter loading and start the spinner, progress and cancel timers."""
        if self._state != self.LOADING:
            self._restore_state = self._state
        self._state = self.LOADING
        self._stop_timers()
        page = self._loading_widget()
        self._hide_loading_parts()
        self._present(page)
        self._timers = [
            GLib.timeout_add(self.SPINNER_MS, self._reveal, self._spinner_revealer),
            GLib.timeout_add(self.PROGRESS_MS, self._reveal, self._progress_revealer),
            GLib.timeout_add(self.CANCEL_MS, self._reveal, self._cancel_revealer),
            GLib.timeout_add(self.PULSE_MS, self._pulse_progress),
        ]

    def _pulse_progress(self) -> bool:
        self._progress_bar.pulse()
        return True

    def _reveal(self, revealer: Gtk.Revealer) -> bool:
        revealer.set_reveal_child(True)
        return False

    def _hide_loading_parts(self) -> None:
        for revealer in (
            self._spinner_revealer,
            self._progress_revealer,
            self._cancel_revealer,
        ):
            if revealer is not None:
                revealer.set_reveal_child(False)

    def _stop_timers(self) -> None:
        context = GLib.MainContext.default()
        for timer in self._timers:
            if context.find_source_by_id(timer) is not None:
                GLib.source_remove(timer)
        self._timers = []

    def set_cancel_handler(self, handler) -> None:
        """Run ``handler`` when the user gives up on a slow request."""
        self._cancel_handler = handler

    def _cancel(self, button: Gtk.Button) -> None:
        if self._cancel_handler is not None:
            self._cancel_handler()
        self.set_state(self._restore_state)

    # -- the content and the status pages ---------------------------------

    def set_content(self, widget: Gtk.Widget) -> None:
        """Show ``widget`` as the content and switch to the content state."""
        child = self._content.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            self._content.remove(child)
            child = following
        self._content.append(widget)
        self.set_state(self.CONTENT)

    def set_empty(self, title: str, description: str) -> None:
        """Set the text of the empty state."""
        page = self._empty_widget()
        page.set_title(title)
        page.set_description(description)

    def set_error(self, title: str, description: str, on_retry) -> None:
        """Set the text and the retry handler of the error state."""
        page = self._error_widget()
        page.set_title(title)
        page.set_description(description)
        self._retry_handler = on_retry

    def set_unavailable(self, title: str, description: str) -> None:
        """Set the text of the unavailable state."""
        page = self._unavailable_widget()
        page.set_title(title)
        page.set_description(description)

    def set_start_handler(self, handler) -> None:
        """Run ``handler`` when Start Service is pressed."""
        self._start_handler = handler

    def _status_page(self, icon_name: str) -> Adw.StatusPage:
        page = Adw.StatusPage()
        page.set_icon_name(icon_name)
        page.set_hexpand(True)
        page.set_vexpand(True)
        return page

    def _tighten_status(self, page: Adw.StatusPage) -> None:
        """Set the vertical rhythm of a status page to the numbers of the design.

        The style spaces the icon, the title, the description and the button
        of the page by one step; the design puts the title 36 under the icon,
        the description 21 under the title and the button 28 under the
        description, which is four between the lines plus a margin on the
        lines below the icon.
        """
        box = page.get_first_child()
        if not isinstance(box, Gtk.Box):
            return
        box.set_spacing(4)
        labels = []
        child = box.get_first_child()
        while child is not None:
            if isinstance(child, Gtk.Label):
                labels.append(child)
            child = child.get_next_sibling()
        if len(labels) > 1:
            labels[-1].set_margin_top(18)
        button = page.get_child()
        if button is not None:
            button.set_margin_top(6)

    def _centered_button(self, label: str) -> Gtk.Button:
        button = Gtk.Button(label=label)
        button.add_css_class("pill")
        button.add_css_class("suggested-action")
        button.set_halign(Gtk.Align.CENTER)
        return button

    def _empty_widget(self) -> Adw.StatusPage:
        if self._empty_page is None:
            page = self._status_page("view-grid-symbolic")
            page.set_title(_("Nothing is running yet"))
            page.set_description(_("Programs appear here once they start."))
            self._tighten_status(page)
            self._empty_page = page
            self._widgets[self.EMPTY] = page
        return self._empty_page

    def _error_widget(self) -> Adw.StatusPage:
        if self._error_page is None:
            page = self._status_page("dialog-error-symbolic")
            page.set_title(_("Can't read the workload list"))
            retry = self._centered_button(_("Retry"))
            retry.connect("clicked", self._on_retry)
            page.set_child(retry)
            self._tighten_status(page)
            self._error_page = page
            self._error_retry = retry
            self._widgets[self.ERROR] = page
        return self._error_page

    def _on_retry(self, button: Gtk.Button) -> None:
        if self._retry_handler is not None:
            self._retry_handler()

    def _unavailable_widget(self) -> Adw.StatusPage:
        if self._unavailable_page is None:
            page = self._status_page("system-run-symbolic")
            page.set_title(_("Workload identification is not running"))
            page.set_description(
                _(
                    "Once it starts, this window shows what the system is doing. "
                    "Your apps are not affected."
                )
            )
            button = self._centered_button(_("Start Service"))
            button.connect("clicked", self._on_start_service)
            page.set_child(button)
            self._tighten_status(page)
            self._unavailable_page = page
            self._unavailable_button = button
            self._widgets[self.UNAVAILABLE] = page
        return self._unavailable_page

    def _on_start_service(self, button: Gtk.Button) -> None:
        if self._start_handler is not None:
            self._start_handler()

    def _loading_widget(self) -> Gtk.Box:
        if self._loading_page is not None:
            return self._loading_page
        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        page.set_hexpand(True)
        page.set_vexpand(True)
        page.set_valign(Gtk.Align.CENTER)
        page.set_spacing(12)

        spinner = Adw.Spinner()
        spinner.set_halign(Gtk.Align.CENTER)
        self._spinner_revealer = Gtk.Revealer(
            transition_type=Gtk.RevealerTransitionType.CROSSFADE,
            transition_duration=self.TRANSITION_MS,
            reveal_child=False,
        )
        self._spinner_revealer.set_child(spinner)
        page.append(self._spinner_revealer)

        progress = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        progress.set_halign(Gtk.Align.CENTER)
        progress.set_spacing(6)
        bar = Gtk.ProgressBar()
        bar.set_size_request(240, -1)
        bar.set_pulse_step(0.1)
        self._progress_bar = bar
        caption = Gtk.Label(label=_("Still waiting for the service"))
        caption.add_css_class("caption")
        caption.add_css_class("dimmed")
        progress.append(bar)
        progress.append(caption)
        self._progress_revealer = Gtk.Revealer(
            transition_type=Gtk.RevealerTransitionType.CROSSFADE,
            transition_duration=self.TRANSITION_MS,
            reveal_child=False,
        )
        self._progress_revealer.set_child(progress)
        page.append(self._progress_revealer)

        cancel = Gtk.Button(label=_("Cancel"))
        cancel.set_halign(Gtk.Align.CENTER)
        cancel.add_css_class("flat")
        cancel.connect("clicked", self._cancel)
        self._cancel_revealer = Gtk.Revealer(
            transition_type=Gtk.RevealerTransitionType.CROSSFADE,
            transition_duration=self.TRANSITION_MS,
            reveal_child=False,
        )
        self._cancel_revealer.set_child(cancel)
        page.append(self._cancel_revealer)

        self._loading_page = page
        self._widgets[self.LOADING] = page
        return page

    def _widget(self, state: str) -> Gtk.Widget:
        if state == self.CONTENT:
            return self._content
        if state == self.EMPTY:
            return self._empty_widget()
        if state == self.ERROR:
            return self._error_widget()
        if state == self.UNAVAILABLE:
            return self._unavailable_widget()
        return self._loading_widget()

    def _current_host_child(self) -> Gtk.Widget | None:
        return self._hosts[self._front].get_first_child()

    def _on_child_revealed(self, revealer: Gtk.Revealer, _pspec) -> None:
        """Take a layer that has finished fading out out of the picture.

        A hidden widget is not hit by the pointer and is not in the
        accessibility tree; the layer is shown again by `_present` before its
        child is revealed, so nothing visible is ever hidden for long.
        """
        if not revealer.get_child_revealed():
            revealer.set_visible(False)

    def _present(self, widget: Gtk.Widget) -> None:
        if self._current_host_child() is widget:
            return
        incoming = self._revealers[1 - self._front]
        outgoing = self._revealers[self._front]
        target = self._hosts[1 - self._front]
        stale = target.get_first_child()
        while stale is not None:
            following = stale.get_next_sibling()
            target.remove(stale)
            stale = following
        if widget.get_parent() is not None:
            widget.get_parent().remove(widget)
        target.append(widget)
        outgoing.set_can_target(False)
        incoming.set_visible(True)
        incoming.set_can_target(True)
        incoming.set_reveal_child(True)
        outgoing.set_reveal_child(False)
        self._front = 1 - self._front


# --- small building blocks ------------------------------------------------


class ColorDot(Gtk.DrawingArea):
    """A small filled circle that carries a colour and an accessible name.

    Used by the chart legend and, in the next pages, by rows that show the
    series colour of a scene. The drawing is a plain circle; the color has to
    be set with `set_color`, which can happen before or after the first
    frame.
    """

    SIZE = 12

    def __init__(self, color: Gdk.RGBA | None = None, label: str | None = None) -> None:
        super().__init__()
        self.set_content_width(self.SIZE)
        self.set_content_height(self.SIZE)
        self.set_valign(Gtk.Align.CENTER)
        self.set_accessible_role(Gtk.AccessibleRole.IMG)
        self._color = color if color is not None else Gdk.RGBA()
        self.label = label or ""
        self.set_draw_func(self._draw)
        if self.label:
            self.update_property([Gtk.AccessibleProperty.LABEL], [self.label])

    def set_color(self, color: Gdk.RGBA, label: str | None = None) -> None:
        """Set the fill colour, and optionally the accessible name."""
        self._color = color
        if label is not None:
            self.label = label
            self.update_property([Gtk.AccessibleProperty.LABEL], [label])
        self.queue_draw()

    def _draw(self, area: Gtk.DrawingArea, context, width: int, height: int) -> None:
        radius = min(width, height) / 2
        context.set_source_rgba(
            self._color.red, self._color.green, self._color.blue, self._color.alpha
        )
        context.arc(width / 2, height / 2, radius, 0.0, 6.283185307179586)
        context.fill()


class StatCell(Gtk.Box):
    """One cell of the need strip: a caption and a value."""

    def __init__(self, caption: str = "") -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.set_hexpand(True)
        # The design keeps the ink of the value eight below the ink of the
        # caption. The two line boxes already carry five of those pixels in
        # their own leading, so the cell adds none of its own; the value then
        # carries six pixels under it, which keeps the strip near its designed
        # height between the two hairlines.
        self.set_spacing(0)
        self.caption_label = Gtk.Label(label=caption, xalign=0)
        self.caption_label.add_css_class("caption")
        self.caption_label.add_css_class("dimmed")
        self.value_label = Gtk.Label(label="", xalign=0)
        self.value_label.add_css_class("title-2")
        self.value_label.add_css_class("numeric")
        self.value_label.set_margin_bottom(6)
        self.append(self.caption_label)
        self.append(self.value_label)

    def set_value(self, value: str) -> None:
        """Set the value of the cell."""
        self.value_label.set_label(value)


class NeedStrip(Gtk.Grid):
    """The three needs of one subject — CPU, disk and memory — as a ruled strip.

    The design draws this block without a card: one hairline above the three
    cells, one below them and one between neighbouring cells. The grid makes
    its three columns equally wide, so the two vertical rules land exactly on
    the first and the second third of the strip; the first cell starts at the
    left edge of the body and the others are inset by a step of the spacing
    scale, which keeps every caption and value clear of the rules.
    """

    def __init__(self) -> None:
        super().__init__()
        self.set_column_homogeneous(True)
        self.cpu = StatCell(_("CPU"))
        self.disk = StatCell(_("Disk"))
        self.memory = StatCell(_("Memory"))
        top = Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL)
        top.set_hexpand(True)
        self.attach(top, 0, 0, 3, 1)
        for index, cell in enumerate((self.cpu, self.disk, self.memory)):
            row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
            if index:
                row.append(Gtk.Separator(orientation=Gtk.Orientation.VERTICAL))
            padding = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            padding.set_hexpand(True)
            padding.set_margin_top(12)
            padding.set_margin_bottom(12)
            padding.set_margin_start(0 if index == 0 else 18)
            padding.set_margin_end(18 if index < 2 else 0)
            padding.append(cell)
            row.append(padding)
            self.attach(row, index, 1, 1, 1)
        bottom = Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL)
        bottom.set_hexpand(True)
        self.attach(bottom, 0, 2, 3, 1)

    def set_needs(self, cpu: str, disk: str, memory: str) -> None:
        """Set the three values, as already formatted lane names."""
        self.cpu.set_value(cpu)
        self.disk.set_value(disk)
        self.memory.set_value(memory)


class ConfidenceMeter(Gtk.Box):
    """The confidence of one evidence row: a level bar and a percentage.

    The bar carries the `accent` style class and is one run of the accent
    colour, which is how the design draws a confidence: a share of the same
    colour the chart uses, never a verdict colour. libadwaita paints the
    blocks above the high offset in the success colour, the blocks below the
    low offset in the warning colour and a bar at its maximum entirely in the
    success colour, so both offsets sit at the ends of the scale and the top
    hundredth of the bar stays unfilled.
    """

    FULL = 0.995

    def __init__(self) -> None:
        super().__init__(orientation=Gtk.Orientation.HORIZONTAL)
        self.set_spacing(6)
        self.set_valign(Gtk.Align.CENTER)
        self.bar = Gtk.LevelBar()
        self.bar.add_css_class("accent")
        self.bar.set_min_value(0.0)
        self.bar.set_max_value(1.0)
        self.bar.add_offset_value(Gtk.LEVEL_BAR_OFFSET_LOW, 0.0)
        self.bar.add_offset_value(Gtk.LEVEL_BAR_OFFSET_HIGH, 1.0)
        self.bar.set_value(0.0)
        self.bar.set_size_request(64, -1)
        self.bar.set_valign(Gtk.Align.CENTER)
        self.label = Gtk.Label(label="", xalign=1)
        self.label.add_css_class("numeric")
        self.label.set_width_chars(4)
        self.append(self.bar)
        self.append(self.label)

    def set_confidence(self, confidence: float, text: str) -> None:
        """Set the bar and the percentage text."""
        value = min(self.FULL, max(0.0, confidence))
        self.bar.set_value(value)
        self.label.set_label(text)


# --- the chart ------------------------------------------------------------


class Timeline(Gtk.Widget):
    """The past hour as a self-drawn chart.

    A fixed label column, one track per row, rounded blocks per scenario
    interval and a wall clock axis: the geometry follows the design — 128
    for the label column, 38 per subject row, 58 for the system track with
    four more below it, and 22 for the axis — and the segment coordinates
    come from `timeline.Segment`, which normalises them to the window.

    A block of a subject that had the focus is drawn opaque, everything else
    at 30% alpha; time without a recognized scenario uses the dimmed
    foreground colour, which reads as absence rather than as another series.
    Clicking a subject row calls the callback with its unit. Hovering shows a
    `Gtk.Popover` naming the moment and what was running then.

    The bubble follows the pointer: it hangs `POPOVER_GAP` below it with its
    centre on it, flips above it when the window has no room below, and is
    moved along both axes until it lies inside the allocation of the toplevel
    window. Nothing in that contract assumes where the widget sits in the
    window; the bounds of the two come from `Gtk.Widget.compute_bounds`.

    GTK steers an arrowless popover by a rectangle rather than by the pointer,
    and it anchors the bubble to that rectangle (`create_popup_layout` in the
    popover of GTK 4.24.1): with ``position`` set to ``BOTTOM`` the north edge
    of the visible panel sits on the south edge of the rectangle, with
    ``TOP`` the south edge of the panel sits on the north edge of the
    rectangle, and across the panel is centred on the rectangle since the
    popover is filled horizontally. The shadow of the panel is handed to
    `Gdk.PopupLayout` on the side, through
    `Gdk.PopupLayout.set_shadow_width`, and takes no part in the anchoring.

    Those edges are the edges of the visible panel, not of the popover node.
    The panel is the content widget of the bubble — the CSS node ``contents``,
    which is the parent of `Gtk.Popover.get_child` — while the node is the
    panel plus one pixel of shadow on each side. The difference was read off
    the pixels of a running window at scale 1: a bubble whose content box is
    215 by 58, its margins included, has a panel of 255 by 86 and a node of
    257 by 88. `Timeline` therefore measures the content widget, which brings
    its own padding and the margins of the box along, and never the popover.

    The rule above is what the code follows. How far the panel actually lands
    from the rectangle depends on the backend, and was measured in pixels on
    both. On a GNOME session (``mutter``, Wayland, read off a screenshot of the
    screen), with the rectangle one pixel wide, the centre of the panel lands
    on the centre of the rectangle — the pointer — to within a pixel, and the
    anchored edge of the panel on the anchored edge of the rectangle: this is
    the rule, and it is what the product runs on. Under Xvfb (the X11 backend,
    reading back the bounds of the panel in the window) GDK puts the very
    same panel four pixels to the right of the place the rule asks for,
    and five pixels below it when the bubble hangs below the pointer, three
    when it hangs above. That offset belongs to the backend and cannot be
    steered away through the rectangle, so `_popover_placement` keeps
    `POPOVER_SLACK` free at the far edges of the window — enough to hold the
    shifted panel inside it — and the tests assert against the offset rather
    than around it.

    The whole widget is one image to assistive technology: its role is
    ``img`` and its label is `timeline.summary` of the chart it shows.
    """

    LABEL_WIDTH = 128
    ROW_HEIGHT = 38
    SYSTEM_HEIGHT = 58
    # The design keeps four pixels between the system track and the first
    # subject, so a subject track never touches the scene band above it.
    SYSTEM_GAP = 4
    AXIS_HEIGHT = 22
    TRACK_INSET = 0
    # The bubble hangs POPOVER_GAP below the pointer, the distance the eye
    # reads. POPOVER_SLACK is what the placement keeps free between the far
    # edges of the bubble and the far edges of the window: it covers the pixel
    # of rounding the anchoring does plus the offset the X11 backend adds to
    # the panel, four pixels across and up to five down, so that the panel that
    # is really drawn still ends up inside the window.
    POPOVER_GAP = 5
    POPOVER_SLACK = 8

    def __init__(self) -> None:
        super().__init__()
        self.set_accessible_role(Gtk.AccessibleRole.IMG)
        self.set_hexpand(True)
        self.label = ""
        self._timeline: timeline_module.Timeline | None = None
        self._now_ms = 0
        self._formatter = None
        self._on_activated = None
        self._popover: Gtk.Popover | None = None
        self._popover_box: Gtk.Box | None = None

        motion = Gtk.EventControllerMotion()
        motion.connect("motion", self._on_motion)
        motion.connect("leave", self._on_leave)
        self.add_controller(motion)
        click = Gtk.GestureClick()
        click.connect("released", self._on_released)
        self.add_controller(click)

    # -- what it draws -----------------------------------------------------

    def set_formatter(self, formatter) -> None:
        """Set the formatter used for the axis and the popover."""
        self._formatter = formatter

    def set_activated_callback(self, callback) -> None:
        """Call ``callback(unit)`` when a subject row is clicked."""
        self._on_activated = callback

    def set_timeline(self, chart: timeline_module.Timeline, now_ms: int) -> None:
        """Show ``chart``, whose right edge is ``now_ms``."""
        self._timeline = chart
        self._now_ms = now_ms
        self.label = timeline_module.summary(chart, self._formatter, catalogue)
        self.update_property([Gtk.AccessibleProperty.LABEL], [self.label])
        self.queue_resize()
        self.queue_draw()

    @property
    def timeline(self) -> timeline_module.Timeline | None:
        """The chart the widget draws, or ``None`` before the first update."""
        return self._timeline

    def do_measure(self, orientation: Gtk.Orientation, for_size: int):
        if orientation == Gtk.Orientation.HORIZONTAL:
            return (self.LABEL_WIDTH + 120, self.LABEL_WIDTH + 600, -1, -1)
        return (self._height(), self._height(), -1, -1)

    def _rows(self) -> tuple:
        """The rows to draw: the system track only when it carries a scene."""
        if self._timeline is None:
            return ()
        rows = self._timeline.rows
        if rows and rows[0].unit is None and not rows[0].segments:
            return rows[1:]
        return rows

    def _row_height(self, row) -> float:
        return self.SYSTEM_HEIGHT if row.unit is None else self.ROW_HEIGHT

    def _layout(self) -> list[tuple]:
        """Every row with the top it starts at, the system gap included."""
        placed = []
        top = 0.0
        rows = self._rows()
        for index, row in enumerate(rows):
            height = self._row_height(row)
            placed.append((row, top, height))
            top += height
            if row.unit is None and index + 1 < len(rows):
                top += self.SYSTEM_GAP
        return placed

    def _height(self) -> int:
        placed = self._layout()
        body = placed[-1][1] + placed[-1][2] if placed else 0
        return int(body) + self.TRACK_INSET + self.AXIS_HEIGHT

    def do_snapshot(self, snapshot: Gtk.Snapshot) -> None:
        chart = self._timeline
        if chart is None:
            return
        width = self.get_width()
        height = self.get_height()
        palette = series_palette()
        foreground = self.get_color()
        dimmed = _with_alpha(foreground, 0.55)
        track_left = float(self.LABEL_WIDTH)
        track_width = max(1.0, float(width) - track_left)
        y = 0.0
        for row, top, row_height in self._layout():
            self._draw_row(
                snapshot,
                row,
                top,
                row_height,
                track_left,
                track_width,
                foreground,
                dimmed,
                palette,
            )
            y = top + row_height
        y += self.TRACK_INSET
        self._draw_axis(snapshot, chart, y, track_left, track_width, dimmed)

    def _draw_row(
        self,
        snapshot: Gtk.Snapshot,
        row: timeline_module.TimelineRow,
        top: float,
        row_height: float,
        track_left: float,
        track_width: float,
        foreground: Gdk.RGBA,
        dimmed: Gdk.RGBA,
        palette: dict,
    ) -> None:
        layout = self.create_pango_layout(row.name)
        layout.set_single_paragraph_mode(True)
        layout.set_ellipsize(Pango.EllipsizeMode.END)
        layout.set_width(max(1, self.LABEL_WIDTH - 12) * Pango.SCALE)
        if row.unit is not None:
            attributes = Pango.AttrList()
            attributes.insert(Pango.attr_weight_new(Pango.Weight.BOLD))
            layout.set_attributes(attributes)
        text_height = layout.get_pixel_size()[1]
        _append_text(
            snapshot,
            layout,
            dimmed if row.unit is None else foreground,
            6,
            top + (row_height - text_height) / 2,
        )

        line = Graphene.Rect().init(
            track_left, top + row_height / 2 - 0.5, track_width, 1
        )
        snapshot.append_color(_with_alpha(foreground, 0.15), line)

        block_height = row_height - 12
        block_top = top + 6
        for segment in row.segments:
            if segment.series is None:
                base = _with_alpha(foreground, 0.55)
            else:
                base = palette[segment.series]
            color = base if segment.focused else _with_alpha(base, 0.3)
            left = track_left + segment.x * track_width
            block_width = max(2.0, segment.width * track_width)
            rect = Graphene.Rect().init(left, block_top, block_width, block_height)
            rounded = Gsk.RoundedRect()
            rounded.init_from_rect(rect, 10.0 if row.unit is None else 5.0)
            snapshot.push_rounded_clip(rounded)
            snapshot.append_color(color, rect)
            snapshot.pop()
            if segment.label is None:
                continue
            text = self.create_pango_layout(segment.label)
            text.set_single_paragraph_mode(True)
            if text.get_pixel_size()[0] + 18 > block_width:
                continue
            text_color = (
                Gdk.RGBA(red=0.06, green=0.06, blue=0.07, alpha=1.0)
                if segment.focused and _is_light(palette[segment.series])
                else Gdk.RGBA(red=1.0, green=1.0, blue=1.0, alpha=1.0)
                if segment.focused
                else foreground
            )
            text_height = text.get_pixel_size()[1]
            _append_text(
                snapshot,
                text,
                text_color,
                left + 9,
                block_top + (block_height - text_height) / 2,
            )

    def _draw_axis(
        self,
        snapshot: Gtk.Snapshot,
        chart: timeline_module.Timeline,
        top: float,
        track_left: float,
        track_width: float,
        dimmed: Gdk.RGBA,
    ) -> None:
        for tick in chart.ticks:
            layout = self.create_pango_layout(tick.label)
            layout.set_single_paragraph_mode(True)
            text_width = layout.get_pixel_size()[0]
            x = track_left + tick.x * track_width
            if tick.x <= 0.0:
                offset = x
            elif tick.x >= 1.0:
                offset = x - text_width
            else:
                offset = x - text_width / 2
            _append_text(snapshot, layout, dimmed, offset, top + 4)

    # -- pointing and clicking --------------------------------------------

    def _row_at(self, y: float):
        placed = self._layout()
        if not placed:
            return None
        for row, top, height in placed:
            if top <= y < top + height:
                return row, top, height
        return None

    def _ratio_at(self, x: float) -> float | None:
        track_width = self.get_width() - self.LABEL_WIDTH
        if track_width <= 0:
            return None
        ratio = (x - self.LABEL_WIDTH) / track_width
        if ratio < 0.0 or ratio > 1.0:
            return None
        return ratio

    def _on_motion(self, controller, x: float, y: float) -> None:
        if self._timeline is None:
            return
        ratio = self._ratio_at(x)
        found = self._row_at(y)
        if ratio is None or found is None:
            self._hide_popover()
            return
        self._show_popover(ratio, x, y)

    def _on_leave(self, controller) -> None:
        self._hide_popover()

    def _on_released(self, gesture, n_press: int, x: float, y: float) -> None:
        self._hide_popover()
        found = self._row_at(y)
        if found is None or x < self.LABEL_WIDTH:
            return
        row = found[0]
        if row.unit is not None and self._on_activated is not None:
            self._on_activated(row.unit)

    def _popover_widget(self) -> Gtk.Popover:
        if self._popover is None:
            popover = Gtk.Popover()
            popover.set_parent(self)
            popover.set_has_arrow(False)
            popover.set_autohide(False)
            popover.set_can_focus(False)
            box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            box.set_spacing(2)
            box.set_margin_top(6)
            box.set_margin_bottom(6)
            box.set_margin_start(12)
            box.set_margin_end(12)
            popover.set_child(box)
            self._popover = popover
            self._popover_box = box
        return self._popover

    def _show_popover(self, ratio: float, x: float, y: float) -> None:
        """Show what ran at ``ratio`` in a bubble steered to the pointer.

        The bubble is placed by hand because a compositor does not pull an
        arrowless popover back into the window: with the pointer six pixels
        above the bottom of the window the panel hangs out of it. The
        contract, in the coordinates of :class:`Timeline`, with ``(x, y)``
        the pointer:

        * it hangs below the pointer, `POPOVER_GAP` away from it, its
          horizontal centre on the pointer; it flips above the pointer when
          the window has no room for it below;
        * it is then moved along both axes until it lies inside the
          allocation of the toplevel window, `POPOVER_SLACK` short of the far
          edges, so it never reaches over the label column into the sidebar
          and never spills out of the window.

        GTK anchors such a popover to a rectangle it points to, one visible
        edge of the panel on one edge of the rectangle, and the panel is the
        content widget of the popover while the popover node is the panel plus
        a pixel of shadow on each side: the class docstring has the rule and
        the pixel measurements behind it. `rectangle` turns the wanted place
        of the panel into the one pixel rectangle that asks GTK for it, and
        `place` decides that place. The rectangle is filled in field by field:
        PyGObject ignores every keyword argument of a ``Gdk.Rectangle`` —
        ``Gdk.Rectangle(x=…, y=…, width=…, height=…)`` silently yields an all
        zero rectangle, which pins the bubble to the top left corner of the
        widget and makes it cover the first row of the chart.
        """
        chart = self._timeline
        if chart is None or self._formatter is None:
            return
        popover = self._popover_widget()
        box = self._popover_box
        child = box.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            box.remove(child)
            child = following

        start = self._now_ms - chart.window_ms
        moment = start + ratio * chart.window_ms
        time_label = Gtk.Label(label=self._formatter.clock(int(moment)), xalign=0)
        time_label.add_css_class("caption")
        time_label.add_css_class("numeric")
        time_label.add_css_class("dimmed")
        box.append(time_label)
        for row in self._rows():
            for segment in row.segments:
                if segment.start_ms <= moment < segment.end_ms:
                    text = row.name
                    if segment.label is not None:
                        text = f"{row.name} · {segment.label}"
                    if segment.focused:
                        text = f"{text} · {_('In front')}"
                    label = Gtk.Label(label=text, xalign=0)
                    box.append(label)
                    break
        width, height = self._popover_extent()
        left, top, above = self._popover_placement(x, y, width, height)
        popover.set_position(
            Gtk.PositionType.TOP if above else Gtk.PositionType.BOTTOM
        )
        popover.set_pointing_to(self.rectangle(left, top, width, height, above))
        popover.popup()

    def _popover_extent(self) -> tuple[float, float]:
        """The natural size of the visible panel of the bubble.

        Measured on the content widget of the popover — the CSS node
        ``contents``, which is the parent of the box — since that widget is
        what GTK anchors to the rectangle. The popover node around it adds a
        pixel of shadow per side, and the panel itself carries the padding of
        the popover and the margins of the box.
        """
        panel = self._popover_box.get_parent()
        width = panel.measure(Gtk.Orientation.HORIZONTAL, -1)[1]
        height = panel.measure(Gtk.Orientation.VERTICAL, width)[1]
        return float(width), float(height)

    @staticmethod
    def place(
        pointer_x: float,
        pointer_y: float,
        width: float,
        height: float,
        window_width: float,
        window_height: float,
    ) -> tuple[float, float, bool]:
        """Where the visible panel of ``width`` by ``height`` goes, and above.

        All arguments are in the coordinates of the window, and so is the
        answer, which is the top left corner of the panel. The panel hangs
        `POPOVER_GAP` below the pointer, centred on it, flips above the
        pointer when it does not fit below, and is pushed inside the window
        on both axes; `POPOVER_SLACK` stays free at the right and bottom edges
        for the offset the X11 backend puts on the drawn panel and for the
        rounding of the anchoring.
        """
        slack = Timeline.POPOVER_SLACK
        above = pointer_y + Timeline.POPOVER_GAP + height + slack > window_height
        left = float(round(pointer_x - width / 2))
        left = max(0.0, min(left, window_width - width - slack))
        if above:
            top = pointer_y - Timeline.POPOVER_GAP - height
        else:
            top = pointer_y + Timeline.POPOVER_GAP
        top = max(0.0, min(top, window_height - height - slack))
        return left, top, above

    @staticmethod
    def rectangle(
        left: float,
        top: float,
        width: float,
        height: float,
        above: bool,
    ) -> Gdk.Rectangle:
        """The one pixel rectangle that steers the panel to ``(left, top)``.

        ``left`` and ``top`` are the top left corner of the visible panel in
        the coordinates of the widget, the space the rectangle points in.
        Since GTK anchors one edge of the panel to one edge of the rectangle,
        the rectangle is one pixel high and stands for the edge the panel
        hangs from: the panel hangs below the rectangle with ``BOTTOM`` and
        above it with ``TOP``, so the rectangle lies on the north edge of the
        panel in the first case and on its south edge in the second. Across,
        the panel is centred on the rectangle, whose centre is half a pixel
        right of its origin.

        Built field by field, since PyGObject ignores keyword arguments of a
        boxed ``Gdk.Rectangle``.
        """
        rectangle = Gdk.Rectangle()
        rectangle.width = 1
        rectangle.height = 1
        rectangle.x = int(round(left + width / 2 - 0.5))
        if above:
            rectangle.y = int(round(top + height))
        else:
            rectangle.y = int(round(top - 1))
        return rectangle

    def _popover_placement(
        self, x: float, y: float, width: float, height: float
    ) -> tuple[float, float, bool]:
        """`place` for a pointer at ``(x, y)`` of the widget.

        The pointer arrives in the coordinates of the widget and the window is
        measured in its own, so the pointer is moved into the window through
        `Gtk.Widget.compute_bounds` and the answer is moved back.
        """
        window = self.get_root()
        _, bounds = self.compute_bounds(window)
        left, top, above = self.place(
            bounds.get_x() + x,
            bounds.get_y() + y,
            width,
            height,
            float(window.get_width()),
            float(window.get_height()),
        )
        return left - bounds.get_x(), top - bounds.get_y(), above

    def _hide_popover(self) -> None:
        if self._popover is not None and self._popover.get_visible():
            self._popover.popdown()
