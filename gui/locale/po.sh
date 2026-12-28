#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
# po.sh — io.kleinia.Workloads 的翻译流程（GNU gettext 工具链）
#
# 用法：bash gui/locale/po.sh <update|check|compile|policy>
#   update   从 gui/src 抽取 _() 与 ngettext()（ngettext:1,2），以及 fmt.py 里
#            自带的 _gettext() / _ngettext() 包装（_gettext、_ngettext:1,2），
#            写成 io.kleinia.Workloads.pot；把 io.kleinia.wident.policy.in 的
#            description/message 追加进模板，再用 msgmerge 更新 LINGUAS 里
#            每个 <lang>.po（缺失的 PO 由 msginit 生成）
#   check    msgfmt --check 每个 PO；空 msgstr、fuzzy、缺译都非零退出，
#            逐条列出（语言 + msgid）
#   compile  编译到 build-out/locale/<lang>/LC_MESSAGES/io.kleinia.Workloads.mo
#   policy   读编译好的 MO，把 io.kleinia.wident.policy.in 合成为
#            build-out/locale/io.kleinia.wident.policy（每个译文语言一个
#            xml:lang 子元素）
#
# 目录约定：本脚本所在目录即域目录（POT、PO、policy.in 都在这里），仓库根是
# 它的上两级；编译产物一律写进仓库根的 build-out/，不入库。
# 依赖：gettext（xgettext、msgmerge、msginit、msgfmt、msgattrib）与 python3。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
SRC="$ROOT/gui/src"
DOMAIN=io.kleinia.Workloads
POT="$HERE/$DOMAIN.pot"
POLICY_IN="$HERE/io.kleinia.wident.policy.in"
OUT="$ROOT/build-out/locale"
tmp=""

die() { echo "po.sh: ERROR: $*" >&2; exit 1; }
note() { echo "po.sh: $*" >&2; }
need() {
    command -v "$1" >/dev/null 2>&1 \
        || die "$1 not found; the translation flow needs the gettext package"
}

# LINGUAS：一行一个语言码，允许 # 注释与空行
linguae() {
    sed -e 's/#.*//' -e 's/[[:space:]]//g' "$HERE/LINGUAS" | sed '/^$/d'
}

usage() {
    awk 'NR > 1 && /^# ?po\.sh/ { started = 1 }
         NR > 1 && started && /^#/ { sub(/^# ?/, ""); print; next }
         started { exit }' "${BASH_SOURCE[0]}"
}

# 改写 POT / PO 头部：统一 UTF-8 字符集、去掉头部 fuzzy 标记、按语言写
# Plural-Forms，POT 的前四行说明改成这个域的说明。头部字段就地替换，其余
# 内容原样保留。
normalize_header() { # <pot|po> <path> <lang>
    python3 - "$1" "$2" "$3" "$DOMAIN" <<'PY'
import re
import sys

kind, path, lang, domain = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
text = open(path, encoding="utf-8").read()
lines = text.splitlines()

# 头部块：从文件开头到第一个空行（其中必须有 msgid ""）
header_end = len(lines)
for index, line in enumerate(lines):
    if line == "" and index > 0 and any(l.startswith("msgid") for l in lines[:index]):
        header_end = index
        break
block = lines[:header_end]
rest = lines[header_end:]
while rest and rest[0] == "":
    rest.pop(0)

comments = [line for line in block if line.startswith("#")]
flags = [line for line in block if line.startswith("#,")]
fields = []
for line in block:
    match = re.match(r'^"([^:]+):\s*(.*)\\n"$', line)
    if match:
        fields.append([match.group(1), match.group(2)])
    elif line.startswith('"') and line.endswith('"'):
        fields.append([line, None])   # 续行，原样带过

def set_field(key, value):
    for field in fields:
        if field[0] == key:
            field[1] = value
            return
    fields.append([key, value])

set_field("Content-Type", "text/plain; charset=UTF-8")
if kind == "po":
    set_field("Language", lang)
    plural = "nplurals=1; plural=0;" if lang.startswith("zh") \
        else "nplurals=2; plural=(n != 1);"
    set_field("Plural-Forms", plural)

if kind == "pot":
    comments = [
        "# Translation template of the Kleinia Workloads app (%s)," % domain,
        "# its desktop entry and its polkit action.",
        "# Copyright (c) 2026 The Kleinia Authors",
        "# This file is distributed under the same license as the %s package." % domain,
        "#",
    ]
flags = [flag for flag in flags if flag.strip() != "#, fuzzy"]

out = []
out.extend(comments)
out.extend(flags)
out.append('msgid ""')
out.append('msgstr ""')
for key, value in fields:
    if value is None:
        out.append(key)
    else:
        out.append('"%s: %s\\n"' % (key, value))
out.append("")
out.extend(rest)
open(path, "w", encoding="utf-8").write("\n".join(out).rstrip("\n") + "\n")
PY
}

