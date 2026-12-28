# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The detail page of one program: what it is, why, and what it uses.

The page is pushed onto the window's `Adw.NavigationView`, so it is an
`Adw.NavigationPage` and not one of the four sidebar pages; its header bar is
the one the navigation view grows, with the back button. It carries the same
connection banner and the same five-state `DataView` as a page, but it fetches
one profile instead of the whole list.

The blocks are the ones of the design: the scene the program is recognized as
with the sentence about how long that held, the three needs, the evidence
behind the decision, and side by side the devices it uses and the identity the
service resolved. An evidence row names the rule in the words of the
catalogue and carries the confidence the rules gave it; the page says in the
group description that this number comes from the rules and is not a
statistical probability.

The two last groups stand side by side while the page is at least 600 wide and
stack below that. A widget learns its width a frame at a time rather than by a
signal, so one tick callback settles the arrangement as soon as the page has
been laid out, and `tick` — which the window runs once a second — follows a
later resize of the window.

A profile the service refuses with ``invalid`` means the program went away
while the page was being opened; the page then shows the error state with a
Retry button, and the back button of the header bar returns to the list.
"""

from __future__ import annotations

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, GLib, Gtk, Pango

from .. import catalogue
from ..backend import BackendError
from ..i18n import _
from ..widgets import ConfidenceMeter, ConnectionBanner, DataView, NeedStrip
from . import error_description, inset_action_row

__all__ = ["DetailPage", "attention_phrase", "graphics_state"]

STACK_WIDTH = 600
GROUP_RATIO = 1.3


def attention_phrase(state: str) -> str:
    """The sentence that says how much attention the program gets."""
    phrases = {
        "focused": _("You are using it"),
        "visible": _("Its window is visible"),
        "background": _("It is running in the background"),
    }
    return phrases.get(state, _("Can't tell whether you are using it"))


def lane_label(lane: str) -> str:
    """The name of one need axis in the subtitle of an evidence row."""
    labels = {
        "scenario": _("Scene"),
        "cpu": _("CPU"),
        "io": _("Disk"),
        "mem": _("Memory"),
    }
    return labels.get(lane, lane)


def graphics_state(gpu) -> str:
    """How busy the graphics device of a profile is.

    The busiest engine decides: at least a quarter of the time busy reads as
    busy, at least one twentieth as active, anything below as idle. A profile
    without a GPU reading says that it does not know.
    """
    if gpu is None:
        return _("Unknown")
    busiest = max(gpu.render, gpu.decode, gpu.compute)
    if busiest >= 0.25:
        return _("Busy")
    if busiest >= 0.05:
        return _("Active")
    return _("Idle")


def usage_state(in_use: bool | None) -> str:
    """Whether a sound device of a profile is in use.

    The wording is the one of a device, not the one of a section of the loads
    table: "Active" and "Inactive" name the state of the device itself.
    """
    if in_use is None:
        return _("Unknown")
    return _("Active") if in_use else _("Inactive")


class DetailPage(Adw.NavigationPage):
    """One program: its scene, its needs, its evidence and its identity."""

    name = "detail"
    icon_name = "system-run-symbolic"

    def __init__(self, ctx, unit: str, title: str | None = None) -> None:
        name = title or ctx.unit_name(unit) or unit
        super().__init__(title=name)
        self.ctx = ctx
        self.unit = unit
        self._generation = 0
        self._profile = None

        self.banner = ConnectionBanner()
        self.banner.set_state(ctx.connection)
        self.view = DataView()
        self.view.set_vexpand(True)
        self.view.set_cancel_handler(self.cancel_load)
        self.view.set_start_handler(self.start_service)
        self.view.set_error(
            _("Can't read this program"),
            _("The service reported an error."),
            self.refresh,
        )
        self._build()

        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        page.append(self.banner)
        page.append(self.view)
        toolbar = Adw.ToolbarView()
        toolbar.add_top_bar(Adw.HeaderBar())
        toolbar.set_content(page)
        self.set_child(toolbar)
        self.refresh()

    # -- the blocks --------------------------------------------------------

    def _build(self) -> None:
        self.body = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.body.set_margin_top(12)
        self.body.set_spacing(36)
        self.body.set_margin_top(24)
        self.body.set_margin_bottom(24)
        self.body.set_margin_start(24)
        self.body.set_margin_end(24)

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

        self.needs_heading = Gtk.Label(label=_("It needs"), xalign=0)
        self.needs_heading.add_css_class("heading")
        self.need_strip = NeedStrip()
        self.need_strip.set_margin_top(12)
        needs = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        needs.set_spacing(12)
        needs.append(self.needs_heading)
        needs.append(self.need_strip)
        # "It needs" and "Evidence" read as one section: the design keeps the
        # second heading closer to the strip it comments on than two separate
        # blocks of the page stand to each other.
        self.summary = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.summary.set_spacing(30)
        self.summary.append(needs)
        self.body.append(self.summary)

        self.evidence_heading = Gtk.Label(label=_("Evidence"), xalign=0)
        self.evidence_heading.add_css_class("heading")
        self.evidence_note = Gtk.Label(
            label=_(
                "Confidence comes from the rules; it is not a statistical probability"
            ),
            xalign=0,
        )
        self.evidence_note.add_css_class("caption")
        self.evidence_note.add_css_class("dimmed")
        self.evidence_note.set_wrap(True)
        self.evidence_note.set_hexpand(True)
        self.evidence_list = self._boxed_list()
        # The design puts the ink of this sentence ten below the heading and
        # sixteen above the card: the heading and the sentence share a box that
        # spaces them by four, and that box stands twelve clear of the card.
        evidence_header = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        evidence_header.set_spacing(4)
        evidence_header.append(self.evidence_heading)
        evidence_header.append(self.evidence_note)
        evidence = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        evidence.set_spacing(12)
        evidence.append(evidence_header)
        evidence.append(self.evidence_list)
        self.summary.append(evidence)

        self.devices_heading = Gtk.Label(label=_("Devices in use"), xalign=0)
        self.devices_heading.add_css_class("heading")
        self.devices_list = self._boxed_list()
        devices = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        devices.set_spacing(12)
        devices.append(self.devices_heading)
        devices.append(self.devices_list)

        self.identity_heading = Gtk.Label(label=_("Identity"), xalign=0)
        self.identity_heading.add_css_class("heading")
        self.identity_list = self._boxed_list()
        identity = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        identity.set_spacing(12)
        identity.append(self.identity_heading)
        identity.append(self.identity_list)

        columns = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        columns.set_spacing(24)
        columns.append(devices)
        columns.append(identity)
        self.columns = columns
        self.group_boxes = (devices, identity)
        self._columns_width = -1
        columns.add_tick_callback(self._on_columns_tick)
        self.body.append(columns)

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

    def _on_columns_tick(self, columns: Gtk.Box, clock) -> bool:
        """Settle the arrangement once the page has been laid out."""
        self._update_columns()
        if self._columns_width > 0:
            return GLib.SOURCE_REMOVE
        return GLib.SOURCE_CONTINUE

    def _update_columns(self) -> None:
        """Stack the devices and the identity when the page gets narrow."""
        width = self.columns.get_width()
        if width <= 0 or width == self._columns_width:
            return
        self._columns_width = width
        narrow = width < STACK_WIDTH
        self.columns.set_orientation(
            Gtk.Orientation.VERTICAL if narrow else Gtk.Orientation.HORIZONTAL
        )
        if narrow:
            for box in self.group_boxes:
                box.set_size_request(-1, -1)
                box.set_hexpand(True)
            return
        # Side by side, the devices take one part of the width and the
        # identity 1.3 of it, the proportion of the design.
        room = width - self.columns.get_spacing()
        devices, identity = self.group_boxes
        devices.set_size_request(int(room / (1 + GROUP_RATIO)), -1)
        identity.set_size_request(int(room * GROUP_RATIO / (1 + GROUP_RATIO)), -1)

    def _boxed_list(self) -> Gtk.ListBox:
        box = Gtk.ListBox()
        box.add_css_class("boxed-list")
        box.set_selection_mode(Gtk.SelectionMode.NONE)
        return box

    # -- data --------------------------------------------------------------

    def refresh(self) -> None:
        """Fetch the profile of the program and show it."""
        if self.ctx.is_suspended:
            return
        self._generation += 1
        generation = self._generation
        self.view.load()
        self.ctx.run(
            lambda: self.ctx.backend.profile(self.unit),
            lambda profile: self._delivered(generation, profile),
            lambda error: self._failed(generation, error),
        )

    def _delivered(self, generation: int, profile) -> None:
        if generation != self._generation:
            return
        self._profile = profile
        self.render(profile)
        self.view.set_state(self.view.CONTENT)

    def _failed(self, generation: int, error) -> None:
        if generation != self._generation:
            return
        if isinstance(error, BackendError) and error.kind == "invalid":
            self.view.set_error(
                _("This program is no longer running"),
                _("It stopped while this page was being opened."),
                self.refresh,
            )
        else:
            self.view.set_error(
                _("Can't read this program"), error_description(error), self.refresh
            )
        self.view.set_state(self.view.ERROR)

    def on_connection(self, state: str) -> None:
        """Follow the state of the link to the service."""
        self.banner.set_state(state)
        if state == "connecting":
            self.view.load()
        elif state == "disconnected":
            self.view.set_state(self.view.UNAVAILABLE)

    def tick(self) -> None:
        """Follow the width of the two groups, which a resize may change."""
        self._update_columns()

    def command_line(self) -> str:
        """The command line that stands for this page."""
        return f"wident show {self.unit}"

    def cancel_load(self) -> None:
        """Stop waiting for a slow request."""
        self._generation += 1
        self.ctx.toast(_("Stopped loading"))

    def start_service(self) -> None:
        """Ask systemd to start the service, off the main loop."""
        self.ctx.run(self.ctx.backend.start_service, None, self._start_failed)

    def _start_failed(self, error) -> None:
        self.ctx.toast(_("Could not start the service"))

    # -- rendering ---------------------------------------------------------

    def render(self, profile) -> None:
        """Show the profile of the program."""
        self.set_title(self.ctx.display_name(profile))
        self.headline.set_label(
            catalogue.scene_name(profile.scenario)
            if profile.scenario
            else _("No particular workload")
        )
        self.subtitle.set_label(
            _("{phrase}, and this has {held}").format(
                phrase=attention_phrase(profile.attention.state),
                held=self.ctx.formatter.held_for(profile.stable_ms),
            )
        )
        axes = profile.axes
        self.need_strip.set_needs(
            catalogue.lane_name("cpu", axes.cpu.value),
            catalogue.lane_name("io", axes.io.value),
            catalogue.lane_name("mem", axes.mem.value),
        )
        self._fill_evidence(profile)
        self._fill_devices(profile)
        self._fill_identity(profile)

    def _fill_evidence(self, profile) -> None:
        self._clear(self.evidence_list)
        for entry in profile.evidence:
            row = Adw.ActionRow(title=catalogue.rule_reason(entry.rule))
            lanes = self.ctx.formatter.list_separator().join(
                lane_label(lane) for lane in entry.lanes
            )
            if lanes:
                row.set_subtitle(
                    _("Decided {lanes} · {rule}").format(lanes=lanes, rule=entry.rule)
                )
            else:
                row.set_subtitle(entry.rule)
            meter = ConfidenceMeter()
            meter.set_confidence(
                entry.confidence, self.ctx.formatter.percent(entry.confidence)
            )
            row.add_suffix(meter)
            row.set_activatable(False)
            inset_action_row(row)
            self.evidence_list.append(row)

    def _fill_devices(self, profile) -> None:
        self._clear(self.devices_list)
        audio = profile.devices.audio
        rows = (
            (_("Microphone"), usage_state(None if audio is None else audio.capturing)),
            (_("Sound playback"), usage_state(None if audio is None else audio.playback)),
            (_("Graphics"), graphics_state(profile.devices.gpu)),
        )
        for title, value in rows:
            row = Adw.ActionRow(title=title)
            label = Gtk.Label(label=value, xalign=1)
            row.add_suffix(label)
            row.set_activatable(False)
            self.devices_list.append(row)

    def _fill_identity(self, profile) -> None:
        self._clear(self.identity_list)
        identity = profile.identity
        rows = (
            (_("System unit"), profile.unit),
            (_("App ID"), identity.desktop_id or _("—")),
            (_("Program"), identity.exe[0] if identity.exe else _("—")),
        )
        for title, value in rows:
            row = Gtk.ListBoxRow()
            content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            content.set_spacing(2)
            content.set_margin_top(6)
            content.set_margin_bottom(6)
            content.set_margin_start(12)
            content.set_margin_end(12)
            caption = Gtk.Label(label=title, xalign=0)
            caption.add_css_class("caption")
            caption.add_css_class("dimmed")
            caption.set_margin_top(4)
            text = Gtk.Label(label=value, xalign=0)
            text.add_css_class("monospace")
            text.set_margin_bottom(2)
            text.set_selectable(True)
            text.set_ellipsize(Pango.EllipsizeMode.MIDDLE)
            content.append(caption)
            content.append(text)
            row.set_child(content)
            row.set_activatable(False)
            self.identity_list.append(row)

    def _clear(self, box: Gtk.ListBox) -> None:
        child = box.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            box.remove(child)
            child = following
