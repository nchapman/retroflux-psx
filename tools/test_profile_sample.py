# SPDX-License-Identifier: MIT
"""Synthetic call trees and subprocess protocol tests; no game data needed."""

import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import profile_sample as sampler
else:
    import profile_sample as sampler


class Parsing(unittest.TestCase):
    def test_mac_self_counts_siblings_and_thread_boundary(self):
        lines = '''Header /private/path
Call graph:
    12 Thread_1
      12 main  (in profile) + 10
      + 3 preroll  (in profile)
      + 9 profile::profile_window  (in profile) + 18 [0x42] /private/file
      + ! 6 run  (in profile) + 4
      + ! : 4 step  (in profile)
      + ! 2 run  (in profile) + 8
    4 Thread_2
      4 unrelated  (in profile)

42 profile_window
'''
        root = ['profile::profile_window']
        self.assertEqual(sampler._fold(sampler._mac_paths(lines.splitlines())), [
            {'frames': root, 'count': 1},
            {'frames': root + ['run'], 'count': 4},
            {'frames': root + ['run', 'step'], 'count': 4},
        ])

    def test_perf_leaf_first_offsets_paths_and_last_chain(self):
        lines = '''  21.000:
    ffabc step+0x2 (/tmp/bin)
    000ff profile_window+0xa (/tmp/bin)
    000aa load (/tmp/bin)

  21.001:
    ffaab preroll (/tmp/bin)
  21.002:
    ffabe step+0x6 (/tmp/bin)
    000ff profile_window (/tmp/bin)

  21.003: fe /private/file (/tmp/bin)
    000ff profile_window (/tmp/bin)'''
        self.assertEqual(sampler._fold(sampler._perf_paths(lines.splitlines())), [
            {'frames': ['profile_window', '[unknown]'], 'count': 1},
            {'frames': ['profile_window', 'step'], 'count': 2},
        ])

    def test_lab_label_limits(self):
        name = 'run::<' + 'λ' * 300 + '>::step'
        label = sampler._label(name)
        self.assertLessEqual(len(label.encode()), 512)
        self.assertTrue(label.endswith('::step'))
        self.assertEqual(sampler._label('unknown\x00'), '[unknown]')

    def test_v0_without_demangler(self):
        symbol = '_RNvCs123_7profile14profile_window'
        with patch.object(sampler.shutil, 'which', return_value=None):
            self.assertEqual(sampler._fold([(['main', symbol], 5)]), [
                {'frames': [symbol], 'count': 5},
            ])

    def test_reject_unscoped_and_invalid_counts(self):
        for name in ['not_profile_window', 'profile_window_next', 'profile_window::helper']:
            with self.assertRaisesRegex(ValueError, 'No profile_window'):
                sampler._fold([([name], 1)])
        with self.assertRaisesRegex(ValueError, 'safe integer'):
            sampler._fold([(['profile_window'], 2**53)])
        with self.assertRaisesRegex(ValueError, 'Inconsistent'):
            list(sampler._mac_paths(['Call graph:', '  1 parent', '    2 child']))


class Protocol(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.enterContext(patch.dict(os.environ, PATH=str(self.root)))
        self.enterContext(patch.object(sampler, '_TIMEOUT', 3))
        self.target = self.program('profile', r'''
assert sys.argv[1:7] == ['--mode', 'sample', '--first', '2', '--repeat', '3']
assert sys.argv[7:] in ([], ['--frames', '4'])
assert sys.stdin.readline().strip() == '{}'
print('READY', flush=True)
assert sys.stdin.readline() == '\n'
assert (root / 'attached').is_file()
(root / 'finished').touch()
print('DONE', flush=True)
''')

    def program(self, name, source):
        path = self.root / name
        path.write_text(f'#!{sys.executable}\nimport os, sys, time\nfrom pathlib import Path\n'
                        'root = Path(__file__).parent\n' + source)
        path.chmod(0o700)
        return path

    @patch.object(sys, 'platform', 'darwin')
    def test_mac_attach_release_and_demangle(self):
        self.program('sample', r'''
report = Path(sys.argv[-1])
assert report.parent.stat().st_mode & 0o077 == 0
(root / 'attached').touch()
print('Sampling process ' + sys.argv[1] + ' for a test', flush=True)
while not (root / 'finished').exists():
    time.sleep(.01)
report.write_text('Call graph:\n  4 _RNvCs123_7profile14profile_window  (in profile)\n')
''')
        self.program('c++filt', '''
assert sys.stdin.read().strip() == '_RNvCs123_7profile14profile_window'
print('profile::profile_window')
''')
        result = sampler.sample(self.target, b'{}\n', 2, 4, 3)
        self.assertEqual(result, [{'frames': ['profile::profile_window'], 'count': 4}])

    @patch.object(sys, 'platform', 'linux')
    def test_perf_attach_release_and_script(self):
        self.program('perf', r'''
if sys.argv[1] == 'record':
    assert '--delay=-1' in sys.argv
    read, write = map(int, sys.argv[-1].split(':')[1].split(','))
    assert os.read(read, 32) == b'enable\n'
    (root / 'attached').touch()
    os.write(write, b'ack\n')
    while not (root / 'finished').exists():
        time.sleep(.01)
else:
    assert sys.argv[1] == 'script'
    print('  1.123:\n  fa step (profile)\n  fb profile_window (profile)')
''')
        result = sampler.sample(self.target, b'{}' + b' ' * 100000, 2, None, 3)
        self.assertEqual(result, [{'frames': ['profile_window', 'step'], 'count': 1}])

    @patch.object(sys, 'platform', 'darwin')
    def test_missing_tool_bad_workload_and_failed_attach(self):
        with self.assertRaisesRegex(ValueError, 'one JSON line'):
            sampler.sample(self.target, b'{}\n{}', 2, None, 3)
        with self.assertRaisesRegex(ValueError, 'requires sample'):
            sampler.sample(self.target, b'{}', 2, None, 3)
        self.program('sample', "print('Sampling process 0 instead', flush=True)")
        with self.assertRaisesRegex(ValueError, 'could not attach'):
            sampler.sample(self.target, b'{}', 2, None, 3)
        self.program('sample', 'sys.exit(1)')
        with self.assertRaisesRegex(ValueError, 'could not attach'):
            sampler.sample(self.target, b'{}', 2, None, 3)
        self.assertFalse((self.root / 'finished').exists())

    @patch.object(sys, 'platform', 'darwin')
    def test_failed_replay_reaps_sampler(self):
        self.program('sample', """
(root / 'pid').write_text(str(os.getpid()))
print('Sampling process ' + sys.argv[1] + ' for a test', flush=True)
time.sleep(10)
""")
        target = self.program('broken', r'''
sys.stdin.readline()
print('READY', flush=True)
sys.stdin.readline()
print('unexpected')
''')
        with self.assertRaisesRegex(ValueError, 'DONE'):
            sampler.sample(target, b'{}', 2, None, 3)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.root / 'pid').read_text()), 0)

    @patch.object(sys, 'platform', 'darwin')
    def test_timeout_reaps_target(self):
        self.program('sample', 'sys.exit(1)')
        target = self.program('stuck', "(root / 'pid').write_text(str(os.getpid()))\ntime.sleep(10)")
        with patch.object(sampler, '_TIMEOUT', .5), self.assertRaisesRegex(ValueError, 'Timed out'):
            sampler.sample(target, b'{}', 2, None, 3)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.root / 'pid').read_text()), 0)


if __name__ == '__main__':
    unittest.main()
