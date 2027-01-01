# SPDX-License-Identifier: GPL-2.0-or-later
"""Synthetic checks for the report on loading states."""
import unittest

import rollback


class CommandTests(unittest.TestCase):
    def test_both_cpus_load_states_and_nothing_else_runs(self):
        command = ['--disc', 'd', '--reference', 'cpu=i', '--run', 'recompiler:cpu=r',
                   '--run', 'issue99:cpu=i,cost=99']
        self.assertEqual(rollback.rolling(command),
                         ['--disc', 'd', '--run', 'interpreter:cpu=i', '--run',
                          'recompiler:cpu=r', '--rollback', 'on'])


class ReportTests(unittest.TestCase):
    def test_a_difference_says_where_to_look(self):
        first = dict(loaded=60, noticed=68, what='state: 4 bytes from 12')
        text = rollback.describe(dict(loads=9, bad=2, first=first))
        for part in ('2 of 9', 'frame 68', 'loading at 60', 'state: 4 bytes from 12'):
            self.assertIn(part, text)


if __name__ == '__main__':
    unittest.main()
