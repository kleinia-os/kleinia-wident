# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the column widths of the loads table.

`column_widths` is the arithmetic of the table without a widget in sight: it
turns the width of the table into the fixed width of every column. Its one
invariant is that the widths add up to the width of the table to the pixel,
at every width the table can have and with and without the memory column.
The rest of the file checks that the design's proportions, gaps and insets
survive that arithmetic.
"""

import unittest

from kleinia_workloads.pages import loads


class ColumnWidthsTest(unittest.TestCase):
    def test_the_widths_take_up_the_table_exactly(self):
        for wide in (True, False):
            for width in range(300, 1501):
                with self.subTest(wide=wide, width=width):
                    self.assertEqual(sum(loads.column_widths(width, wide)), width)

    def test_every_column_keeps_a_pixel(self):
        for wide in (True, False):
            for width in (loads.MINIMUM_TABLE_WIDTH, 300, 732, 1500):
                with self.subTest(wide=wide, width=width):
                    widths = loads.column_widths(width, wide)
                    self.assertEqual(len(widths), 6 if wide else 5)
                    self.assertTrue(all(value >= 1 for value in widths), widths)
                    self.assertEqual(widths[-1], loads.CHEVRON_WIDTH + loads.CHEVRON_END)

    def test_the_widths_of_732_stay_where_the_design_put_them(self):
        # The width of a table in the default window, one pixel narrower than
        # the widths this table used to round on their own. The program, the
        # scene and the three need columns kept their place to within a pixel.
        for got, expected in zip(
            loads.column_widths(732, True), (176, 153, 125, 125, 125, 30)
        ):
            self.assertLessEqual(abs(got - expected), 1, got)
        for got, expected in zip(
            loads.column_widths(732, False), (209, 183, 155, 155, 30)
        ):
            self.assertLessEqual(abs(got - expected), 1, got)

    def test_the_program_column_takes_the_widest_share(self):
        for width in (300, 500, 732, 1000, 1500):
            with self.subTest(width=width):
                program, scene, cpu, disk, memory, chevron = loads.column_widths(
                    width, True
                )
                self.assertGreater(program, scene)
                self.assertGreater(scene, cpu)
                # Columns of the same ratio differ by the pixel a boundary
                # lands on, never by a share.
                self.assertLessEqual(abs(cpu - disk), 1)
                self.assertLessEqual(abs(disk - memory), 1)
                self.assertEqual(chevron, loads.CHEVRON_WIDTH + loads.CHEVRON_END)

    def test_hiding_the_memory_column_gives_its_room_to_the_others(self):
        # The four columns that stay take the room the memory column had
        # instead of leaving a gap, so the narrow table is as wide as the
        # wide one and the program names grow with it.
        narrow = loads.column_widths(732, False)
        wide = loads.column_widths(732, True)
        self.assertGreater(narrow[0], wide[0])
        self.assertEqual(sum(narrow), sum(wide))
        self.assertEqual(narrow[-1], wide[-1])


if __name__ == "__main__":
    unittest.main()