cmd_update() {
    need xgettext
    need msgmerge
    need msginit
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT

    local -a sources=()
    if [ -d "$SRC" ]; then
        while IFS= read -r file; do
            sources+=("$file")
        done < <(cd "$ROOT" && find gui/src -type f -name '*.py' \
                    -not -path '*/__pycache__/*' | sort)
    else
        note "gui/src does not exist yet; the template carries the polkit strings only"
    fi

    if [ "${#sources[@]}" -gt 0 ]; then
        # _gettext / _ngettext are the wrappers fmt.py puts in front of the
        # translation object; without them the Formatter's msgids ("{n} min",
        # "just now", "Yesterday {time}") never reach the template.
        ( cd "$ROOT" && xgettext \
            --language=Python \
            --keyword=_ \
            --keyword=ngettext:1,2 \
            --keyword=_gettext \
            --keyword=_ngettext:1,2 \
            --from-code=UTF-8 \
            --force-po \
            --add-location=file \
            --package-name="$DOMAIN" \
            --package-version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -1)" \
            --msgid-bugs-address="https://kleinia.io/wident/issues" \
            -o "$tmp/extracted.pot" "${sources[@]}" )
    else
        : > "$tmp/empty.py"
        xgettext \
            --language=Python \
            --from-code=UTF-8 \
            --force-po \
            --package-name="$DOMAIN" \
            -o "$tmp/extracted.pot" "$tmp/empty.py"
    fi

    # polkit 动作文本走同一个域：描述与询问语作为 msgid 追加进模板，
    # 已经由 Python 源码带进来的 msgid 不重复追加
    python3 - "$tmp/extracted.pot" "$POT" "$POLICY_IN" <<'PY'
import pathlib
import sys
import xml.etree.ElementTree as ET

extracted = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
policy_in = pathlib.Path(sys.argv[3]).read_text(encoding="utf-8")
action = ET.fromstring(policy_in)
strings = []
for tag in ("description", "message"):
    for element in action.findall(tag):
        text = (element.text or "").strip()
        if text and text not in strings:
            strings.append(text)

body = extracted.rstrip("\n")
for text in strings:
    if 'msgid "%s"' % text in body:
        continue
    body += ('\n\n#: %s\nmsgid "%s"\nmsgstr ""'
             % ("gui/locale/io.kleinia.wident.policy.in", text))
pathlib.Path(sys.argv[2]).write_text(body + "\n", encoding="utf-8")
PY
    normalize_header pot "$POT" ""

    local lang po
    while IFS= read -r lang; do
        po="$HERE/$lang.po"
        if [ ! -f "$po" ]; then
            note "$lang is listed in LINGUAS but $lang.po does not exist; creating it"
            msginit --no-translator --locale="$lang" -i "$POT" -o "$po" >/dev/null
        fi
        msgmerge --quiet --no-wrap -o "$po.merged" "$po" "$POT"
        mv "$po.merged" "$po"
        normalize_header po "$po" "$lang"
    done < <(linguae)
    note "template and $(linguae | wc -l) translation(s) updated"
}

cmd_check() {
    need msgfmt
    need msgattrib
    local status=0 lang po missing fuzzy
    while IFS= read -r lang; do
        po="$HERE/$lang.po"
        [ -f "$po" ] || die "$lang is listed in LINGUAS but $lang.po does not exist (run: po.sh update)"
        # --check 覆盖 --check-format / --check-header；不叠加
        # --check-compatibility：它按 X/Open msgfmt 判定，会把 ngettext 的
        # msgstr[0] 复数形式当成致命错误
        if ! msgfmt --check -o /dev/null "$po"; then
            echo "po.sh: $lang.po: msgfmt --check failed" >&2
            status=1
        fi
        missing="$(msgattrib --untranslated --no-obsolete --no-wrap "$po" \
                   | sed -n 's/^msgid "\(.*\)"$/\1/p' | sed '/^$/d')"
        if [ -n "$missing" ]; then
            while IFS= read -r text; do
                echo "po.sh: $lang.po: missing translation: $text" >&2
            done <<< "$missing"
            status=1
        fi
        fuzzy="$(msgattrib --only-fuzzy --no-obsolete --no-wrap "$po" \
                 | sed -n 's/^msgid "\(.*\)"$/\1/p' | sed '/^$/d')"
        if [ -n "$fuzzy" ]; then
            while IFS= read -r text; do
                echo "po.sh: $lang.po: fuzzy translation: $text" >&2
            done <<< "$fuzzy"
            status=1
        fi
    done < <(linguae)
    [ "$status" -eq 0 ] || die "translations are incomplete or fuzzy (see the lines above)"
    note "every message of every PO is translated and none is fuzzy"
}

