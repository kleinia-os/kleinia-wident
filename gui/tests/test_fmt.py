# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the number, duration and time formatting."""

import os
import time
import unittest

from kleinia_workloads import i18n
from kleinia_workloads.fmt import Formatter


class ChineseMessages:
    """A translation object with the Chinese wording of the formatter."""

    MESSAGES = {
        "held for {duration}": "已保持 {duration}",
        "{n} min": "{n} 分钟",
        "{n} min {s} s": "{n} 分 {s} 秒",
        "{n} h": "{n} 小时",
        "{n} s": "{n} 秒",
        "{n} min ago": "{n} 分钟前",
        "{n} h ago": "{n} 小时前",
        "just now": "刚刚",
        "Yesterday {time}": "昨天 {time}",
        "Now": "现在",
    }

    def gettext(self, message):
        return self.MESSAGES.get(message, message)

    def ngettext(self, singular, plural, n):
        return self.MESSAGES.get(singular, singular)


def local_ms(year, month, day, hour, minute):
    return int(time.mktime((year, month, day, hour, minute, 0, 0, 0, -1)) * 1_000)


class CountTest(unittest.TestCase):
    def test_english_counts(self):
        formatter = Formatter("en")
        self.assertEqual(formatter.count(0), "0")
        self.assertEqual(formatter.count(999), "999")
        self.assertEqual(formatter.count(12_345), "12,345")
        self.assertEqual(formatter.count(99_999), "99,999")
        self.assertEqual(formatter.count(100_000), "100K")
        self.assertEqual(formatter.count(999_999), "1M")
        self.assertEqual(formatter.count(1_234_567), "1.23M")
        self.assertEqual(formatter.count(1_234_567_890), "1.23B")

    def test_chinese_counts(self):
        formatter = Formatter("zh_CN", ChineseMessages())
        self.assertEqual(formatter.count(99_999), "99,999")
        self.assertEqual(formatter.count(100_000), "10 万")
        self.assertEqual(formatter.count(123_456), "12.3 万")
        self.assertEqual(formatter.count(99_999_999), "1 亿")
        self.assertEqual(formatter.count(123_456_789), "1.23 亿")

    def test_negative_count_is_refused(self):
        with self.assertRaises(ValueError):
            Formatter("en").count(-1)


class DurationTest(unittest.TestCase):
    def test_english_durations(self):
        formatter = Formatter("en")
        self.assertEqual(formatter.duration_clock(0), "0 ms")
        self.assertEqual(formatter.duration_clock(420), "420 ms")
        self.assertEqual(formatter.duration_clock(999), "999 ms")
        self.assertEqual(formatter.duration_clock(1_200), "1.2 s")
        self.assertEqual(formatter.duration_clock(59_000), "59.0 s")
        self.assertEqual(formatter.duration_clock(192_000), "3m 12s")
        self.assertEqual(formatter.duration_clock(180_000), "3m")
        self.assertEqual(formatter.duration_clock(3_600_000), "1h")
        self.assertEqual(formatter.duration_clock(4_320_000), "1h 12m")

    def test_chinese_durations(self):
        formatter = Formatter("zh-CN", ChineseMessages())
        self.assertEqual(formatter.duration_clock(420), "420 ms")
        self.assertEqual(formatter.duration_clock(1_200), "1.2 s")
        self.assertEqual(formatter.duration_clock(192_000), "3 分 12 秒")
        self.assertEqual(formatter.duration_clock(180_000), "3 分")
        self.assertEqual(formatter.duration_clock(3_600_000), "1 小时")
        self.assertEqual(formatter.duration_clock(4_320_000), "1 小时 12 分")

    def test_held_for(self):
        english = Formatter("en")
        self.assertEqual(english.held_for(30_000), "held for 30 s")
        self.assertEqual(english.held_for(780_000), "held for 13 min")
        self.assertEqual(english.held_for(192_000), "held for 3 min 12 s")
        self.assertEqual(english.held_for(7_200_000), "held for 2 h")
        chinese = Formatter("zh_CN", ChineseMessages())
        self.assertEqual(chinese.held_for(30_000), "已保持 30 秒")
        self.assertEqual(chinese.held_for(780_000), "已保持 13 分钟")
        self.assertEqual(chinese.held_for(192_000), "已保持 3 分 12 秒")
        self.assertEqual(chinese.held_for(7_200_000), "已保持 2 小时")


