# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The rules page: what a program would be recognized as, and the rule packs.

The page answers two questions. The first is the one of the "try it" card:
type a program name, an app id or a Steam id and the card says which scene
the current rules give it and which rule pack judged it. The answer comes
from ``backend.resolve`` on a worker thread, 250 ms after the last keystroke,
so typing does not queue a request per character.

The second is which rules are in effect. The group of the user's own packs
reads the directory the daemon loads them from; every pack the daemon refused
is a row with the file, the reason and a button that opens it, and the folder
is one click away. The group of the system packs lists the loaded packs with
how many scenes each declares, and the Reload button next to it asks the
daemon to read them again. That needs administrator rights, so the button
first opens an `Adw.AlertDialog` that says so; the daemon keeps identifying
programs while the packs load.
"""

from __future__ import annotations

import os

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gio, GLib, Gtk, Pango

from .. import catalogue
from ..backend import user_rule_dir
from ..i18n import _, ngettext
from ..widgets import ColorDot, series_palette
from . import Page, error_description, inset_action_row

__all__ = ["RulesPage", "TOGGLE_KEYS"]

# The three kinds of input of the try it card, as the daemon names them.
TOGGLE_KEYS = ("comm", "desktop_id", "steam_appid")
DEBOUNCE_MS = 250


class RulesPage(Page):
    """The rule packs and the try it card."""

    name = "rules"
    title = "Rules"
    icon_name = "document-properties-symbolic"

    def __init__(self) -> None:
        super().__init__()
        self._system = None
        self.reload_dialog: Adw.AlertDialog | None = None
        self._debounce_id = 0
        self._resolve_generation = 0
        self._scenes_per_pack: dict[str, int] = {}

    # -- the page ----------------------------------------------------------

    def build(self) -> None:
        self.body.set_margin_top(12)
        self.headline = Gtk.Label(label=_("What will it be recognized as?"), xalign=0)
        self.headline.add_css_class("title-1")
        self.headline.set_wrap(True)
        self.headline.set_hexpand(True)
        self.subtitle = Gtk.Label(
            label=_("Type a program to see how the current rules judge it."), xalign=0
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

        self.body.append(self._build_try_card())
        self.body.append(self._build_my_rules())
        self.body.append(self._build_system_rules())

    def _build_try_card(self) -> Gtk.Widget:
        # The card is one boxed list: the entry row on top and the answer
        # below it, the way the design puts the input and the result in one
        # rounded block with a hairline between them.
        card = Gtk.ListBox()
        card.add_css_class("boxed-list")
        card.set_selection_mode(Gtk.SelectionMode.NONE)

        self.toggle_group = Adw.ToggleGroup()
        self.toggle_group.add(Adw.Toggle(name="comm", label=_("Program name")))
        self.toggle_group.add(Adw.Toggle(name="desktop_id", label=_("App ID")))
        self.toggle_group.add(Adw.Toggle(name="steam_appid", label=_("Steam ID")))
        self.toggle_group.set_active_name(TOGGLE_KEYS[0])
        self.toggle_group.connect("notify::active-name", self._on_mode_changed)

        self.entry = Adw.EntryRow()
        self.entry.add_css_class("monospace")
        # The row is the editable — it implements GtkEditable — so assistive
        # technology meets a text box here and not a plain list item.
        self.entry.set_accessible_role(Gtk.AccessibleRole.TEXT_BOX)
        self.entry.add_prefix(self.toggle_group)
        self.entry.set_margin_top(6)
        self.entry.set_margin_bottom(6)
        self.entry.connect("changed", self._on_entry_changed)

        self.result = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.result.set_spacing(6)
        self.result.set_margin_top(12)
        self.result.set_margin_bottom(18)
        self.result.set_margin_start(18)
        self.result.set_margin_end(18)
        self.result.set_size_request(-1, 88)

        result_row = Gtk.ListBoxRow()
        result_row.set_activatable(False)
        result_row.set_child(self.result)

        card.append(self.entry)
        card.append(result_row)
        self._show_prompt()
        return card

    def _build_my_rules(self) -> Gtk.Widget:
        heading = Gtk.Label(label=_("My rules"), xalign=0)
        heading.add_css_class("heading")
        note = Gtk.Label(
            label=_(
                "Only applies to programs you run yourself; reloaded automatically "
                "after changes"
            ),
            xalign=0,
        )
        note.add_css_class("caption")
        note.add_css_class("dimmed")
        note.set_wrap(True)
        note.set_hexpand(True)
        self.my_rules_list = self._boxed_list()
        # Ten pixels of ink between the heading and this sentence, sixteen
        # between it and the list: the two labels share a box that spaces them
        # by four, and that box stands twelve clear of the list.
        header = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        header.set_spacing(4)
        header.append(heading)
        header.append(note)
        group = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        group.set_spacing(12)
        group.append(header)
        group.append(self.my_rules_list)
        return group

    def _build_system_rules(self) -> Gtk.Widget:
        heading = Gtk.Label(label=_("System rules"), xalign=0)
        heading.add_css_class("heading")
        heading.set_hexpand(True)
        self.system_rules_list = self._boxed_list()
        self.reload_button = Gtk.Button(label=_("Reload"))
        self.reload_button.set_valign(Gtk.Align.CENTER)
        self.reload_button.connect("clicked", self._on_reload_clicked)
        header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        header.set_spacing(12)
        header.append(heading)
        header.append(self.reload_button)
        group = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        group.set_spacing(12)
        group.append(header)
        group.append(self.system_rules_list)
        return group

    def _boxed_list(self) -> Gtk.ListBox:
        box = Gtk.ListBox()
        box.add_css_class("boxed-list")
        box.set_selection_mode(Gtk.SelectionMode.NONE)
        return box

    # -- data --------------------------------------------------------------

    def fetch(self):
        backend = self.ctx.backend
        state = backend.system_state()
        counts: dict[str, int] = {}
        for _, pack in backend.scenarios():
            counts[pack] = counts.get(pack, 0) + 1
        return state, counts

    def render(self, data) -> None:
        state, counts = data
        self._system = state
        self._scenes_per_pack = counts
        self._fill_my_rules(state)
        self._fill_system_rules(state)
        self.view.set_state(self.view.CONTENT)

    # -- the try it card ---------------------------------------------------

    def _mode(self) -> str:
        return self.toggle_group.get_active_name() or TOGGLE_KEYS[0]

    def _on_mode_changed(self, group, pspec) -> None:
        self._schedule_resolve()

    def _on_entry_changed(self, row) -> None:
        self._schedule_resolve()

    def _schedule_resolve(self) -> None:
        if self._debounce_id:
            GLib.source_remove(self._debounce_id)
        self._debounce_id = GLib.timeout_add(DEBOUNCE_MS, self._resolve_now)

    def _resolve_now(self) -> bool:
        self._debounce_id = 0
        term = self.entry.get_text().strip()
        self._resolve_generation += 1
        generation = self._resolve_generation
        if not term:
            self._show_prompt()
            return False
        keys = {self._mode(): term}
        self.ctx.run(
            lambda: self.ctx.backend.resolve(keys),
            lambda profile: self._show_result(generation, profile),
            lambda error: self._show_resolve_error(generation, error),
        )
        return False

    def _clear_result(self) -> Gtk.Box:
        child = self.result.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            self.result.remove(child)
            child = following
        return self.result

    def _show_prompt(self) -> None:
        box = self._clear_result()
        label = Gtk.Label(label=_("Type to see the result"), xalign=0)
        label.add_css_class("dimmed")
        box.append(label)

    def _show_result(self, generation: int, profile) -> None:
        if generation != self._resolve_generation:
            return
        box = self._clear_result()
        if profile.scenario:
            series = catalogue.series_index(profile.scenario)
            name_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
            name_row.set_spacing(6)
            dot = ColorDot(
                series_palette()[series], catalogue.scene_name(profile.scenario)
            )
            name = Gtk.Label(label=catalogue.scene_name(profile.scenario), xalign=0)
            name.set_margin_top(2)
            name.add_css_class("title-2")
            name_row.append(dot)
            name_row.append(name)
            box.append(name_row)
            pack = profile.evidence[0].rule.split("/", 1)[0] if profile.evidence else ""
            note = Gtk.Label(
                label=_("Judged by the “{pack}” rule pack").format(
                    pack=catalogue.pack_name(pack)
                ),
                xalign=0,
            )
        else:
            name = Gtk.Label(label=_("No particular workload"), xalign=0)
            name.set_margin_top(2)
            name.add_css_class("title-2")
            box.append(name)
            note = Gtk.Label(
                label=_(
                    "No matching rule; it will be judged by its runtime behavior"
                ),
                xalign=0,
            )
        note.add_css_class("body")
        note.add_css_class("dimmed")
        note.set_wrap(True)
        note.set_hexpand(True)
        box.append(note)

    def _show_resolve_error(self, generation: int, error) -> None:
        if generation != self._resolve_generation:
            return
        box = self._clear_result()
        label = Gtk.Label(label=error_description(error), xalign=0)
        label.set_margin_top(2)
        label.add_css_class("dimmed")
        label.set_wrap(True)
        box.append(label)

    # -- the packs ---------------------------------------------------------

    def _fill_my_rules(self, state) -> None:
        self._clear(self.my_rules_list)
        directory = user_rule_dir()
        mine = [
            pack
            for pack in state.rules.rejected
            if pack.path.startswith(directory + os.sep)
        ]
        if mine:
            for pack in mine:
                row = Adw.ActionRow(
                    title=_("{file} was not loaded").format(
                        file=os.path.basename(pack.path)
                    )
                )
                row.set_subtitle(pack.reason)
                icon = Gtk.Image.new_from_icon_name("dialog-error-symbolic")
                row.add_prefix(icon)
                button = Gtk.Button(label=_("Open File"))
                button.add_css_class("flat")
                button.set_valign(Gtk.Align.CENTER)
                button.connect("clicked", self._on_open_file, pack.path)
                row.add_suffix(button)
                row.set_activatable(False)
                self.my_rules_list.append(row)
        else:
            row = Gtk.ListBoxRow()
            row.set_activatable(False)
            content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            content.set_spacing(2)
            content.set_margin_top(6)
            content.set_margin_bottom(6)
            content.set_margin_start(12)
            content.set_margin_end(12)
            title = Gtk.Label(label=_("No rules of your own yet"), xalign=0)
            title.set_margin_top(4)
            path = Gtk.Label(label=directory, xalign=0)
            path.set_margin_bottom(2)
            path.add_css_class("monospace")
            path.add_css_class("caption")
            path.add_css_class("dimmed")
            path.set_ellipsize(Pango.EllipsizeMode.MIDDLE)
            content.append(title)
            content.append(path)
            row.set_child(content)
            self.my_rules_list.append(row)

        folder = Adw.ActionRow(title=_("Open Rules Folder"))
        folder.set_activatable(True)
        chevron = Gtk.Image.new_from_icon_name("go-next-symbolic")
        chevron.add_css_class("dim-label")
        folder.add_suffix(chevron)
        folder.connect("activated", self._on_open_folder)
        self.my_rules_list.append(folder)

    def _fill_system_rules(self, state) -> None:
        self._clear(self.system_rules_list)
        for pack in state.rules.loaded:
            count = self._scenes_per_pack.get(pack, 0)
            description = catalogue.pack_description(pack, count)
            if description is None:
                description = ngettext("{n} scene", "{n} scenes", count).format(
                    n=self.ctx.formatter.count(count)
                )
            row = Adw.ActionRow(
                title=catalogue.pack_name(pack),
                subtitle=description,
            )
            row.set_activatable(False)
            inset_action_row(row)
            suffix = Gtk.Label(label=pack)
            suffix.add_css_class("monospace")
            suffix.add_css_class("caption")
            suffix.add_css_class("dimmed")
            row.add_suffix(suffix)
            self.system_rules_list.append(row)

    def _clear(self, box: Gtk.ListBox) -> None:
        child = box.get_first_child()
        while child is not None:
            following = child.get_next_sibling()
            box.remove(child)
            child = following

    # -- opening files -----------------------------------------------------

    def _on_open_file(self, button: Gtk.Button, path: str) -> None:
        try:
            Gio.AppInfo.launch_default_for_uri(Gio.File.new_for_path(path).get_uri(), None)
        except GLib.Error:
            self.ctx.toast(
                _("Could not open {file}").format(file=os.path.basename(path))
            )

    def _on_open_folder(self, row: Adw.ActionRow) -> None:
        directory = user_rule_dir()
        try:
            GLib.mkdir_with_parents(directory, 0o755)
            Gio.File.new_for_path(directory).launch(None, None)
        except GLib.Error:
            self.ctx.toast(_("Could not open the rules folder"))

    # -- reloading ---------------------------------------------------------

    def _on_reload_clicked(self, button: Gtk.Button) -> None:
        dialog = Adw.AlertDialog(
            heading=_("Reload the system rules?"),
            body=_(
                "Administrator rights are required. Identification keeps running "
                "while they load."
            ),
        )
        dialog.add_response("cancel", _("Cancel"))
        dialog.add_response("reload", _("Reload"))
        dialog.set_response_appearance("reload", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("cancel")
        dialog.set_close_response("cancel")
        dialog.connect("response", self._on_reload_response)
        self.reload_dialog = dialog
        dialog.present(self)

    def _on_reload_response(self, dialog: Adw.AlertDialog, response: str) -> None:
        if response != "reload":
            return
        self.ctx.run(
            self._reload_and_count, self._reload_done, self._reload_failed
        )

    def _reload_and_count(self):
        self.ctx.backend.reload()
        return self.ctx.backend.system_state()

    def _reload_done(self, state) -> None:
        self._system = state
        count = len(state.rules.loaded)
        self.ctx.toast(
            ngettext(
                "Loaded {n} rule pack", "Loaded {n} rule packs", count
            ).format(n=self.ctx.formatter.count(count))
        )
        self.ctx.on_changed("system", None)

    def _reload_failed(self, error) -> None:
        kind = getattr(error, "kind", "")
        if kind == "denied":
            self.ctx.toast(_("Administrator rights are required"))
        elif kind == "cancelled":
            self.ctx.toast(_("Reload was cancelled"))
        else:
            self.ctx.toast(error_description(error))

    def command_line(self) -> str:
        return "wident reload"
