# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Public synthetic checks for the PSX workload adapter."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import firmware_routes as driver


class FirmwareTests(unittest.TestCase):
    def test_firmware_route_uses_verified_lock_not_plan_duration(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(driver, 'ROOT', Path(tmp)), \
                patch('subprocess.check_output') as verify, patch('subprocess.run') as run:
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
            flags = ['--case', 'probe', '--features', 'hardware', '--options', 'renderer=software']
            run.return_value.returncode = 7
            self.assertEqual(driver.capture(flags), 7)
            verify.assert_called_once_with([*driver.LAB, '--local', local, 'doctor', '--suite', 'ntsc', '--json'],
                                           cwd=root, timeout=600)
            self.assertGreater(run.call_args.kwargs.get('timeout', 0), 1800)
            command, = run.call_args.args
            self.assertEqual(command[:4], [*driver.LAB, 'profile', 'capture'])
            self.assertEqual(command[-8:], ['--case', 'probe', '--workload', '-', *flags[2:]])
            self.assertNotIn(str(root), ' '.join(command))
            data = json.loads(run.call_args.kwargs['input'])
            self.assertEqual(data['bios'], str(root / 'firmware.bin'))
            self.assertEqual(data['cases'][0]['frames'], 5)
            self.assertEqual(data['cases'][0]['content_id'], pin['content'])
            self.assertEqual(data['cases'][0]['recording'], str(workspace / 'input'))
            run.reset_mock()
            with patch('sys.stderr'), self.assertRaises(SystemExit):
                driver.capture(['--case', 'missing'])
            pin['shutdown'] = True
            (workspace / 'lock.json').write_text(json.dumps(lock))
            with self.assertRaisesRegex(ValueError, 'complete single-pad'):
                driver.capture(['--case', 'probe'])
            run.assert_not_called()

    def test_help_never_needs_private_inputs(self):
        with patch('subprocess.check_output') as verify, patch('subprocess.call') as call, patch('sys.stdout'):
            driver.capture(['--help'])
            verify.assert_not_called()
            self.assertEqual(call.call_args.args[0][-1], '--help')
            self.assertEqual(call.call_args.kwargs.get('timeout'), 600)

    def test_failed_doctor_blocks_capture(self):
        with patch('subprocess.check_output', side_effect=subprocess.CalledProcessError(1, 'doctor')), \
                patch('subprocess.run') as run, self.assertRaises(subprocess.CalledProcessError):
            driver.capture(['--suite', 'ntsc-wipeout', '--compare', '--base', 'HEAD'])
        run.assert_not_called()
