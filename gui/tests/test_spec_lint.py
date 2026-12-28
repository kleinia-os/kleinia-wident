#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Interface rules of the Workloads app, enforced by scanning gui/src.

  * no colour literals in code: the series colours live in
    gui/data/series.json, everything else follows the theme;
  * no font sizes and no pixel lengths: type comes from the libadwaita text
    styles, lengths from the spacing scale (0, 2, 4 inside a control, 6/12/18/
    24/36/48 between them, i.e. plain multiples of 6);
  * margins, spacing and padding take those numbers only;
  * only the style classes libadwaita 1.9 documents — a class it does not
    know renders as nothing and hides the mistake;
  * no widget or function deprecated in libadwaita 1.9 and GTK 4: the about
    and alert dialogs are Adw.AboutDialog / Adw.AlertDialog presented with
    Adw.Dialog.present, and a Gtk.ListBox never stands in for a sidebar.

A tree without gui/src passes: the scan looks at the files that exist.
"""

import ast
import os
import re
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
GUI = os.path.dirname(HERE)
ROOT = os.path.dirname(GUI)
SRC = os.path.join(GUI, "src")

COLOUR = re.compile(r"#[0-9a-fA-F]{3,8}\b")
FONT_SIZE = re.compile(r"\bset_font_size\b|\bfont-size\b|\bpx\b")
DEPRECATED = ("PreferencesWindow", "MessageDialog", "show_about_dialog",
              "show_alert_dialog")

# the setters and the constructor keywords that place things
SPACING_CALLS = {"set_margin", "set_margin_top", "set_margin_bottom",
                 "set_margin_start", "set_margin_end", "set_spacing",
                 "set_padding", "set_padding_top", "set_padding_bottom",
                 "set_padding_start", "set_padding_end"}
SPACING_KEYWORDS = {"margin", "margin_top", "margin_bottom", "margin_start",
                    "margin_end", "spacing"}

# The style classes libadwaita 1.9 documents (text styles, then widget
# styles). A class outside this set is either a typo or a class libadwaita
# dropped, and renders as nothing.
STYLE_CLASSES = {
    # text styles
    "title-1", "title-2", "title-3", "title-4",
    "heading", "body", "caption", "dimmed", "accent", "success", "warning",
    "error", "monospace", "numeric",
    # widget styles
    "card", "boxed-list", "pill", "flat", "circular", "dim-label",
    "suggested-action", "destructive-action", "toolbar", "data-table",
    "icon-button", "image-button", "badge", "navigation-sidebar", "view",
    "rich-list", "preferences", "property", "toast", "banner", "osd", "link",
}


def python_files():
    for base, directories, files in os.walk(SRC):
        directories[:] = sorted(d for d in directories if d != "__pycache__")
        for name in sorted(files):
            if name.endswith(".py"):
                yield os.path.join(base, name)


def allowed_length(value):
    """0 / 2 / 4 inside a control, or a multiple of the 6px scale."""
    return value in (0, 2, 4) or (value > 0 and value % 6 == 0)


def spacing_calls(tree):
    """Calls and keywords that set a length: (line, name, value)."""
    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            function = node.func
            if isinstance(function, ast.Attribute) and \
                    function.attr in SPACING_CALLS:
                for argument in node.args:
                    if isinstance(argument, ast.Constant) and \
                            isinstance(argument.value, (int, float)):
                        yield node.lineno, function.attr, argument.value
            for keyword in node.keywords:
                if keyword.arg in SPACING_KEYWORDS and \
                        isinstance(keyword.value, ast.Constant) and \
                        isinstance(keyword.value.value, (int, float)):
                    yield node.lineno, keyword.arg, keyword.value.value


def style_class_calls(tree):
    """Calls that name a style class: (line, value)."""
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        function = node.func
        name = function.id if isinstance(function, ast.Name) else \
            function.attr if isinstance(function, ast.Attribute) else None
        if name not in ("set_css_class", "add_css_class"):
            continue
        for argument in node.args:
            if isinstance(argument, ast.Constant) and \
                    isinstance(argument.value, str):
                yield node.lineno, argument.value


class SourceScanTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.sources = {}
        for path in python_files():
            with open(path, encoding="utf-8") as handle:
                text = handle.read()
            cls.sources[os.path.relpath(path, ROOT)] = (text,
                                                        ast.parse(text))

    def test_no_colour_literals(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (text, _) in self.sources.items():
            for match in COLOUR.finditer(text):
                line = text.count("\n", 0, match.start()) + 1
                with self.subTest(file=name, line=line):
                    self.fail("%s:%d has the colour literal %s; colours come "
                              "from the theme and from gui/data/series.json"
                              % (name, line, match.group(0)))

    def test_no_font_sizes_or_pixel_lengths(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (text, _) in self.sources.items():
            for match in FONT_SIZE.finditer(text):
                line = text.count("\n", 0, match.start()) + 1
                with self.subTest(file=name, line=line):
                    self.fail("%s:%d uses %r; type sizes come from the "
                              "libadwaita text styles and lengths from the "
                              "spacing scale" % (name, line, match.group(0)))

    def test_no_deprecated_widgets(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (text, _) in self.sources.items():
            for symbol in DEPRECATED:
                if symbol in text:
                    line = text.count("\n", 0, text.index(symbol)) + 1
                    with self.subTest(file=name, line=line):
                        self.fail("%s:%d names %s, which libadwaita 1.9 "
                                  "deprecates (use Adw.AboutDialog or "
                                  "Adw.AlertDialog presented with "
                                  "Adw.Dialog.present)" % (name, line, symbol))

    def test_list_box_is_never_a_sidebar(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (text, _) in self.sources.items():
            if "Gtk.ListBox" in text and "navigation-sidebar" in text:
                self.fail("%s puts Gtk.ListBox and the navigation-sidebar "
                          "style class in one file; the sidebar is an "
                          "Adw.Sidebar" % name)

    def test_spacing_uses_the_scale(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (_, tree) in self.sources.items():
            for line, call, value in spacing_calls(tree):
                if allowed_length(value):
                    continue
                with self.subTest(file=name, line=line):
                    self.fail("%s:%d calls %s(%r); margins, spacing and "
                              "padding take 0, 2, 4 or a multiple of 6"
                              % (name, line, call, value))

    def test_style_classes_are_known(self):
        if not self.sources:
            self.skipTest("gui/src holds no Python source yet")
        for name, (_, tree) in self.sources.items():
            for line, value in style_class_calls(tree):
                if value in STYLE_CLASSES:
                    continue
                with self.subTest(file=name, line=line):
                    self.fail("%s:%d adds the style class %r, which "
                              "libadwaita 1.9 does not document"
                              % (name, line, value))


if __name__ == "__main__":
    unittest.main()
