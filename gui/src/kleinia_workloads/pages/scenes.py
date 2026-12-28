# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The scenes page: every declared scene and the programs that are in one.

The page shows the scenes the rule packs declare as a grid of cards, three to
a row while the page is wide enough and two in a narrow window: a card needs
220 of width, so the grid takes as many columns as fit. A card carries the
symbolic icon of the scene, its name, the sentence that says what it means
and, when something is in it right now, the programs that are: one colour dot
and one name per program.

The cards of the scenes that are happening right now come first, and their
background is a nine percent veil of the series colour of the scene. That
colour is not written in this file: `widgets.series_palette` resolves it from
``data/series.json`` and the accent colour for the appearance in use, and
`_install_tints` turns it into a style sheet the page installs on the display.
The "other" series — a scene the design gives no colour — has no veil; its
card only shows its icon in the foreground colour instead of dimmed.

A scene a pack declares that this build has no text for is listed last with
its raw id, no description and a generic icon: the service may know more
scenes than the window, and hiding them would hide the programs in them.
"""

from __future__ import annotations

import gi

gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")

from gi.repository import Gdk, GLib, Gtk, Pango

from .. import catalogue
from ..backend import BackendError
from ..i18n import _, ngettext
from ..widgets import ColorDot, series_palette
from . import Page

__all__ = ["ScenesPage"]

COLUMNS = 3
CARD_MIN_WIDTH = 220
FALLBACK_ICON = "applications-other-symbolic"
TINT_CLASSES = (1, 2, 3)


def _tint_stylesheet() -> str:
    """The style sheet of the "this scene is happening" veils.

    The colours come from the palette of the display; the veil is the series
    colour at nine percent, and the icon of the card takes the series colour
    at full strength. Both are written as ``rgba()`` values, so no colour
    literal of the design ends up in this file.
    """
    palette = series_palette()
    rules = []
    for series in TINT_CLASSES:
        color = palette[series]
        red, green, blue = (
            round(color.red * 255),
            round(color.green * 255),
            round(color.blue * 255),
        )
        rules.append(
            f".scene-tint-{series} {{ background-color: rgba({red}, {green}, {blue}, 0.09); }}"
        )
        rules.append(
            f".scene-tint-{series} image {{ color: rgba({red}, {green}, {blue}, 1); }}"
        )
    return "\n".join(rules) + "\n"


class _SceneCard(Gtk.Box):
    """One scene of the grid."""

    def __init__(self, code: str, name: str, description: str, icon: str | None) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.code = code
        self.ongoing = False
        # The card carries no spacing of its own: each pair of lines sets the
        # gap the design asks for, which differ — twelve below the icon, six
        # below the title and none below the description, whose leading already
        # leaves five pixels above the first program.
        self.set_spacing(0)
        self.set_margin_top(18)
        self.set_margin_bottom(18)
        self.set_margin_start(18)
        self.set_margin_end(18)

        self.icon = Gtk.Image.new_from_icon_name(icon or FALLBACK_ICON)
        self.icon.set_pixel_size(24)
        self.icon.set_halign(Gtk.Align.START)
        self.icon.add_css_class("dimmed")
        self.icon.set_margin_bottom(12)
        self.append(self.icon)

        title = Gtk.Label(label=name, xalign=0)
        title.add_css_class("heading")
        title.set_wrap(True)
        title.set_hexpand(True)
        title.set_margin_bottom(6)
        self.append(title)

        if description:
            note = Gtk.Label(label=description, xalign=0)
            note.add_css_class("body")
            note.add_css_class("dimmed")
            note.set_wrap(True)
            note.set_hexpand(True)
            note.set_valign(Gtk.Align.START)
            self.append(note)

        self.programs = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.programs.set_spacing(6)
        self.programs.set_visible(False)
        self.append(self.programs)

    def set_programs(self, names: list[str], color: Gdk.RGBA | None) -> None:
        """Show the programs that are in this scene right now."""
        child = self.programs.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            self.programs.remove(child)
            child = following
        for name in names:
            row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
            row.set_spacing(6)
            dot = ColorDot()
            if color is not None:
                dot.set_color(color, name)
            label = Gtk.Label(label=name, xalign=0)
            label.add_css_class("caption")
            label.set_ellipsize(Pango.EllipsizeMode.END)
            row.append(dot)
            row.append(label)
            self.programs.append(row)
        self.ongoing = bool(names)
        self.programs.set_visible(self.ongoing)

    def set_series(self, series: int | None, target: Gtk.Widget) -> None:
        """Mark the cell of a scene that is happening right now."""
        self.icon.remove_css_class("dimmed")
        if series in TINT_CLASSES:
            target.add_css_class(f"scene-tint-{series}")


class ScenesPage(Page):
    """The declared scenes and the programs that are in them."""

    name = "scenes"
    title = "Scenes"
    icon_name = "starred-symbolic"

    def __init__(self) -> None:
        super().__init__()
        self.cards: list[_SceneCard] = []
        self._tints: Gtk.CssProvider | None = None

    def build(self) -> None:
        self.body.set_margin_top(12)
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

        self.grid = Gtk.Grid()
        self.grid.add_css_class("card")
        self.grid.set_column_homogeneous(True)
        self.grid.set_column_spacing(0)
        self.grid.set_row_spacing(0)
        self.grid.set_valign(Gtk.Align.START)
        self.body.append(self.grid)
        self._codes: list[str] = []
        self._ongoing: dict[str, list[str]] = {}
        self._columns = COLUMNS
        self.grid.add_tick_callback(self._on_grid_tick)

    # -- data --------------------------------------------------------------

    def fetch(self):
        backend = self.ctx.backend
        declared = backend.scenarios()
        ongoing: dict[str, list[str]] = {}
        for unit in backend.subjects():
            try:
                profile = backend.profile(unit)
            except BackendError as error:
                if error.kind != "invalid":
                    raise
                continue
            if profile.scenario:
                ongoing.setdefault(profile.scenario, []).append(
                    self.ctx.display_name(profile)
                )
        return declared, ongoing

    def _on_grid_tick(self, grid: Gtk.Grid, clock) -> bool:
        """Settle the number of columns once the grid has been laid out."""
        self._layout_cards()
        return GLib.SOURCE_REMOVE if grid.get_width() > 0 else GLib.SOURCE_CONTINUE

    def tick(self) -> None:
        """Follow the width of the page, which a resize may change."""
        super().tick()
        self._layout_cards()

    def _layout_cards(self) -> None:
        """Use as many columns of at least `CARD_MIN_WIDTH` as the page holds."""
        width = self.grid.get_width()
        if width <= 0 or not self._codes:
            return
        columns = max(1, min(COLUMNS, width // CARD_MIN_WIDTH))
        if columns == self._columns:
            return
        self._columns = columns
        self._fill_grid()

    def render(self, data) -> None:
        declared, ongoing = data
        if not declared:
            self.view.set_empty(
                _("No scenes are declared"),
                _("A rule pack declares the scenes this window can recognize."),
            )
            self.view.set_state(self.view.EMPTY)
            return
        codes = self._ordered(declared, ongoing)
        self.headline.set_label(
            ngettext("Recognizes {n} scene", "Recognizes {n} scenes", len(codes)).format(
                n=self.ctx.formatter.count(len(codes))
            )
        )
        self.subtitle.set_label(
            ngettext(
                "{n} is happening right now. Programs it can't recognize are "
                "judged by their runtime behavior.",
                "{n} are happening right now. Programs it can't recognize are "
                "judged by their runtime behavior.",
                len(ongoing),
            ).format(n=self.ctx.formatter.count(len(ongoing)))
        )
        self._codes = codes
        self._ongoing = ongoing
        self._install_tints()
        self._fill_grid()
        self._layout_cards()
        self.view.set_state(self.view.CONTENT)

    def _ordered(self, declared, ongoing) -> list[str]:
        """The scenes to draw: happening first, unknown ids last."""
        known = [code for code in catalogue.scene_codes()]
        names = {scenario for scenario, _ in declared}
        known = [code for code in known if code in names]
        known.sort(key=lambda code: 0 if ongoing.get(code) else 1)
        extra = [scenario for scenario, _ in declared if scenario not in known]
        return known + [code for code in extra if code not in known]

    def _install_tints(self) -> None:
        display = Gdk.Display.get_default()
        if display is None:
            return
        if self._tints is None:
            self._tints = Gtk.CssProvider()
            Gtk.StyleContext.add_provider_for_display(
                display, self._tints, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
            )
        self._tints.load_from_string(_tint_stylesheet())

    def _fill_grid(self) -> None:
        child = self.grid.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            self.grid.remove(child)
            child = following
        self.cards = []
        palette = series_palette()
        for index, code in enumerate(self._codes):
            row_index, column = divmod(index, self._columns)
            cell = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            if row_index:
                cell.append(Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL))
            line = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
            if column:
                line.append(Gtk.Separator(orientation=Gtk.Orientation.VERTICAL))
            card = _SceneCard(
                code,
                catalogue.scene_name(code),
                catalogue.scene_description(code),
                catalogue.scene_icon(code),
            )
            names = self._ongoing.get(code, [])
            series = catalogue.series_index(code)
            card.set_programs(names, palette[series])
            if names:
                card.set_series(series, cell)
            line.append(card)
            cell.append(line)
            self.cards.append(card)
            self.grid.attach(cell, column, row_index, 1, 1)

    def command_line(self) -> str:
        return "wident scenarios"
