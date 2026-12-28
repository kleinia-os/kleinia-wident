# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Number, duration and time formatting for the window.

`Formatter` is a pure formatter: it never reads the clock unless a caller
leaves a time out, and every sentence it builds goes through a translation
object so tests can pin the wording. The object needs ``gettext`` and
``ngettext``; `i18n` itself qualifies, and a fake one makes the tests
independent of the installed catalogues.

The language decides the rules, not the translation object: a language
whose primary tag is ``zh`` uses the Chinese rules (万 and 亿, 分 and 秒,
昨天), everything else the English ones. That is what the design asks for:
the same numbers and durations everywhere the window shows them.

Durations below one second are shown in milliseconds, below one minute in
seconds with one decimal, below one hour in minutes and seconds, and above
that in hours and minutes. Zero minutes or seconds are omitted, so a whole
hour reads "1 小时" or "1h" and not "1 小时 0 分".
"""

from __future__ import annotations

import time
from typing import Any

from . import i18n

_MONTHS = (
    "Jan",
    "Feb",
    "Mar",
    "Apr",
    "May",
    "Jun",
    "Jul",
    "Aug",
    "Sep",
    "Oct",
    "Nov",
    "Dec",
)

_DAY_MS = 86_400_000
_HOUR_MS = 3_600_000
_MINUTE_MS = 60_000


def _three_significant(value: float) -> str:
    text = f"{value:.3g}"
    if "e" in text or "E" in text:
        text = f"{value:.0f}"
    return text


def _scaled(n: int, scales: tuple[tuple[int, str], ...]) -> str:
    """``n`` in the largest unit of ``scales`` that fits, three digits.

    ``scales`` runs from the largest unit to the smallest. A value that
    rounds up to four digits at three significant digits is promoted to the
    next larger unit, so 999999 reads "1 M" and not "1000 K".
    """
    for index, (scale, suffix) in enumerate(scales):
        if n < scale:
            continue
        value = n / scale
        text = _three_significant(value)
        if text == "1000" and index > 0:
            scale, suffix = scales[index - 1]
            text = _three_significant(n / scale)
        return f"{text}{suffix}"
    raise ValueError("no scale fits a value below the first unit")


class Formatter:
    """Formats the numbers of the window in the rules of ``language``."""

    def __init__(self, language: str, translations: Any | None = None) -> None:
        self.language = language
        primary = language.split("-", 1)[0].split("_", 1)[0].lower()
        self._chinese = primary == "zh"
        self._translations = translations if translations is not None else i18n

    @property
    def chinese(self) -> bool:
        """Whether the Chinese rules are in use."""
        return self._chinese

    def _gettext(self, message: str) -> str:
        return self._translations.gettext(message)

    def _ngettext(self, singular: str, plural: str, n: int) -> str:
        return self._translations.ngettext(singular, plural, n)

    def list_separator(self) -> str:
        """The separator between items of one sentence."""
        return "，" if self._chinese else ", "

    def count(self, n: int) -> str:
        """A count of things: exact below 100000, short above it."""
        n = int(n)
        if n < 0:
            raise ValueError(f"count {n} is negative")
        if n < 100_000:
            return f"{n:,}"
        if self._chinese:
            if n >= 99_995_000:
                return f"{_three_significant(n / 100_000_000)} 亿"
            return f"{_three_significant(n / 10_000)} 万"
        return _scaled(n, ((1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")))

    def duration_clock(self, ms: int) -> str:
        """A length of time, compact, as the chart and the rows show it."""
        ms = max(0, int(ms))
        if ms < 1_000:
            return f"{ms} ms"
        if ms < 59_950:
            return f"{ms / 1_000:.1f} s"
        seconds = int(round(ms / 1_000))
        minutes, seconds = divmod(seconds, 60)
        if minutes < 60:
            if self._chinese:
                if seconds:
                    return f"{minutes} 分 {seconds} 秒"
                return f"{minutes} 分"
            if seconds:
                return f"{minutes}m {seconds}s"
            return f"{minutes}m"
        hours, minutes = divmod(minutes, 60)
        if self._chinese:
            if minutes:
                return f"{hours} 小时 {minutes} 分"
            return f"{hours} 小时"
        if minutes:
            return f"{hours}h {minutes}m"
        return f"{hours}h"

    def held_for(self, ms: int) -> str:
        """The sentence fragment "held for 13 min" / "已保持 13 分钟"."""
        ms = max(0, int(ms))
        if ms < _MINUTE_MS:
            n = max(1, int(round(ms / 1_000)))
            duration = self._ngettext("{n} s", "{n} s", n).format(n=n)
        elif ms < _HOUR_MS:
            minutes, seconds = divmod(int(round(ms / 1_000)), 60)
            if seconds:
                duration = self._ngettext(
                    "{n} min {s} s", "{n} min {s} s", minutes
                ).format(n=minutes, s=seconds)
            else:
                duration = self._ngettext("{n} min", "{n} min", minutes).format(
                    n=minutes
                )
        else:
            hours = max(1, int(round(ms / _HOUR_MS)))
            duration = self._ngettext("{n} h", "{n} h", hours).format(n=hours)
        return self._gettext("held for {duration}").format(duration=duration)

    def relative(self, ms_ago: int, now_ms: int | None = None) -> str:
        """When something happened, relative to ``now_ms``.

        `now_ms` defaults to the wall clock so a caller that has a snapshot
        timestamp can pass it and get a stable result; the window passes
        the timestamp of the snapshot it is showing.
        """
        ago = max(0, int(ms_ago))
        if ago < _MINUTE_MS:
            return self._gettext("just now")
        if ago < _HOUR_MS:
            n = max(1, int(round(ago / _MINUTE_MS)))
            return self._gettext("{n} min ago").format(n=n)
        if ago < _DAY_MS:
            n = max(1, int(round(ago / _HOUR_MS)))
            return self._gettext("{n} h ago").format(n=n)
        now = time.time() if now_ms is None else now_ms / 1_000
        stamp = time.localtime(now - ago / 1_000)
        today = time.localtime(now)
        clock = self.clock(int((now - ago / 1_000) * 1_000))
        yesterday = time.localtime(now - _DAY_MS / 1_000)
        if (
            stamp.tm_year == yesterday.tm_year
            and stamp.tm_yday == yesterday.tm_yday
            and not (stamp.tm_year == today.tm_year and stamp.tm_yday == today.tm_yday)
        ):
            return self._gettext("Yesterday {time}").format(time=clock)
        if self._chinese:
            return f"{stamp.tm_mon}月{stamp.tm_mday}日 {clock}"
        return f"{_MONTHS[stamp.tm_mon - 1]} {stamp.tm_mday} {clock}"

    def clock(self, ms_epoch: int) -> str:
        """The wall clock time of ``ms_epoch`` as 24 hour ``%H:%M``."""
        stamp = time.localtime(ms_epoch / 1_000)
        return f"{stamp.tm_hour:02d}:{stamp.tm_min:02d}"

    def now_word(self) -> str:
        """The word the last chart tick uses instead of a clock time."""
        return self._gettext("Now")

    def minutes(self, n: int) -> str:
        """A number of minutes as a duration phrase, for the summary."""
        n = max(0, int(n))
        return self._ngettext("{n} min", "{n} min", n).format(n=n)

    def percent(self, confidence: float) -> str:
        """A confidence as a whole percentage."""
        value = int(confidence * 100 + 0.5)
        value = min(100, max(0, value))
        return f"{value}%"
