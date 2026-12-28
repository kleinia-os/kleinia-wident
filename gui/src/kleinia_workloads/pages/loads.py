# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The loads page: every program, grouped by how much attention it gets.

The page is one table of every subject the service tracks. Its rows are
grouped into the four attention sections of the design — in use, window
visible, background and attention unknown — and each row says what the
program is recognized as and what it needs.

`LoadsModel` is both a `Gio.ListModel` and a `Gtk.SectionModel`: it holds the
rows in the order the backend lists them, cuts them into the sections of
their attention, and owns the search filter. ``set_rows`` and ``set_filter``
rebuild that cut and announce it, so the `Gtk.ColumnView` on the other side
redraws its rows and its section headers. A section header is drawn from the
first row of its section — the column view hands the header factory that row
— which is why every row carries the title of the section it was put in.

The view activates a row on a single click, because a double click is a
desktop idiom for a file manager and not for a table that opens a page. Ctrl+F
puts the search bar of the page above the table and filters on the program
name, the unit and the scene name.

The memory column is the first thing a narrow page gives up: at a window of
720 and below the table hides it, so the program, scene, CPU and disk columns
keep their room. The columns take the widths of the design, in the proportion
1.35 : 1.25 : 1 : 1 : 1 and 1.3 : 1.2 : 1 : 1 without the memory column, which
leaves the widest share to the program names and keeps a name such as
"cargo build" whole in a half-width window. `column_widths` cuts those shares
out of the width the table has, and the widths add up to that width to the
pixel, so a row never overflows its table.

