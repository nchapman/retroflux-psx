# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Supply PSX firmware-backed routes to Lab capture and enhanced replays."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
LAB = ['sh', 'tools/lab.sh']


def frozen_routes(suite, selected):
    command = [*LAB, '--local', ROOT / 'retroflux.local.toml', 'suite', 'workload',
               '--v2', '--json', '--reject-shutdown', '--suite', suite]
    if selected is not None:
        command.extend(['--case', selected])
    data = json.loads(subprocess.check_output(command, cwd=ROOT, timeout=600))
    if (data['schema'] != 'retroflux.workload.v2' or data['project'] != 'retroflux-psx'
            or not data['cases'] or (selected is not None and len(data['cases']) != 1)):
        raise ValueError('Expected a verified PSX workload v2')
    for case in data['cases']:
        if (suite not in ('ntsc', 'ntsc-wipeout') or suite != case['suite']
                or (selected is not None and case['id'] != selected)
                or case['group'] != 'acceptance' or case['mode'] != 'ntsc'
                or case['candidate_options'] != ['retroflux_psx_cpu=interpreter']):
            raise ValueError('Expected stock NTSC acceptance suite')
        native = case['native']
        if (native['kind'] != 'chd' or native['single_pad'] is not True
                or [file['name'] for file in native['firmware']] != ['scph5501.bin']):
            raise ValueError('Expected a single-pad CHD replay with US firmware')
    return data


def compact(value):
    return json.dumps(value, separators=(',', ':'), allow_nan=False).encode()


def capture(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False, add_help=False)
    parser.add_argument('--suite', default='ntsc', choices=['ntsc', 'ntsc-wipeout'])
    parser.add_argument('--case')
    parser.add_argument('--timeout', type=int, default=1800, help='seconds per replay pass')
    args, flags = parser.parse_known_args(argv)
    if args.timeout < 1:
        parser.error('expected a positive replay timeout')
    command = [*LAB, 'profile', 'capture', '--timeout', str(args.timeout),
               '--source', 'examples/profile/digest.rs', '--source', 'examples/profile/parity.rs',
               '--source', 'examples/profile/workload.rs']
    if '-h' in flags or '--help' in flags:
        parser.print_help()
        sys.stdout.flush()
        return subprocess.call([*command, '--help'], cwd=ROOT, timeout=600)
    if any(flag.split('=')[0] == '--workload' for flag in flags):
        parser.error('use --suite to select verified PSX inputs')
    data = frozen_routes(args.suite, args.case)
    if args.case is not None:
        command.extend(['--case', args.case])
    # Lab enforces the per-pass limit. Bound the wrapper too, allowing for
    # 64 pairs, counters, sampling, four builds and report generation.
    budget = (64 * 2 + 2) * args.timeout + 4 * 1800 + 600
    return subprocess.run([*command, '--workload', '-', *flags], cwd=ROOT,
                          input=compact(data) + b'\n', timeout=budget).returncode


if __name__ == '__main__':
    os.umask(0o077)
    try:
        sys.exit(capture(sys.argv[1:]))
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        sys.exit(f'PSX workload: {error}')
