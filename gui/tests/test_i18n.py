#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Translation gate of the Workloads app.

Checked against the files in gui/locale and gui/src:

  * every msgid a Python source passes to `_()`, `ngettext()` or the
    Formatter's `_gettext()` / `_ngettext()` wrappers is in the gettext
    template, so a string can never reach the interface without a slot to
    translate it; a counted sentence is registered as one entry whose msgid
    is the singular and whose msgid_plural is the plural;
  * every live entry of zh_CN.po carries a translation and none is fuzzy
    (obsolete entries are translations prepared ahead of the page that will
    use them, not part of the interface yet);
  * the desktop entry and the AppStream metadata carry their zh_CN text;
  * the polkit action produced by `po.sh policy` carries xml:lang="zh_CN"
    elements with translated text.

The tests read the repository only; they need gettext's msgfmt to compile the
catalog for the polkit check and skip that single check where it is missing.
"""

import ast
import os
import re
import shutil
import subprocess
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
GUI = os.path.dirname(HERE)
ROOT = os.path.dirname(GUI)
SRC = os.path.join(GUI, "src")
LOCALE = os.path.join(GUI, "locale")
POT = os.path.join(LOCALE, "io.kleinia.Workloads.pot")
PO = os.path.join(LOCALE, "zh_CN.po")
DESKTOP = os.path.join(GUI, "io.kleinia.Workloads.desktop.in")
METAINFO = os.path.join(GUI, "io.kleinia.Workloads.metainfo.xml")
POLICY = os.path.join(ROOT, "build-out", "locale", "io.kleinia.wident.policy")

# the translation entry points of the package: gettext's own two and the two
# wrappers fmt.py puts in front of the injected translation object
GETTEXT_CALLS = {"_", "ngettext", "_gettext", "_ngettext"}


def _unescape(literal):
    return (literal.replace('\\"', '"').replace("\\n", "\n")
            .replace("\\\\", "\\"))


def parse_catalog(path):
    """The entries of a PO or POT file as dicts.

    Each entry has msgid, msgid_plural (or None), msgstr (list; one item per
    plural form), fuzzy and obsolete. The header entry (empty msgid) is not
    returned.
    """
    entries = []
    block = []

    def flush():
        if not block:
            return
        entry = {"msgid": "", "plural": None, "msgstr": [],
                 "fuzzy": False, "obsolete": False}
        key = None
        for line in block:
            if line.startswith("#~"):
                entry["obsolete"] = True
                line = line[2:].lstrip()
                if not line:
                    continue
            if line.startswith("#,"):
                if "fuzzy" in line:
                    entry["fuzzy"] = True
                continue
            if line.startswith("#"):
                continue
            match = re.match(r'^(msgid_plural|msgid|msgstr(?:\[\d+\])?) +"(.*)"$',
                             line)
            if match:
                key = match.group(1)
                text = _unescape(match.group(2))
                if key == "msgid":
                    entry["msgid"] = text
                elif key == "msgid_plural":
                    entry["plural"] = text
                else:
                    entry["msgstr"].append(text)
                continue
            if line.startswith('"') and line.endswith('"') and key is not None:
                text = _unescape(line[1:-1])
                if key == "msgid":
                    entry["msgid"] += text
                elif key == "msgid_plural":
                    entry["plural"] += text
                else:
                    entry["msgstr"][-1] += text
        if entry["msgid"] or entry["msgstr"]:
            entries.append(entry)

    with open(path, encoding="utf-8") as handle:
        for raw in handle.read().splitlines():
            if raw.strip():
                block.append(raw)
            else:
                flush()
                block = []
    flush()
    return [entry for entry in entries if entry["msgid"]]


def source_strings():
    """Every literal passed to a gettext entry point under gui/src.

    Returns the strings as (msgid, msgid_plural or None, location). A call
    whose arguments are variables — the wrappers in i18n.py and fmt.py
    forwarding to the catalog — carries no literal and adds nothing.
    """
    strings = []
    for base, directories, files in os.walk(SRC):
        directories[:] = sorted(d for d in directories if d != "__pycache__")
        for name in sorted(files):
            if not name.endswith(".py"):
                continue
            path = os.path.join(base, name)
            with open(path, encoding="utf-8") as handle:
                tree = ast.parse(handle.read(), filename=path)
            for node in ast.walk(tree):
                if not isinstance(node, ast.Call):
                    continue
                function = node.func
                if isinstance(function, ast.Name):
                    call = function.id
                elif isinstance(function, ast.Attribute):
                    call = function.attr
                else:
                    continue
                if call not in GETTEXT_CALLS:
                    continue
                arguments = node.args
                if not arguments:
                    continue
                literals = []
                for argument in arguments[:2 if call != "_" else 1]:
                    if isinstance(argument, ast.Constant) and \
                            isinstance(argument.value, str):
                        literals.append(argument.value)
                if not literals:
                    continue
                location = "%s:%d" % (os.path.relpath(path, ROOT), node.lineno)
                plural = literals[1] if len(literals) > 1 else None
                strings.append((literals[0], plural, location))
    return strings


class TemplateCoversSourceTest(unittest.TestCase):
    def test_every_source_string_is_in_the_template(self):
        if not os.path.exists(POT):
            self.skipTest("no template; run gui/locale/po.sh update")
        template = {entry["msgid"] for entry in parse_catalog(POT)}
        strings = source_strings()
        missing = sorted({(text, where) for text, _, where in strings
                          if text not in template})
        for text, where in missing:
            with self.subTest(msgid=text):
                self.fail("%s uses %r but the template does not carry it "
                          "(run: gui/locale/po.sh update)" % (where, text))

    def test_plural_forms_are_in_the_template(self):
        if not os.path.exists(POT):
            self.skipTest("no template; run gui/locale/po.sh update")
        # A plural form is registered by the entry that pairs it with the
        # singular: the singular is the entry's msgid and the plural is its
        # msgid_plural.
        pairs = {(entry["msgid"], entry["plural"])
                 for entry in parse_catalog(POT)}
        strings = source_strings()
        missing = sorted({(text, plural, where) for text, plural, where in strings
                          if plural is not None and (text, plural) not in pairs})
        for text, plural, where in missing:
            with self.subTest(msgid=text, msgid_plural=plural):
                self.fail("%s uses %r with the plural form %r but the "
                          "template does not carry them as one entry"
                          % (where, text, plural))

class ChineseCatalogTest(unittest.TestCase):
    def setUp(self):
        if not os.path.exists(PO):
            self.skipTest("no zh_CN.po; run gui/locale/po.sh update")
        self.entries = [entry for entry in parse_catalog(PO)
                        if not entry["obsolete"]]

    def test_no_entry_with_an_empty_translation(self):
        empty = sorted(entry["msgid"] for entry in self.entries
                       if not all(form.strip() for form in entry["msgstr"]))
        for msgid in empty:
            with self.subTest(msgid=msgid):
                self.fail("zh_CN.po: %r has no translation" % msgid)

    def test_no_fuzzy_entry(self):
        fuzzy = sorted(entry["msgid"] for entry in self.entries
                       if entry["fuzzy"])
        for msgid in fuzzy:
            with self.subTest(msgid=msgid):
                self.fail("zh_CN.po: %r is fuzzy" % msgid)

    def test_every_template_string_is_translated(self):
        if not os.path.exists(POT):
            self.skipTest("no template; run gui/locale/po.sh update")
        translated = {entry["msgid"] for entry in self.entries}
        missing = sorted({entry["msgid"] for entry in parse_catalog(POT)}
                         - translated)
        for msgid in missing:
            with self.subTest(msgid=msgid):
                self.fail("zh_CN.po misses %r" % msgid)

    def test_linguas_lists_the_language(self):
        with open(os.path.join(LOCALE, "LINGUAS"), encoding="utf-8") as handle:
            languages = [line.split("#")[0].strip()
                         for line in handle if line.split("#")[0].strip()]
        self.assertIn("zh_CN", languages)

    def test_catalog_is_utf8(self):
        with open(PO, encoding="utf-8") as handle:
            self.assertIn('"Content-Type: text/plain; charset=UTF-8\\n"',
                          handle.read())


class DesktopAndMetadataTest(unittest.TestCase):
    def test_desktop_entry_is_translated(self):
        with open(DESKTOP, encoding="utf-8") as handle:
            text = handle.read()
        self.assertIn("Name[zh_CN]=", text)
        self.assertIn("Comment[zh_CN]=", text)

    def test_metainfo_is_translated(self):
        with open(METAINFO, encoding="utf-8") as handle:
            text = handle.read()
        self.assertIn('<name xml:lang="zh_CN">', text)
        self.assertIn('<summary xml:lang="zh_CN">', text)
        self.assertIn('<p xml:lang="zh_CN">', text)


class PolkitPolicyTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not shutil.which("msgfmt"):
            raise unittest.SkipTest("msgfmt is not installed")
        script = os.path.join(LOCALE, "po.sh")
        for command in ("compile", "policy"):
            result = subprocess.run(["bash", script, command], cwd=ROOT,
                                    stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE, text=True)
            if result.returncode != 0:
                raise AssertionError("po.sh %s failed:\n%s"
                                     % (command, result.stderr))

    def test_policy_has_translated_elements(self):
        with open(POLICY, encoding="utf-8") as handle:
            text = handle.read()
        self.assertIn('<description xml:lang="zh_CN">', text)
        self.assertIn('<message xml:lang="zh_CN">', text)

    def test_policy_keeps_the_action_and_its_defaults(self):
        with open(POLICY, encoding="utf-8") as handle:
            text = handle.read()
        self.assertIn('<action id="io.kleinia.wident.reload">', text)
        self.assertIn("<allow_active>auth_admin_keep</allow_active>", text)
        self.assertNotIn('xml:lang="zh_CN"></', text)


if __name__ == "__main__":
    unittest.main()
