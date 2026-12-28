# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Public synthetic checks for the native capture driver."""
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import profile_run as driver


def selection():
    return {'project': 'retroflux-psx', 'cases': [{
        'id': 'probe', 'suite': 'ntsc', 'content_id': 'a' * 64,
        'recording_checksum': 'b' * 64, 'frames': 5, 'content': '/private/input',
    }]}


def row(**extra):
    return dict(name='ntsc/probe', first=4, content_id='a' * 64,
                recording_checksum='b' * 64, digest='c' * 64, **extra)


class DriverTests(unittest.TestCase):
    def setUp(self):
        self.args = SimpleNamespace(first=4, frames=None, case='probe', suite='ntsc',
                                    base='main', options=None, features='', trials=2, sample=False, timing_only=True,
                                    timeout=60)

    def test_firmware_route_uses_verified_lock_not_plan_duration(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(driver, 'ROOT', Path(tmp)), \
                patch.object(driver, 'output') as verify:
            root = Path(tmp)
            (root / 'retroflux.toml').write_text("""
[project]
name = "retroflux-psx"
[modes.ntsc]
candidate_options = ["retroflux_psx_cpu=interpreter"]
[suites.ntsc]
workspace = "test"
group = "acceptance"
mode = "ntsc"
""")
            local = root / 'retroflux.local.toml'
            local.write_text('[paths.firmware]\n"scph5501.bin" = "firmware.bin"')
            workspace = root / '.retroflux/test'
            workspace.mkdir(parents=True)
            case = dict(id='probe', recording='input', content='disc', single_pad=True)
            pin = dict(frames=5, recording_checksum='b'*64, content='a'*64, shutdown=False)
            lock = dict(plan=dict(cases=[case]), expected=dict(probe=pin))
            (workspace / 'lock.json').write_text(json.dumps(lock))
            data = driver.workload(self.args)
            verify.assert_called_once_with([*driver.LAB, '--local', local, 'doctor', '--suite', 'ntsc', '--json'])
            self.assertEqual(data['bios'], str(root / 'firmware.bin'))
            self.assertEqual(data['cases'][0]['frames'], 5)
            self.assertEqual(data['cases'][0]['content_id'], pin['content'])
            self.assertEqual(data['cases'][0]['recording'], str(workspace / 'input'))
            self.args.case = 'missing'
            with self.assertRaisesRegex(ValueError, 'selection'):
                driver.workload(self.args)

    def test_selection_rejects_truncated_windows(self):
        with patch.object(driver, 'frozen_routes', return_value=selection()):
            self.assertEqual(driver.workload(self.args), selection())
            self.args.frames = 3
            with self.assertRaisesRegex(ValueError, 'outside'):
                driver.workload(self.args)

    def test_pair_order_and_private_input_boundary(self):
        observed = []

        def command(cmd, **kwargs):
            if cmd[0] == 'git':
                return 'a' * 40 if cmd[1] == 'rev-parse' else ''
            if cmd[0] == 'rustc':
                return 'rustc test'
            self.assertEqual(json.loads(kwargs['input']), selection())
            observed.append(cmd[0])
            return driver.compact(row(ns=[len(observed), 2]))

        def build(cmd, **kwargs):
            if cmd[0] == 'tar':
                (cmd[-1] / 'examples').mkdir()
            return subprocess.CompletedProcess(cmd, 0)

        with tempfile.TemporaryDirectory() as tmp, patch.object(
                subprocess, 'check_output', side_effect=command), patch.object(subprocess, 'run', side_effect=build):
            candidate, base = driver.capture(self.args, selection(), Path(tmp))
        self.assertEqual([p.parents[2].name for p in observed], ['base-target', 'time', 'time', 'base-target'])
        self.assertEqual(candidate['cases'][0]['trials'], [[2, 2], [3, 2]])
        self.assertEqual(base['cases'][0]['trials'], [[1, 2], [4, 2]])
        self.assertEqual(candidate['pair_id'], base['pair_id'])
        self.assertNotIn(b'/private/input', driver.compact(candidate))

    def test_suite_requests_aggregated_counters_before_transport(self):
        self.args.base = self.args.case = None
        self.args.timing_only = False
        self.args.trials = 1
        modes = []

        def command(cmd, **kwargs):
            if cmd[0] in ('git', 'rustc'):
                return 'test'
            mode = cmd[cmd.index('--mode') + 1]
            modes.append(mode)
            return driver.compact(row(ns=[1, 2]) if mode == 'time' else
                                  row(counters={'cpu.instructions': [9, 4]}))

        with tempfile.TemporaryDirectory() as tmp, patch.object(
                subprocess, 'check_output', side_effect=command), patch.object(subprocess, 'run'):
            candidate, _ = driver.capture(self.args, selection(), Path(tmp))
        self.assertEqual(modes, ['time', 'summary'])
        self.assertEqual(candidate['cases'][0]['counters'], {'cpu.instructions': [9, 4]})

    def test_features_reach_both_builds_in_directories_of_their_own(self):
        self.args.base = None
        self.args.features = 'hardware'
        self.args.timing_only = False
        self.args.trials = 1
        built = []

        def build(source, target, *, counters=False, features='', **_):
            built.append((target.name, counters, features))
            return target

        results = [[row(ns=[1, 2])], [row(counters={'cpu.instructions': [9, 4]})]]
        with patch.object(driver, 'build', side_effect=build), patch.object(driver, 'git', return_value=''), \
                patch.object(driver, 'output', return_value='rustc test'), \
                patch.object(driver, 'run_pass', side_effect=results):
            driver.capture(self.args, selection(), None)
        self.assertEqual(built, [('time-hardware', False, 'hardware'), ('instrument-hardware', True, 'hardware')])

    def test_incomplete_timing_and_mismatched_instrumentation_block(self):
        report = {'cases': []}
        for bad in [row(ns=[1]), dict(row(ns=[1, 2]), first=1)]:
            with self.assertRaises(ValueError):
                driver.append_pass({'cases': []}, selection(), [bad], self.args, 'time')
        driver.append_pass(report, selection(), [row(ns=[1, 2])], self.args, 'time')
        for bad in [row(counters={}), row(counters={'cycles': [0]}),
                    dict(row(counters={'cycles': [1, 2]}), digest='d' * 64)]:
            with self.assertRaises(ValueError):
                driver.append_pass(report, selection(), [bad], self.args, 'instrument')

    def test_report_failure_preserves_complete_offline_capture(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, 'run') as lab:
            output = Path(tmp) / 'out'
            lab.side_effect = subprocess.TimeoutExpired('lab', driver.HELPER_TIMEOUT)
            with self.assertRaises(subprocess.TimeoutExpired):
                driver.publish(output, {'cases': []}, None)
            self.assertEqual(lab.call_args.kwargs['timeout'], driver.HELPER_TIMEOUT)
            self.assertEqual(json.loads((output / 'capture.json').read_bytes()), {'cases': []})
            self.assertFalse((output / 'capture.tmp').exists())

    def test_pack_only_when_needed_and_keep_noisy_counters_dense(self):
        counts = {'idle': [0] * 30, 'noisy': [0, 1] * 15, 'phase': [7] * 10 + [2] * 20}
        capture = dict(schema='retroflux.profile.v1', cases=[dict(counters=counts)])
        self.assertEqual(json.loads(driver.encode_capture(capture)), capture)
        with patch.object(driver, 'MAX_CAPTURE', len(driver.compact(capture)) - 1):
            packed = json.loads(driver.encode_capture(capture))
        self.assertEqual(packed['schema'], 'retroflux.profile.v2')
        self.assertEqual(packed['cases'][0]['counters'],
                         {'idle': {'runs': [30, 0]}, 'noisy': [0, 1] * 15, 'phase': {'runs': [10, 7, 20, 2]}})
        with patch.object(driver, 'MAX_CAPTURE', 179), self.assertRaisesRegex(ValueError, 'counter cells'):
            driver.encode_capture(capture)
        with patch.object(driver, 'MAX_CAPTURE', 180), self.assertRaisesRegex(ValueError, '32 MiB'):
            driver.encode_capture(dict(capture, revision='r' * 180))

    def test_opcode_detail_is_for_individual_routes(self):
        counters = {'cpu.instructions': [2, 3], 'cpu.opcode.ea': [2, 3], 'cpu.opcode.00': [0, 0]}
        for case, keys in [('probe', ['cpu.instructions', 'cpu.opcode.ea']), (None, ['cpu.instructions'])]:
            report = {'cases': []}
            self.args.case = case
            driver.append_pass(report, selection(), [row(ns=[1, 2])], self.args, 'time')
            driver.append_pass(report, selection(), [row(counters=counters)], self.args, 'instrument')
            self.assertEqual(list(report['cases'][0]['counters']), keys)
