# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Supply PSX firmware-backed routes to Lab capture and enhanced replays."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
LAB = ['sh', 'tools/lab.sh']


def frozen_routes(suite, selected):
    # Lab workload v1 cannot express a firmware-backed path session. Have
    # Lab validate the suite pins/plan/lock, then use its frozen identities.
    local = ROOT / 'retroflux.local.toml'
    subprocess.check_output([*LAB, '--local', local, 'doctor', '--suite', suite, '--json'],
                            cwd=ROOT, timeout=600)
    project = tomllib.loads((ROOT / 'retroflux.toml').read_text())
    settings = project['suites'][suite]
    if (settings['group'] != 'acceptance' or settings['mode'] != 'ntsc'
            # The native example runs the interpreter too.
            or project['modes']['ntsc'].get('candidate_options') != ['retroflux_psx_cpu=interpreter']):
        raise ValueError('Expected stock NTSC acceptance suite')
    root = ROOT / project['project'].get('workspace', '.retroflux') / settings['workspace']
    lock = json.loads((root / 'lock.json').read_bytes())
    paths = tomllib.loads(local.read_text())['paths']
    bios = ROOT / paths['firmware']['scph5501.bin']
    cases = []
    for case in lock['plan']['cases']:
        if selected and case['id'] != selected:
            continue
        pin = lock['expected'][case['id']]
        if not case['single_pad'] or pin['shutdown']:
            raise ValueError('Expected a complete single-pad replay')
        cases.append(dict(id=case['id'], suite=suite, frames=pin['frames'],
                          content=str(root / case['content']), content_id=pin['content'],
                          recording=str(root / case['recording']),
                          recording_checksum=pin['recording_checksum']))
    return dict(project=project['project']['name'], bios=str(bios), cases=cases)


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
    if not data['cases'] or (args.case is not None and len(data['cases']) != 1):
        parser.error('unexpected workload selection')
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
