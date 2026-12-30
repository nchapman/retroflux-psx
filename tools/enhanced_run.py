"""Replay frozen routes with enhancements beside the stock machine.

Fails if audio, RAM, saves or save states differ on any route. Without
geometry correction or deinterlacing, --exact also requires every stock pixel
to survive as the first subpixel of the enhanced picture.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import sys

from firmware_routes import ROOT, compact, frozen_routes


def command(binary, mode, args):
    cmd = [binary, '--mode', mode, '--options', args.options]
    if mode == 'parity' and args.against:
        cmd.extend(['--against', args.against])
    if args.frames is not None:
        cmd.extend(['--frames', str(args.frames)])
    return cmd


def check(binary, data, case, args):
    done = subprocess.run(command(binary, 'parity', args), input=compact(dict(data, cases=[case])) + b'\n',
                          capture_output=True, timeout=args.timeout)
    # This includes a hardware renderer that did not get its GPU or its scale.
    if done.returncode:
        return case, None, done.stderr.decode(errors='replace').strip() or f'exit code {done.returncode}'
    return case, json.loads(done.stdout), None


def picture(cmd, data, path, timeout):
    # Game pictures are private. Claim the name before a long replay.
    handle = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(handle, 'wb') as file:
            subprocess.run(cmd, input=compact(data) + b'\n', stdout=file, check=True, timeout=timeout)
    except BaseException:
        path.unlink()
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--options', default='retroflux_psx_internal_resolution=2x',
                        help='comma-separated core options, as key=value')
    parser.add_argument('--against', default='', help='options of the baseline (default: stock), which may not '
                        'use the GPU. At the same resolution, such as of another renderer, this counts every pixel that differs')
    parser.add_argument('--suite', action='append', choices=['ntsc', 'ntsc-wipeout'])
    parser.add_argument('--case')
    parser.add_argument('--frames', type=int, help='stop after this many frames')
    parser.add_argument('--features', default='', help='Cargo features to build')
    parser.add_argument('--picture', type=Path,
                        help='instead write the final frame of one --case as a new private PPM')
    parser.add_argument('--exact', action='store_true')
    parser.add_argument('--jobs', type=int, default=6)
    parser.add_argument('--timeout', type=int, default=3600, help='seconds per route')
    args = parser.parse_args()
    target = ROOT / 'target/profile-build' / ('enhanced' + args.features)
    build = ['cargo', 'build', '--quiet', '--locked', '--release', '--example', 'profile', '--target-dir', target]
    if args.features:
        build.extend(['--features', args.features])
    subprocess.run(build, cwd=ROOT, check=True, timeout=600)
    binary = target / 'release/examples/profile'
    work = []
    for suite in args.suite or ['ntsc', 'ntsc-wipeout']:
        # Lab rejects an absent case. Search only the two public plans:
        # the acceptance group also includes shared-psx with overlapping IDs.
        if args.case is not None:
            plan = ROOT / 'suites/gameplay/acceptance' / f'{suite}.json'
            if not any(row['id'] == args.case for row in json.loads(plan.read_bytes())['cases']):
                continue
        data = frozen_routes(suite, args.case)
        work.extend((data, case) for case in data['cases'])
    if not work:
        parser.error('no such route')
    if args.picture:
        if len(work) != 1:
            parser.error('--picture needs one --case')
        picture(command(binary, 'picture', args), work[0][0], args.picture, args.timeout)
        return
    failed = 0
    with ThreadPoolExecutor(args.jobs) as pool:
        for case, row, error in pool.map(lambda item: check(binary, *item, args), work):
            moved = row and row['picture']
            bad = error or (args.exact and moved['frames'])
            failed += bool(bad)
            detail = error or (f"{row['frames']} frames, stock pixels moved in "
                               f"{moved['frames']} (total {moved['pixels']}, "
                               f"{moved['far']} by more than a color step, at most {moved['worst'][0]} in frame {moved['worst'][1]}), "
                               f"first in {moved['first']}")
            print(f"{'FAIL' if bad else 'PASS'} {case['suite']}/{case['id']}: {detail}", flush=True)
    print(f'{len(work) - failed} passed, {failed} failed')
    sys.exit(bool(failed))


if __name__ == '__main__':
    main()
