# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Public synthetic checks for the PSX workload adapter."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import enhanced_run
import firmware_routes as driver


class FirmwareTests(unittest.TestCase):
    def export(self):
        firmware = dict(name='scph5501.bin', path='/private/firmware.bin',
                        pin=dict(size=524288, blake3='c'*64))
        native = dict(kind='chd', single_pad=True, firmware=[firmware])
        case = dict(id='probe', suite='ntsc', group='acceptance', mode='ntsc',
                    native=native, candidate_options=['retroflux_psx_cpu=interpreter'],
                    reference_options={'test': 'reference'}, frames=5, encoding='raw',
                    recording='/private/input', content='/private/disc.chd', zip_member=None,
                    recording_checksum='b'*64, content_id='a'*64)
        return dict(schema='retroflux.workload.v2', project='retroflux-psx', cases=[case])

    def test_capture_pipes_verified_export_without_reading_private_files(self):
        data = self.export()
        with tempfile.TemporaryDirectory() as tmp, patch.object(driver, 'ROOT', Path(tmp)), \
                patch('subprocess.check_output', return_value=json.dumps(data)) as verify, \
                patch('subprocess.run') as run:
            root = Path(tmp)
            flags = ['--case', 'probe', '--features', 'hardware', '--options', 'renderer=software']
            run.return_value.returncode = 7
            self.assertEqual(driver.capture(flags), 7)
            verify.assert_called_once_with([*driver.LAB, '--local', root / 'retroflux.local.toml',
                                            'suite', 'workload', '--v2', '--json', '--reject-shutdown', '--suite', 'ntsc',
                                            '--case', 'probe'], cwd=root, timeout=600)
            self.assertGreater(run.call_args.kwargs.get('timeout', 0), 1800)
            command, = run.call_args.args
            self.assertEqual(command[:4], [*driver.LAB, 'profile', 'capture'])
            self.assertEqual(command[-8:], ['--case', 'probe', '--workload', '-', *flags[2:]])
            self.assertNotIn('/private', ' '.join(command))
            self.assertEqual(run.call_args.kwargs['input'], driver.compact(data) + b'\n')

    def test_rejects_wrong_selection_or_boot_policy_before_capture(self):
        for change in [dict(id='other'), dict(suite='ntsc-wipeout'), dict(mode='other'),
                       dict(group='compatibility'), dict(candidate_options=[]),
                       dict(single_pad=False), dict(kind='bytes'), dict(firmware=[])]:
            data = self.export()
            case = data['cases'][0]
            (case if change.keys() <= case.keys() else case['native']).update(change)
            with self.subTest(change=change), patch('subprocess.check_output', return_value=json.dumps(data)), \
                    patch('subprocess.run') as run, self.assertRaises(ValueError):
                driver.capture(['--case', 'probe'])
            run.assert_not_called()

    def test_enhanced_case_searches_across_acceptance_suites(self):
        data = self.export()
        data['cases'][0]['suite'] = 'ntsc-wipeout'
        with tempfile.TemporaryDirectory() as tmp, patch.object(enhanced_run, 'ROOT', Path(tmp)), \
                patch('sys.argv', ['enhanced_run', '--case', 'probe', '--picture', 'image']), \
                patch('subprocess.run'), patch.object(enhanced_run, 'picture') as picture, \
                patch.object(enhanced_run, 'frozen_routes', return_value=data) as export:
            plans = Path(tmp) / 'suites/gameplay/acceptance'
            plans.mkdir(parents=True)
            (plans / 'ntsc.json').write_text('{"cases":[{"id":"other"}]}')
            (plans / 'ntsc-wipeout.json').write_text('{"cases":[{"id":"probe"}]}')
            enhanced_run.main()
            export.assert_called_once_with('ntsc-wipeout', 'probe')
            self.assertEqual(picture.call_args.args[1], data)

    def test_help_never_needs_private_inputs(self):
        with patch('subprocess.check_output') as verify, patch('subprocess.call') as call, patch('sys.stdout'):
            driver.capture(['--help'])
            verify.assert_not_called()
            self.assertEqual(call.call_args.args[0][-1], '--help')
            self.assertEqual(call.call_args.kwargs.get('timeout'), 600)

    def test_failed_export_blocks_capture(self):
        with patch('subprocess.check_output', side_effect=subprocess.CalledProcessError(1, 'workload')), \
                patch('subprocess.run') as run, self.assertRaises(subprocess.CalledProcessError):
            driver.capture(['--suite', 'ntsc-wipeout', '--compare', '--base', 'HEAD'])
        run.assert_not_called()
