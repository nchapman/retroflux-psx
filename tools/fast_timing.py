# SPDX-License-Identifier: GPL-2.0-or-later
"""Fail if the recompiler strays further from the interpreter than agreed.

Runs Lab's `suite fast-mode` over the frozen NTSC suites and holds each window
to suites/gameplay/fast-timing.json. See docs/quality.md."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
LIMITS = ROOT / 'suites/gameplay/fast-timing.json'
# For one game, which takes a minute or two.
TIMEOUT = 1800
CONTROLS = ['issue_cost=95', 'issue_cost=105', 'draw_cost=70', 'draw_cost=130']


def judge(windows, limits):
    """Return what fails, and which known windows have come back inside."""
    known = {(k['case'], k['first']): k['limit'] for k in limits['known']}
    failures, inside = [], []
    for w in windows:
        key = w['case'], w['first']
        limit = known.get(key, limits['tolerance'])
        if not w['excess'] <= limit:
            failures.append(f"{key[0]} {key[1]}: {w['excess']:.5f} outside the controls "
                            f"at frame {w['frame']}, limit {limit}")
        elif key in known and w['excess'] <= limits['tolerance']:
            inside.append(f'{key[0]} {key[1]}')
    return failures, inside


def replay(suite, case, args, firmware):
    command = ['sh', 'tools/lab.sh', 'suite', 'fast-mode',
               f'.retroflux/gameplay/{suite}/lock.json', '--exact', args.exact,
               '--exact-option', 'retroflux_psx_cpu=interpreter', '--candidate', args.candidate,
               '--candidate-option', 'retroflux_psx_cpu=recompiler',
               '--window', '600', '--slip', '4', '--case', case, '--json']
    for name, path in firmware.items():
        command += ['--firmware', f'{name}={path}']
    for control in CONTROLS:
        command += ['--control', f'retroflux_psx_{control}']
    run = subprocess.run(command, cwd=ROOT, capture_output=True, text=True,
                         timeout=TIMEOUT)
    # 1 means that a window is outside, which is for us to judge.
    if run.returncode not in (0, 1):
        raise RuntimeError(f'{suite}/{case} is blocked: {run.stderr.strip()[-400:]}')
    windows = json.loads(run.stdout)['windows']
    if not windows:
        raise RuntimeError(f'{suite}/{case} has no windows')
    # Only what `judge` needs, so that anything missing is found here.
    return [{key: w[key] for key in ('case', 'first', 'frame', 'excess')} for w in windows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--exact', required=True, help='export with the timing-controls feature')
    parser.add_argument('--candidate', required=True, help='export as players get it')
    parser.add_argument('--case', action='append', help='only this game (repeatable)')
    parser.add_argument('--jobs', type=int, default=5)
    args = parser.parse_args()
    args.exact, args.candidate = (str(Path(p).resolve()) for p in (args.exact, args.candidate))
    limits = json.loads(LIMITS.read_text())
    try:
        firmware = tomllib.loads((ROOT / 'retroflux.local.toml').read_text())['paths']['firmware']
        jobs = []
        for suite in limits['windows']:
            lock = json.loads((ROOT / f'.retroflux/gameplay/{suite}/lock.json').read_text())
            jobs += [(suite, c['id']) for c in lock['plan']['cases']]
        missing = set(args.case or ()) - {case for _, case in jobs}
        if missing:
            raise RuntimeError(f"no such case: {', '.join(sorted(missing))}")
        jobs = [job for job in jobs if not args.case or job[1] in args.case]
        with ThreadPoolExecutor(args.jobs) as pool:
            results = list(pool.map(lambda job: replay(*job, args, firmware), jobs))
    except (OSError, KeyError, TypeError, ValueError, RuntimeError,
            subprocess.TimeoutExpired) as error:
        print(f'blocked: {error}', file=sys.stderr)
        return 2
    if not args.case:
        for suite, expected in limits['windows'].items():
            found = sum(len(r) for r, job in zip(results, jobs) if job[0] == suite)
            if found != expected:
                print(f'blocked: {suite} has {found} windows, not {expected}', file=sys.stderr)
                return 2
    windows = [w for result in results for w in result]
    failures, inside = judge(windows, limits)
    outside = [w['excess'] for w in windows if w['excess'] > 0]
    print(f'{len(windows)} windows, {len(outside)} outside the controls '
          f'(sum {sum(outside):.4f}), {len(failures)} over their limit')
    for line in failures:
        print('FAIL', line)
    for name in inside:
        print('Back inside, so drop it from the known ones:', name)
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