class RelativeTest(unittest.TestCase):
    def test_short_intervals(self):
        english = Formatter("en")
        self.assertEqual(english.relative(0, now_ms=1_000_000), "just now")
        self.assertEqual(english.relative(59_999, now_ms=1_000_000), "just now")
        self.assertEqual(english.relative(180_000, now_ms=1_000_000), "3 min ago")
        self.assertEqual(english.relative(7_200_000, now_ms=1_000_000), "2 h ago")
        chinese = Formatter("zh_CN", ChineseMessages())
        self.assertEqual(chinese.relative(0, now_ms=1_000_000), "刚刚")
        self.assertEqual(chinese.relative(180_000, now_ms=1_000_000), "3 分钟前")
        self.assertEqual(chinese.relative(7_200_000, now_ms=1_000_000), "2 小时前")

    def test_yesterday_and_older(self):
        now = local_ms(2026, 12, 28, 15, 20)
        yesterday = local_ms(2026, 12, 27, 14, 20)
        older = local_ms(2026, 12, 25, 14, 20)
        english = Formatter("en")
        self.assertEqual(
            english.relative(now - yesterday, now_ms=now), "Yesterday 14:20"
        )
        self.assertEqual(english.relative(now - older, now_ms=now), "Dec 25 14:20")
        chinese = Formatter("zh_CN", ChineseMessages())
        self.assertEqual(
            chinese.relative(now - yesterday, now_ms=now), "昨天 14:20"
        )
        self.assertEqual(chinese.relative(now - older, now_ms=now), "12月25日 14:20")

    def test_today_is_relative_not_a_date(self):
        now = local_ms(2026, 12, 28, 15, 20)
        earlier = local_ms(2026, 12, 28, 9, 5)
        self.assertEqual(
            Formatter("en").relative(now - earlier, now_ms=now), "6 h ago"
        )


class ClockTest(unittest.TestCase):
    def test_clock_is_24_hour(self):
        formatter = Formatter("en")
        self.assertEqual(formatter.clock(local_ms(2026, 12, 28, 9, 5)), "09:05")
        self.assertEqual(formatter.clock(local_ms(2026, 12, 28, 23, 59)), "23:59")
        self.assertEqual(formatter.now_word(), "Now")
        self.assertEqual(
            Formatter("zh_CN", ChineseMessages()).now_word(), "现在"
        )

    def test_percent(self):
        formatter = Formatter("en")
        self.assertEqual(formatter.percent(0.0), "0%")
        self.assertEqual(formatter.percent(0.9), "90%")
        self.assertEqual(formatter.percent(0.905), "91%")
        self.assertEqual(formatter.percent(1.0), "100%")
        self.assertEqual(formatter.percent(1.5), "100%")

    def test_language_rules(self):
        self.assertTrue(Formatter("zh").chinese)
        self.assertTrue(Formatter("zh-CN").chinese)
        self.assertTrue(Formatter("zh_Hans_CN").chinese)
        self.assertFalse(Formatter("en_US").chinese)
        self.assertFalse(Formatter("de").chinese)
        self.assertEqual(Formatter("zh_CN").list_separator(), "，")
        self.assertEqual(Formatter("en").list_separator(), ", ")
        self.assertEqual(Formatter("en").minutes(21), "21 min")
        self.assertEqual(
            Formatter("zh_CN", ChineseMessages()).minutes(21), "21 分钟"
        )


class I18nWiringTest(unittest.TestCase):
    def tearDown(self):
        i18n.set_language("en")

    def test_normalize_language(self):
        self.assertEqual(i18n.normalize_language("zh-CN.UTF-8"), "zh_CN")
        self.assertEqual(i18n.normalize_language("de_DE@euro"), "de_DE")
        self.assertIsNone(i18n.normalize_language("C"))
        self.assertIsNone(i18n.normalize_language("POSIX"))
        self.assertIsNone(i18n.normalize_language(""))

    def test_saved_reference_sees_a_swapped_catalogue(self):
        saved_gettext = i18n._
        saved_ngettext = i18n.ngettext
        i18n.install_translations(ChineseMessages())
        self.assertEqual(saved_gettext("just now"), "刚刚")
        self.assertEqual(saved_ngettext("{n} min", "{n} min", 2), "{n} 分钟")
        i18n.set_language("en")
        self.assertEqual(saved_gettext("just now"), "just now")

    def test_localedir_override_wins(self):
        previous = os.environ.get("KLEINIA_WORKLOADS_LOCALEDIR")
        os.environ["KLEINIA_WORKLOADS_LOCALEDIR"] = "/tmp/some-catalogue"
        try:
            self.assertEqual(i18n.localedir(["zh_CN"]), "/tmp/some-catalogue")
        finally:
            if previous is None:
                del os.environ["KLEINIA_WORKLOADS_LOCALEDIR"]
            else:
                os.environ["KLEINIA_WORKLOADS_LOCALEDIR"] = previous


if __name__ == "__main__":
    unittest.main()