cmd_compile() {
    need msgfmt
    local lang
    while IFS= read -r lang; do
        [ -f "$HERE/$lang.po" ] || die "$lang is listed in LINGUAS but $lang.po does not exist (run: po.sh update)"
        mkdir -p "$OUT/$lang/LC_MESSAGES"
        msgfmt -o "$OUT/$lang/LC_MESSAGES/$DOMAIN.mo" "$HERE/$lang.po"
    done < <(linguae)
    note "compiled $(linguae | wc -l) catalog(s) into $OUT"
}

cmd_policy() {
    local lang
    while IFS= read -r lang; do
        [ -f "$OUT/$lang/LC_MESSAGES/$DOMAIN.mo" ] \
            || die "$OUT/$lang/LC_MESSAGES/$DOMAIN.mo is missing (run: po.sh compile)"
    done < <(linguae)
    mkdir -p "$OUT"
    python3 - "$POLICY_IN" "$OUT/io.kleinia.wident.policy" "$OUT" "$DOMAIN" "$(linguae | tr '\n' ' ')" <<'PY'
import pathlib
import struct
import sys
import xml.etree.ElementTree as ET

policy_in, out_path, locale_dir, domain, langs = sys.argv[1:6]

XLANG = "{http://www.w3.org/XML/1998/namespace}lang"
XMLNS = "http://www.w3.org/XML/1998/namespace"


def read_mo(path):
    data = pathlib.Path(path).read_bytes()
    magic, revision, count, orig_off, trans_off = struct.unpack("<5I", data[:20])
    if magic == 0x950412de:
        order = "<"
    elif magic == 0xde120495:
        order = ">"
    else:
        raise SystemExit("po.sh: %s is not a GNU MO catalog" % path)
    magic, revision, count, orig_off, trans_off = struct.unpack(order + "5I", data[:20])
    catalog = {}
    for index in range(count):
        olen, ooff = struct.unpack(order + "2I", data[orig_off + 8 * index:orig_off + 8 * index + 8])
        tlen, toff = struct.unpack(order + "2I", data[trans_off + 8 * index:trans_off + 8 * index + 8])
        msgid = data[ooff:ooff + olen].split(b"\0")[0]
        msgstr = data[toff:toff + tlen].split(b"\0")[0]
        catalog[msgid.decode("utf-8")] = msgstr.decode("utf-8")
    return catalog


catalogs = {}
for lang in langs.split():
    path = pathlib.Path(locale_dir) / lang / "LC_MESSAGES" / (domain + ".mo")
    catalogs[lang] = read_mo(path)

action = ET.fromstring(pathlib.Path(policy_in).read_text(encoding="utf-8"))
root = ET.Element("policyconfig")
vendor = ET.SubElement(root, "vendor")
vendor.text = "The Kleinia Authors"
root.append(action)

for tag in ("description", "message"):
    originals = [element for element in action
                 if element.tag == tag and XLANG not in element.attrib]
    for element in originals:
        text = (element.text or "").strip()
        position = list(action).index(element) + 1
        for lang, catalog in catalogs.items():
            translated = catalog.get(text)
            if not translated or translated == text:
                continue
            localized = ET.Element(tag, {XLANG: lang})
            localized.text = translated
            action.insert(position, localized)
            position += 1

ET.register_namespace("xml", XMLNS)
ET.indent(root, space="  ")
header = (
    '<?xml version="1.0" encoding="UTF-8"?>\n'
    "<!--\n"
    "  SPDX-License-Identifier: Apache-2.0\n"
    "  Copyright (c) 2026 The Kleinia Authors\n"
    "\n"
    "  polkit action of the Reload method of io.kleinia.Classify1, with the\n"
    "  translations compiled from gui/locale. Generated by gui/locale/po.sh\n"
    "  policy; do not edit.\n"
    "-->\n"
    '<!DOCTYPE policyconfig PUBLIC "-//freedesktop//DTD PolicyKit Policy Configuration 1.0//EN"\n'
    ' "http://www.freedesktop.org/standards/PolicyKit/1/policyconfig.dtd">\n'
)
pathlib.Path(out_path).write_text(
    header + ET.tostring(root, encoding="unicode") + "\n", encoding="utf-8")
PY
    note "wrote $OUT/io.kleinia.wident.policy for: $(linguae | tr '\n' ' ')"
}

case "${1:-}" in
    update)  cmd_update ;;
    check)   cmd_check ;;
    compile) cmd_compile ;;
    policy)  cmd_policy ;;
    *)       usage; exit 2 ;;
esac
