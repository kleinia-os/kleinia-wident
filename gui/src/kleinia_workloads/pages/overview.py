# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The overview page: what the system is doing right now.

Three blocks, in the order of the design: the sentence that names the
current workload with the reason behind it, the needs of the program in
front, and the chart of the past hour with its legend. A banner above the
sentence says when the Shell extension that reports the focused window is
missing, because then the page cannot say which program is in use even
though every program is still identified on its own. A footnote says that
identification never changes scheduling.

The page loads four things at once — the system state, the history of the
last hour, the profile of the focused subject and the attention every live
subject reports — on a worker thread, and renders them when they arrive. The
backend's ``changed`` signal is the only thing that triggers a reload; the
one-second timer of the window only moves the right edge of the chart and the
"last updated" line forward, so the chart keeps sliding towards the present
without asking the service again.
"""

from __future__ import annotations

import time
from dataclasses import replace

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk

from .. import catalogue, names, timeline as timeline_module
from ..backend import BackendError
from ..i18n import _
from ..widgets import ColorDot, NeedStrip, Timeline
from . import Page

__all__ = ["OverviewPage"]


class OverviewPage(Page):
    """The page that answers "what is the system doing"."""

    name = "overview"
    title = "Overview"
    icon_name = "view-grid-symbolic"

    def __init__(self) -> None:
        super().__init__()
        self._system = None
        self._history = None
        self._profile = None
        self._attention: dict[str, str] = {}
        self._names: dict[str, str] = {}
        self._anchor_ms = 0
        self._anchor_monotonic = 0.0

    # -- the page ----------------------------------------------------------

    def build(self) -> None:
        self.body.set_margin_top(12)
        # The Evidence button is a flat button whose padding hangs past the
        # content edge, the way the design puts its label flush with the edge.
        # The body therefore ends half a step before the edge and every block
        # that ends on the edge carries the other half; the needs header,
        # which holds the button, carries none.
        self.body.set_margin_end(12)
        self.headline = Gtk.Label(xalign=0)
        self.headline.add_css_class("title-1")
        self.headline.set_wrap(True)
        self.headline.set_hexpand(True)
        self.subtitle = Gtk.Label(xalign=0)
        self.subtitle.add_css_class("body")
        self.subtitle.add_css_class("dimmed")
        self.subtitle.set_wrap(True)
        self.subtitle.set_hexpand(True)
        title_block = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        title_block.set_spacing(6)
        title_block.append(self.headline)
        title_block.append(self.subtitle)
        self.body.append(title_block)

        self.focus_banner = Adw.Banner(
            title=_(
                "The scheduler manager's Shell extension is not enabled — "
                "Workload identification relies on it to know which window is in front"
            ),
            button_label=_("Open Extensions"),
        )
        self.focus_banner.set_revealed(False)
        self.focus_banner.connect("button-clicked", self._open_extensions)
        self.body.append(self.focus_banner)

        self.needs_heading = Gtk.Label(xalign=0)
        self.needs_heading.add_css_class("heading")
        self.needs_heading.set_hexpand(True)
        self.evidence_button = Gtk.Button(label=_("Evidence"))
        self.evidence_button.add_css_class("flat")
        self.evidence_button.connect("clicked", self._show_evidence)
        needs_header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        needs_header.set_spacing(12)
        needs_header.append(self.needs_heading)
        needs_header.append(self.evidence_button)
        self.need_strip = NeedStrip()
        self.needs_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.needs_box.set_spacing(18)
        self.needs_box.append(needs_header)
        self.needs_box.append(self.need_strip)
        self.body.append(self.needs_box)

        self.timeline_heading = Gtk.Label(label=_("Past hour"), xalign=0)
        self.timeline_heading.add_css_class("heading")
        self.timeline_heading.set_hexpand(True)
        self.legend = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        self.legend.set_spacing(12)
        self.legend_in_front = ColorDot(label=_("In front"))
        self.legend_background = ColorDot(label=_("In the background"))
        for dot, text in (
            (self.legend_in_front, _("In front")),
            (self.legend_background, _("In the background")),
        ):
            item = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
            item.set_spacing(6)
            label = Gtk.Label(label=text, xalign=0)
            label.add_css_class("caption")
            label.add_css_class("dimmed")
            item.append(dot)
            item.append(label)
            self.legend.append(item)
        timeline_header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        timeline_header.set_spacing(12)
        timeline_header.append(self.timeline_heading)
        timeline_header.append(self.legend)
        self.timeline_widget = Timeline()
        self.timeline_widget.set_formatter(self.ctx.formatter)
        self.timeline_widget.set_activated_callback(self.open_detail)
        self.timeline_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.timeline_box.set_spacing(18)
        self.timeline_box.append(timeline_header)
        self.timeline_box.append(self.timeline_widget)
        self.body.append(self.timeline_box)

        self.footnote = Gtk.Label(
            label=_(
                "Workload identification only tells what the system is doing; "
                "it never switches scheduling policies."
            ),
            xalign=0,
        )
        self.footnote.add_css_class("caption")
        self.footnote.add_css_class("dimmed")
        self.footnote.set_wrap(True)
        self.footnote.set_hexpand(True)
        self.body.append(self.footnote)

        for block in (
            title_block,
            self.focus_banner,
            self.need_strip,
            self.timeline_box,
            self.footnote,
            self.status_label,
        ):
            block.set_margin_end(12)
        # Two pixels more than the block spacing above the chart: the chart
        # then starts 30 below the heading, as the design spaces it.
        self.timeline_widget.set_margin_top(2)

    # -- data --------------------------------------------------------------

    def fetch(self):
        """Read the system state, the history and what each subject needs.

        Besides the profile of the subject in front, the page asks every live
        subject of the history for its profile: their attention states are what
        orders the rows of the chart, and only the profiles can tell "visible"
        from "background". A subject without a readable profile — one that has
        already ended, or one the service cannot describe — simply stays out
        of the table and lands in the last group of the chart.

        Each profile read this way also gives the name of its subject, keyed
        by unit and returned with the rest. The history names a subject after
        the identity it had when the daemon first saw it, which for a service
        the daemon starts on demand is the executor that replaced itself with
        the program a moment later; the profile names the program that is
        running now. The chart takes the profile's name, the same one the
        table and the heading use.
        """
        backend = self.ctx.backend
        state = backend.system_state()
        history = backend.history()
        profile = None
        if state.focus is not None:
            try:
                profile = backend.profile(state.focus)
            except BackendError:
                profile = None
        attention: dict[str, str] = {}
        names_by_unit: dict[str, str] = {}
        for subject in history.subjects:
            if not subject.live:
                continue
            try:
                if profile is not None and profile.unit == subject.unit:
                    subject_profile = profile
                else:
                    subject_profile = backend.profile(subject.unit)
            except BackendError:
                continue
            attention[subject.unit] = subject_profile.attention.state
            names_by_unit[subject.unit] = self.ctx.display_name(subject_profile)
        return state, history, profile, attention, names_by_unit

    def render(self, data) -> None:
        """Show what `fetch` returned, keeping the names of earlier subjects.

        The names a fetch reports replace the ones known for those units, and
        a unit this fetch did not mention keeps the name it last had: a
        subject that has ended is still called by the name it carried while
        it ran, rather than falling back to the identity the history froze
        when it first appeared.
        """
        state, history, profile, attention, names_by_unit = data
        self._system = state
        self._history = history
        self._profile = profile
        self._attention = attention
        self._names.update(names_by_unit)
        self._anchor_ms = history.now_ms
        self._anchor_monotonic = time.monotonic()
        if state.subjects == 0:
            self.view.set_empty(
                _("Nothing is running yet"), _("Programs appear here once they start.")
            )
            self.view.set_state(self.view.EMPTY)
            return
        self._render_blocks()
        self.view.set_state(self.view.CONTENT)

    def now_ms(self) -> int:
        """The right edge of the chart: the snapshot plus the time since."""
        if self._anchor_ms == 0:
            return int(time.time() * 1000)
        elapsed = (time.monotonic() - self._anchor_monotonic) * 1000
        return self._anchor_ms + int(elapsed)

    def tick(self) -> None:
        super().tick()
        if self._history is not None:
            self._refresh_timeline()

    # -- rendering ---------------------------------------------------------

    def _focus_known(self) -> bool:
        state = self._system
        if state is None:
            return False
        source = state.sources.get("focus")
        if source is not None and source.health == "unavailable":
            return False
        return state.focus is not None

    def _focus_name(self) -> str:
        if self._profile is None:
            return ""
        return names.display_name(self._profile, self._lookup)

    def _lookup(self, desktop_id: str):
        """Resolve a desktop id through the window's cache and its backend."""
        if self.ctx is None:
            return names.default_lookup(desktop_id)
        return self.ctx.lookup(desktop_id)

    def _render_blocks(self) -> None:
        state = self._system
        focus_known = self._focus_known()
        name = self._focus_name()
        self.focus_banner.set_visible(not focus_known)
        self.focus_banner.set_revealed(not focus_known)
        if not focus_known:
            headline = _("Can't tell which app you are using")
            subtitle = _(
                "Each app is still identified on its own, but the one in use may be "
                "treated as a background program."
            )
        elif state.dominant is not None and state.dominant.scenario:
            headline = catalogue.scene_phrase(
                state.dominant.scenario
            ) or catalogue.scene_name(state.dominant.scenario)
            audio = self._profile.devices.audio if self._profile else None
            if audio is not None and audio.capturing:
                subtitle = _(
                    "{name} is in the foreground and is using the microphone."
                ).format(name=name)
            else:
                subtitle = _("{name} is in the foreground.").format(name=name)
        else:
            headline = _("No particular workload")
            subtitle = _(
                "You are using {name}; it is treated as an ordinary desktop app."
            ).format(name=name)
        self.headline.set_label(headline)
        self.subtitle.set_label(subtitle)

        show_needs = focus_known and self._profile is not None
        self.needs_box.set_visible(show_needs)
        if show_needs:
            self.needs_heading.set_label(_("{name} needs").format(name=name))
            axes = self._profile.axes
            self.need_strip.set_needs(
                catalogue.lane_name("cpu", axes.cpu.value),
                catalogue.lane_name("io", axes.io.value),
                catalogue.lane_name("mem", axes.mem.value),
            )
        self.legend.set_visible(focus_known)
        self._update_legend()
        self._refresh_timeline()

    def _update_legend(self) -> None:
        foreground = self.get_color()
        in_front = foreground.copy()
        in_front.alpha = 1.0
        background = foreground.copy()
        background.alpha = 0.3
        self.legend_in_front.set_color(in_front)
        self.legend_background.set_color(background)

    def _refresh_timeline(self) -> None:
        """Rebuild the chart, naming rows after the programs running now.

        A row takes the name the backend gives its unit first (the mock
        backend knows the programs of the design by name), then the name of
        the profile the last fetch read for that unit, and only then the name
        the history carries, which is the identity the subject first appeared
        with. This keeps every row called what the table and the heading call
        the same program, including rows of subjects that have already ended.
        """
        if self._history is None or self.ctx is None:
            return
        now_ms = self.now_ms()
        chart = timeline_module.build_timeline(
            self._history,
            now_ms,
            self.ctx.formatter,
            catalogue,
            self._lookup,
            attention=self._attention,
        )
        rows = tuple(
            replace(
                row,
                name=self.ctx.unit_name(row.unit)
                or self._names.get(row.unit)
                or row.name,
            )
            for row in chart.rows
        )
        self.timeline_widget.set_timeline(replace(chart, rows=rows), now_ms)

    # -- actions -----------------------------------------------------------

    def open_detail(self, unit: str) -> None:
        if self.ctx is not None:
            self.ctx.open_detail(unit)

    def _show_evidence(self, button: Gtk.Button) -> None:
        if self._profile is not None:
            self.open_detail(self._profile.unit)

    def _open_extensions(self, banner: Adw.Banner) -> None:
        try:
            Gio.Subprocess.new(["gnome-extensions-app"], Gio.SubprocessFlags.NONE)
        except GLib.Error:
            if self.ctx is not None:
                self.ctx.toast(_("Could not open the extensions app"))
