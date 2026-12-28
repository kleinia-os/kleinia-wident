# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Translation lookup for the Kleinia Workloads window.

The gettext domain is ``io.kleinia.Workloads``. A catalogue is looked up in
the first of these directories that applies:

1. ``$KLEINIA_WORKLOADS_LOCALEDIR`` when it is set;
2. the source tree catalogue ``gui/locale``, but only when it holds a
   compiled ``io.kleinia.Workloads.mo`` for one of the languages in use, so
   a source checkout without translations still falls through;
3. ``/usr/share/locale``, where the package installs its catalogues.

`_` and `ngettext` are module-level functions, not frozen bound methods:
they read the translation installed at the moment they are called. Code
that did ``from .i18n import _`` therefore sees a catalogue swapped by
`set_language`, which is what the ``--locale`` option and the screenshot
runs rely on.

The module never changes the process locale; `set_language` sets
``LANGUAGE`` and rebuilds the translation with an explicit language list,
so a caller can switch back and forth without disturbing other libraries.
`configure` is the one place that calls ``locale.setlocale``; the
application calls it once at startup.
"""

from __future__ import annotations

import gettext as _gettext_module
import locale
import os

DOMAIN = "io.kleinia.Workloads"
_MO_NAME = DOMAIN + ".mo"

_translation: _gettext_module.NullTranslations = _gettext_module.NullTranslations()


def normalize_language(language: str | None) -> str | None:
    """Reduce ``language`` to a gettext language name, ``None`` when unset.

    ``zh-CN.UTF-8`` becomes ``zh_CN``; ``C`` and ``POSIX`` mean "no
    translation" and give ``None``. The locale modifier (``@latin``) and
    the codeset are dropped, since the catalogue lookup only needs the
    language and territory.
    """
    if not language:
        return None
    tag = language.split(":", 1)[0].split(".", 1)[0].split("@", 1)[0].strip()
    if not tag or tag in ("C", "POSIX"):
        return None
    return tag.replace("-", "_")


def _environment_languages() -> list[str]:
    """The languages the process asks for, most specific first."""
    for name in ("LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"):
        value = os.environ.get(name)
        if not value:
            continue
        tags = [normalize_language(part) for part in value.split(":")]
        tags = [tag for tag in tags if tag]
        if tags:
            return tags
    return []


def source_localedir() -> str:
    """The ``gui/locale`` directory of the source tree this file lives in."""
    return os.path.abspath(
        os.path.join(os.path.dirname(__file__), os.pardir, os.pardir, "locale")
    )


def localedir(languages: list[str] | None = None) -> str:
    """The catalogue directory to read, following the documented chain.

    ``languages`` defaults to the languages the environment asks for. The
    source tree directory is only chosen when it actually contains the
    catalogue of one of those languages: a checkout that has never been
    built must not shadow the installed catalogue.
    """
    override = os.environ.get("KLEINIA_WORKLOADS_LOCALEDIR")
    if override:
        return override
    if languages is None:
        languages = _environment_languages()
    source = source_localedir()
    for language in languages:
        candidate = os.path.join(source, language, "LC_MESSAGES", _MO_NAME)
        if os.path.isfile(candidate):
            return source
    return "/usr/share/locale"


def install_translations(translations: _gettext_module.NullTranslations) -> None:
    """Use ``translations`` for every later lookup.

    This is the injection point for tests and for the screenshot runner: a
    fake translation object needs only ``gettext`` and ``ngettext``.
    """
    global _translation
    _translation = translations


def set_language(language: str | None = None) -> None:
    """Rebuild the translation for ``language``.

    ``None`` keeps the languages of the environment. An explicit language
    also replaces ``LANGUAGE``, so code that reads it agrees with what this
    module loads; ``LC_ALL`` is left alone because overriding it would
    change number and date formatting across the process.
    """
    if language:
        tag = normalize_language(language)
        if tag is None:
            languages: list[str] = []
        else:
            languages = [tag]
            base = tag.split("_", 1)[0]
            if base != tag:
                languages.append(base)
        os.environ["LANGUAGE"] = ":".join(languages)
    else:
        languages = _environment_languages()
    install_translations(
        _gettext_module.translation(
            DOMAIN,
            localedir(languages),
            languages=languages or None,
            fallback=True,
        )
    )


def configure() -> None:
    """Adopt the locale of the environment, as a GTK application does.

    Called once by the application at startup. Tests and the screenshot
    runner skip it: the process locale must not depend on the machine that
    runs them.
    """
    locale.setlocale(locale.LC_ALL, "")


def gettext(message: str) -> str:
    """Translate ``message``; an unknown message id comes back unchanged."""
    return _translation.gettext(message)


def _(message: str) -> str:
    """Translate ``message``; the name the message tables call."""
    return _translation.gettext(message)


def ngettext(singular: str, plural: str, n: int) -> str:
    """Translate the plural form that applies to ``n``."""
    return _translation.ngettext(singular, plural, n)


set_language()