`LoadsTable` is the column view of the page with one rule of its own: it
measures itself as one constant width, never as the sum of the widths of its
columns. A column with a fixed width asks for exactly that width both as its
minimum and as its natural size, so the sum would be a minimum the window
cannot go below and a natural size it cannot grow past — the widths would
have to fit a width that the widths themselves decide. The constant hands
that decision to the page body instead: the card takes the whole width of the
body, every allocation tells the page the width the table got and the columns
are fitted to it.
"""

from __future__ import annotations

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Gio, GLib, GObject, Gtk, Pango

from .. import catalogue
from ..backend import BackendError
from ..i18n import _, ngettext
from ..widgets import ColorDot, series_palette
from . import Page

__all__ = [
    "ATTENTION_SECTIONS",
    "LoadsModel",
    "LoadsPage",
    "LoadsRow",
    "LoadsTable",
    "column_widths",
]

# The sections of the table, in the order of the design: the attention the
# rows have in common, then the title they are shown under. ``None`` is the
# last section: everything the service could not tell apart.
ATTENTION_SECTIONS = (
    ("focused", "In use"),
    ("visible", "Window visible"),
    ("background", "Background"),
    (None, "Attention unknown"),
)

NARROW_WIDTH = 720
CHEVRON_WIDTH = 16
CHEVRON_END = 14
FIRST_CELL_START = 18
COLUMN_GAP = 12
WIDE_RATIOS = (1.35, 1.25, 1.0, 1.0, 1.0)
NARROW_RATIOS = (1.3, 1.2, 1.0, 1.0)
# The width the table reports to its parent, as both its minimum and its
# natural size. It is a constant so that the widths of the columns, which
# are fitted to the width the table ends up with, never take part in
# deciding that width. Any width at or above this one leaves every column a
# share of at least one pixel.
MINIMUM_TABLE_WIDTH = 240


def _section_titles() -> dict[str | None, str]:
    """The translated titles of the sections, by attention state."""
    return {
        "focused": _("In use"),
        "visible": _("Window visible"),
        "background": _("Background"),
        None: _("Attention unknown"),
    }


def section_title(attention: str | None) -> str:
    """The title of the section ``attention`` belongs to."""
    titles = _section_titles()
    if attention in titles:
        return titles[attention]
    return titles[None]


def column_widths(table_width: int, wide: bool) -> list[int]:
    """The fixed widths of the columns of a table ``table_width`` wide.

    The widths come in the order the columns are appended — program, scene,
    CPU, disk, memory (only when ``wide``) and the chevron — and add up to
    ``table_width`` exactly, to the pixel.

    Each column takes its share of the room a row has, which is the width of
    the table less the chevron column, less one `COLUMN_GAP` per column and
    less the leading inset of the first column, in the ratios of the design:
    1.35 : 1.25 : 1 : 1 : 1 with the memory column, 1.3 : 1.2 : 1 : 1 without
    it. Every column is a gap wider than its share, and the program column
    carries `FIRST_CELL_START` less the six the style already insets a cell
    by, so the text starts where the design puts it. The chevron column is
    `CHEVRON_WIDTH` plus `CHEVRON_END`, the arrow and the room to its right.

    The shares are cut at rounded cumulative proportions — the boundary
    between two neighbours is ``round(room * running ratio / total ratio)``
    — and not by rounding each share on its own. Each column then gets the
    whole gap between its two boundaries, so no rounding error can add up:
    the widths are the width of the table even when the shares are not whole
    numbers, which is what keeps a row from overflowing by a pixel or two.

    ``table_width`` is expected to be at least `MINIMUM_TABLE_WIDTH`, where
    every share is at least one pixel wide.
    """
    ratios = WIDE_RATIOS if wide else NARROW_RATIOS
    room = table_width - CHEVRON_WIDTH - CHEVRON_END - COLUMN_GAP * len(ratios)
    room -= FIRST_CELL_START - 6
    total = sum(ratios)
    widths: list[int] = []
    start = 0
    running = 0.0
    for index, ratio in enumerate(ratios):
        running += ratio
        end = round(room * running / total)
        inset = FIRST_CELL_START - 6 if index == 0 else 0
        widths.append(end - start + COLUMN_GAP + inset)
        start = end
    widths.append(CHEVRON_WIDTH + CHEVRON_END)
    return widths


class LoadsRow(GObject.Object):
    """One program of the table, with the cells it shows."""

    __gtype_name__ = "KleiniaLoadsRow"

    def __init__(
        self,
        unit: str,
        name: str,
        scenario: str | None,
        cpu: str,
        disk: str,
        memory: str,
        attention: str,
    ) -> None:
        super().__init__()
        self.unit = unit
        self.name = name
        self.scenario = scenario
        self.cpu = cpu
        self.disk = disk
        self.memory = memory
        self.attention = attention
        self.section = section_title(attention)

    def matches(self, term: str) -> bool:
        """Whether the row belongs to a search for ``term``."""
        if not term:
            return True
        needle = term.casefold()
        fields = [self.name, self.unit]
        if self.scenario:
            fields.append(catalogue.scene_name(self.scenario))
        return any(needle in field.casefold() for field in fields)


class LoadsModel(GObject.Object, Gio.ListModel, Gtk.SectionModel):
    """The rows of the table, cut into sections and filtered by a search.

    Every item carries the title of its section, so the header factory of the
    column view — which receives the first row of each section — can name the
    section without asking the model. Positions are positions in the filtered
    table, which is what the column view sees.
    """

    __gtype_name__ = "KleiniaLoadsModel"

    def __init__(self) -> None:
        super().__init__()
        self._all: tuple[LoadsRow, ...] = ()
        self._rows: tuple[LoadsRow, ...] = ()
        self._sections: tuple[tuple[str, int], ...] = ()
        self._filter = ""

    # -- Gio.ListModel -----------------------------------------------------

    def do_get_item_type(self):
        return LoadsRow.__gtype__

    def do_get_n_items(self) -> int:
        return len(self._rows)

    def do_get_item(self, position: int):
        return self._rows[position]

    # -- Gtk.SectionModel --------------------------------------------------

    def do_get_section(self, position: int):
        start = 0
        for _, count in self._sections:
            if start <= position < start + count:
                return start, start + count
            start += count
        raise IndexError(position)

    # -- what the page sets ------------------------------------------------

    @property
    def rows(self) -> tuple[LoadsRow, ...]:
        """The rows the table shows, in order."""
        return self._rows

    @property
    def sections(self) -> tuple[tuple[str, int], ...]:
        """The section titles and their row counts, in order."""
        return self._sections

    @property
    def filter(self) -> str:
        """The search term the rows are filtered by."""
        return self._filter

    def set_rows(self, rows) -> None:
        """Replace every row and cut them into sections again."""
        self._all = tuple(rows)
        self._rebuild()

    def set_filter(self, term: str) -> None:
        """Keep only the rows that match ``term``; an empty term keeps all."""
        self._filter = term.strip()
        self._rebuild()

    def _rebuild(self) -> None:
        old = len(self._rows)
        sections: list[tuple[str, int]] = []
        kept: list[LoadsRow] = []
        for attention, _ in ATTENTION_SECTIONS:
            members = [
                row
                for row in self._all
                if _group_of(row) == attention and row.matches(self._filter)
            ]
            if not members:
                continue
            title = section_title(attention)
            for row in members:
                row.section = title
            sections.append((title, len(members)))
            kept.extend(members)
        self._rows = tuple(kept)
        self._sections = tuple(sections)
        self.items_changed(0, old, len(self._rows))
        self.emit("sections-changed", 0, len(self._rows))


def _group_of(row: LoadsRow) -> str | None:
    """The section an attention state belongs to."""
    if row.attention in ("focused", "visible", "background"):
        return row.attention
    return None


class LoadsTable(Gtk.ColumnView):
    """The table of the loads page, which never asks for the room it fits in.

    `Gtk.ColumnView` measures as wide as its columns ask for, and a column
    with a fixed width asks for exactly that width as its minimum and as its
    natural size alike. Taken together that is a width that the columns
    themselves decide: the minimum would keep the window from becoming
    narrower than the widths fitted a moment ago, and the natural size would
    keep the table at that width however wide the window becomes, because a
    wider allocation does not change a natural size and so no width change
    would ever be announced.

    This view therefore measures its width as `MINIMUM_TABLE_WIDTH`, both as
    its minimum and as its natural size, and lets its parent decide how wide
    it gets. The card around it is set to expand, so the table takes the
    whole width the page body offers. A widget is not told about its new
    width as a property change in this GTK — ``notify::width`` stays silent
    through a resize — so the width the table was allocated reaches the page
    from `do_size_allocate`, before the rows of the new width are laid out,
    and `LoadsPage._fit_columns` gives the columns exactly that width. The
    height is measured by the column view itself, which counts its rows and
    their lines.
    """

    __gtype_name__ = "KleiniaLoadsTable"

    def __init__(self, **kwargs) -> None:
        super().__init__(**kwargs)
        self._width_handler = None
        self._allocated_width = -1

    def set_width_handler(self, handler) -> None:
        """Call ``handler(width)`` when the table is given another width."""
        self._width_handler = handler

    def do_size_allocate(self, width: int, height: int, baseline: int) -> None:
        # The width of a widget is not announced as a property change in this
        # GTK, so the allocation itself is where a new width is heard of. The
        # handler runs before the column view lays its rows out, which is
        # what gives the columns the width they are about to be drawn in.
        if width != self._allocated_width:
            self._allocated_width = width
            if self._width_handler is not None:
                self._width_handler(width)
        Gtk.ColumnView.do_size_allocate(self, width, height, baseline)

    def do_measure(self, orientation: Gtk.Orientation, for_size: int):
        if orientation == Gtk.Orientation.HORIZONTAL:
            return (MINIMUM_TABLE_WIDTH, MINIMUM_TABLE_WIDTH, -1, -1)
        # A row of this table never wraps: every label ellipsizes at the end
        # of its line instead, so the height of the rows does not depend on
        # the width. Measuring them at the width the columns are fitted to
        # therefore gives the same height as measuring them at ``for_size``,
        # and it keeps the column view from measuring its rows narrower than
        # its columns, which it reports as a warning in every pass in which
        # the window has just become narrower and the columns are one fitting
        # behind.
        #
        # Before the page has fitted the columns, the fixed widths are still
        # unset — only the chevron column has a width of its own — so there
        # is no fitted width to measure the rows at. The width the parent
        # offers at that moment can be narrower than what the columns and
        # their headers need by content alone, and GTK reports each such
        # measurement as "Trying to measure ... for width of N, but it needs
        # at least M". The content minimum is the horizontal minimum of
        # `Gtk.ColumnView` itself, asked of the base class because this
        # override answers `MINIMUM_TABLE_WIDTH` for every width. The rows
        # are then measured no narrower than that minimum, and no narrower
        # than the fitted widths once the page has set them.
        fitted = sum(
            column.get_fixed_width()
            for column in self.get_columns()
            if column.get_visible() and column.get_fixed_width() > 0
        )
        content = Gtk.ColumnView.do_measure(
            self, Gtk.Orientation.HORIZONTAL, -1
        )[0]
        return Gtk.ColumnView.do_measure(
            self, orientation, max(for_size, fitted, content)
        )


class _SceneCell(Gtk.Box):
    """The scene of a row: a colour dot and the name, or a dimmed dash."""

    def __init__(self) -> None:
        super().__init__(orientation=Gtk.Orientation.HORIZONTAL)
        self.set_spacing(6)
        self.set_valign(Gtk.Align.CENTER)
        self.set_margin_bottom(4)
        self.dot = ColorDot()
        self.label = Gtk.Label(xalign=0)
        self.label.set_margin_top(6)
        self.label.set_margin_bottom(12)
        self.label.set_ellipsize(Pango.EllipsizeMode.END)
        self.append(self.dot)
        self.append(self.label)

    def set_scene(self, scenario: str | None) -> None:
        """Show ``scenario``, or the dash of a program without one."""
        if scenario is None:
            self.dot.set_visible(False)
            self.label.set_label(_("—"))
            self.label.add_css_class("dimmed")
            return
        name = catalogue.scene_name(scenario)
        self.dot.set_visible(True)
        self.dot.set_color(series_palette()[catalogue.series_index(scenario)], name)
        self.label.set_label(name)
        self.label.remove_css_class("dimmed")


class LoadsPage(Page):
    """The table of every program the service identifies."""

    name = "loads"
    title = "Loads"
    icon_name = "system-run-symbolic"

    def __init__(self) -> None:
        super().__init__()
        self.model = LoadsModel()
        self.selection = Gtk.NoSelection(model=self.model)

    # -- the page ----------------------------------------------------------

    def build(self) -> None:
        self.body.set_margin_top(12)
        self.headline = Gtk.Label(xalign=0)
        self.headline.add_css_class("title-1")
        self.headline.set_wrap(True)
        self.headline.set_hexpand(True)
        self.subtitle = Gtk.Label(
            label=_("Each one: what it is doing and what it needs."), xalign=0
        )
        self.subtitle.add_css_class("body")
        self.subtitle.add_css_class("dimmed")
        self.subtitle.set_wrap(True)
        self.subtitle.set_hexpand(True)
        title_block = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        title_block.set_spacing(6)
        title_block.append(self.headline)
        title_block.append(self.subtitle)
        self.body.append(title_block)

        self.search_entry = Gtk.SearchEntry()
        self.search_entry.set_placeholder_text(_("Search programs and scenes"))
        self.search_entry.connect("search-changed", self._on_search_changed)
        self.search_bar = Gtk.SearchBar()
        self.search_bar.set_child(self.search_entry)
        self.search_bar.connect_entry(self.search_entry)
        self.search_bar.set_key_capture_widget(self)
        self.insert_child_after(self.search_bar, self.banner)

        self.table = LoadsTable(model=self.selection)
        self.table.add_css_class("data-table")
        self.table.set_show_row_separators(False)
        self.table.set_show_column_separators(False)
        self.table.set_single_click_activate(True)
        self.table.set_hexpand(True)
        self.table.connect("activate", self._on_row_activated)
        self._build_columns()
        self.table.set_width_handler(self._on_width_changed)
        self.table.connect("map", self._on_table_mapped)

        table_frame = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        table_frame.add_css_class("card")
        table_frame.set_hexpand(True)
        table_frame.append(self.table)
        self.table_frame = table_frame
        self.body.append(table_frame)
        self._install_shortcuts()

    def _column(self, title: str, width: int | None = None, expand: bool = False):
        """Append a column and return it with its list item factory."""
        factory = Gtk.SignalListItemFactory()
        column = Gtk.ColumnViewColumn(title=title, factory=factory)
        column.set_expand(expand)
        if width is not None:
            column.set_fixed_width(width)
        self.table.append_column(column)
        return column, factory

    def _build_columns(self) -> None:
        self.program_column, program_factory = self._column(_("Program"))
        program_factory.connect("setup", self._setup_text_first)
        program_factory.connect("bind", self._bind_text)

        self.scene_column, scene_factory = self._column(_("Scene"))
        scene_factory.connect(
            "setup",
            lambda factory, item: item.set_child(_SceneCell()),
        )
        scene_factory.connect(
            "bind", lambda factory, item: item.get_child().set_scene(item.get_item().scenario)
        )

        self.cpu_column, cpu_factory = self._column(_("CPU"))
        self.disk_column, disk_factory = self._column(_("Disk"))
        self.memory_column, memory_factory = self._column(_("Memory"))
        for column, attribute in (
            (cpu_factory, "cpu"),
            (disk_factory, "disk"),
            (memory_factory, "memory"),
        ):
            column.connect("setup", self._setup_text)
            column.connect("bind", self._bind_attribute(attribute))

        chevron_column, chevron_factory = self._column("", width=CHEVRON_WIDTH)
        chevron_factory.connect("setup", self._setup_chevron)
        self.chevron_column = chevron_column

        header = Gtk.SignalListItemFactory()
        header.connect("setup", self._setup_section_header)
        header.connect("bind", self._bind_section_header)
        self.table.set_header_factory(header)

    def _setup_text(self, factory: Gtk.SignalListItemFactory, item) -> None:
        # The label carries twelve of the row's vertical padding and the box
        # around it the rest, which is how a row comes out 58 high.
        label = Gtk.Label(xalign=0)
        label.set_ellipsize(Pango.EllipsizeMode.END)
        label.set_valign(Gtk.Align.CENTER)
        label.set_margin_top(6)
        label.set_margin_bottom(12)
        holder = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        holder.set_margin_bottom(4)
        holder.append(label)
        item.set_child(holder)

    def _setup_text_first(self, factory: Gtk.SignalListItemFactory, item) -> None:
        # The style already insets the cell by six; the twelve of the label
        # make the eighteen of the design's leading edge.
        self._setup_text(factory, item)
        item.get_child().set_margin_start(FIRST_CELL_START - 6)

    def _bind_text(self, factory: Gtk.SignalListItemFactory, item) -> None:
        item.get_child().get_first_child().set_label(item.get_item().name)

    def _bind_attribute(self, attribute: str):
        def bind(factory: Gtk.SignalListItemFactory, item) -> None:
            item.get_child().get_first_child().set_label(
                getattr(item.get_item(), attribute)
            )

        return bind

    def _setup_chevron(self, factory: Gtk.SignalListItemFactory, item) -> None:
        image = Gtk.Image(icon_name="go-next-symbolic")
        image.add_css_class("dim-label")
        image.set_halign(Gtk.Align.END)
        image.set_margin_end(CHEVRON_END)
        item.set_child(image)

    def _setup_section_header(self, factory: Gtk.SignalListItemFactory, item) -> None:
        label = Gtk.Label(xalign=0)
        label.add_css_class("caption")
        label.add_css_class("dimmed")
        label.set_margin_start(18)
        label.set_margin_top(6)
        label.set_margin_bottom(2)
        item.set_child(label)

    def _on_table_mapped(self, table: Gtk.ColumnView) -> None:
        self._inset_headers()

    def _inset_headers(self) -> None:
        """Line the column headers up with the cells they label.

        The data-table style insets a header title and a row cell by the same
        six pixels; the first cell of a row then carries the start inset of
        its column, and the title takes the same one so the two edges agree.
        The chevron column has no title text and keeps the style's own inset.
        """
        header = self.table.get_first_child()
        if header is None:
            return
        last = len(self.table.get_columns()) - 1
        index = 0
        title = header.get_first_child()
        while title is not None:
            box = title.get_first_child()
            if isinstance(box, Gtk.Box) and index != last:
                box.set_margin_start(FIRST_CELL_START - 6 if index == 0 else 0)
                box.set_margin_end(0)
                box.set_margin_top(4)
            index += 1
            title = title.get_next_sibling()

    def _bind_section_header(self, factory: Gtk.SignalListItemFactory, item) -> None:
        row = item.get_item()
        item.get_child().set_label(row.section if row is not None else "")

    def _install_shortcuts(self) -> None:
        controller = Gtk.ShortcutController()
        trigger = Gtk.ShortcutTrigger.parse_string("<Control>f")
        action = Gtk.CallbackAction.new(self._on_search_shortcut)
        controller.add_shortcut(Gtk.Shortcut.new(trigger, action))
        self.add_controller(controller)

    # -- data --------------------------------------------------------------

    def fetch(self):
        backend = self.ctx.backend
        state = backend.system_state()
        profiles = []
        for unit in backend.subjects():
            try:
                profiles.append(backend.profile(unit))
            except BackendError as error:
                if error.kind != "invalid":
                    raise
                # The subject went away between the list and the fetch; the
                # table simply does not show it.
        return state, profiles

    def render(self, data) -> None:
        state, profiles = data
        if state.subjects == 0 and not profiles:
            self.view.set_empty(
                _("Nothing is running yet"), _("Programs appear here once they start.")
            )
            self.view.set_state(self.view.EMPTY)
            return
        # The plural form is passed as the singular too: the translation gate
        # only accepts a plural string that also exists as a message id, so
        # the count phrase is the same for one and for many programs.
        self.headline.set_label(
            ngettext(
                "{n} program is running", "{n} programs are running", len(profiles)
            ).format(n=self.ctx.formatter.count(len(profiles)))
        )
        self.model.set_rows([self._row(profile) for profile in profiles])
        self._update_memory_column()
        # The table takes its width one layout pass after the first rows
        # arrive; the widths of the columns are settled again once it has.
        GLib.idle_add(self._fit_columns)
        self.view.set_state(self.view.CONTENT)

    def _row(self, profile) -> LoadsRow:
        axes = profile.axes
        return LoadsRow(
            unit=profile.unit,
            name=self.ctx.display_name(profile),
            scenario=profile.scenario,
            cpu=catalogue.lane_name("cpu", axes.cpu.value),
            disk=catalogue.lane_name("io", axes.io.value),
            memory=catalogue.lane_name("mem", axes.mem.value),
            attention=profile.attention.state,
        )

    # -- searching and opening ---------------------------------------------

    def _on_search_changed(self, entry: Gtk.SearchEntry) -> None:
        self.model.set_filter(entry.get_text())

    def _on_search_shortcut(self, widget: Gtk.Widget, arguments) -> bool:
        active = self.search_bar.get_search_mode()
        self.search_bar.set_search_mode(not active)
        if not active:
            self.search_entry.grab_focus()
        return True

    def _on_row_activated(self, view: Gtk.ColumnView, position: int) -> None:
        row = self.model.get_item(position)
        if row is not None and self.ctx is not None:
            self.ctx.open_detail(row.unit, row.name)

    # -- the narrow layout -------------------------------------------------

    def tick(self) -> None:
        """Follow the width of the table, which a resize may change."""
        super().tick()
        self._update_memory_column()

    def _update_memory_column(self, width: int | None = None) -> None:
        """Show the memory column where the page is wide enough for it.

        ``width`` is the width the table has just been given; without one the
        width of the table now is taken.
        """
        root = self.get_root()
        if root is not None and root.get_width() > 0:
            self.memory_column.set_visible(root.get_width() > NARROW_WIDTH)
        self._fit_columns(width)

    def _fit_columns(self, width: int | None = None) -> None:
        """Give the columns the widths of the design on the current page.

        The design divides the room a row has, after the 18 of the leading
        edge, the 14 of the trailing one and the 16 of the chevron, in the
        ratios of its rule for this table — 1.35 : 1.25 : 1 : 1 : 1 with the
        memory column, 1.3 : 1.2 : 1 : 1 without it — and puts a gap of 12
        between two columns, which is why every column is a gap wider than
        its share. `column_widths` does that arithmetic, and the widths it
        returns add up to the width of the table, so the columns fill the
        table without overflowing it or leaving it short.
        """
        if width is None:
            width = self.table.get_width()
        if width < MINIMUM_TABLE_WIDTH:
            # Before the first allocation there is no width to divide.
            return
        columns = [
            self.program_column,
            self.scene_column,
            self.cpu_column,
            self.disk_column,
        ]
        wide = self.memory_column.get_visible()
        if wide:
            columns.append(self.memory_column)
        columns.append(self.chevron_column)
        for column, column_width in zip(columns, column_widths(width, wide)):
            column.set_fixed_width(column_width)

    def _on_width_changed(self, width: int) -> None:
        """Follow the width the table has been given."""
        self._update_memory_column(width)

    def command_line(self) -> str:
        return "wident show"
