# SPDX-License-Identifier: GPL-2.0-or-later
"""Check that games go on exactly after loading a state.

Plays each frozen NTSC route on two machines. One of them keeps playing wrong
and then loads the state of the other. Fails if they ever differ after that, in
either CPU mode. See docs/quality.md."""

import argparse
import json
from pathlib import Path
import subprocess
import sys

import drift

RUNS = ['interpreter', 'recompiler']
# Games with a patch for fast loading also load states with that patch.
PATCHED = ['burning-road', 'final-fantasy-vii', 'ridge-racer-revolution', 'wipeout']


def suites():
    known = json.loads(drift.KNOWN.read_text())['routes']
    return known | {f'fast-io-{game}': 1 for game in PATCHED}


def rolling(command):
    """The same route, for both CPUs and with loads."""
    exact = command.index('--reference')
    first = command.index('--run')
    return [*command[:exact], '--run', 'interpreter:' + command[exact + 1],
            *command[first:first + 2], '--rollback', 'on']


def describe(score):
    if not score['bad']:
        return f"{score['loads']} loads exact"
    first = score['first']
    return (f"DIFFERS after {score['bad']} of {score['loads']} loads, first at frame "
            f"{first['noticed']} after loading at {first['loaded']} ({first['what']})")


def report(scores):
    return ', '.join(f'{run}: {describe(score)}' for run, score in scores.items())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--player', required=True, help='the `aligned` example, built with timing-controls')
    parser.add_argument('--route', action='append', help='only this SUITE/CASE (repeatable)')
    parser.add_argument('--jobs', type=int, default=8)
    args = parser.parse_args()
    try:
        found = drift.routes(suites())
        missing = set(args.route or ()) - found.keys()
        if missing:
            raise RuntimeError(f"no such route: {', '.join(sorted(missing))}")
        commands = {route: rolling(found[route]) for route in args.route or found}
        player = str(Path(args.player).resolve())
        results = drift.play_all(player, commands, None, args.jobs, RUNS, report)
    except (OSError, KeyError, TypeError, ValueError, RuntimeError,
            subprocess.TimeoutExpired) as error:
        print(f'blocked: {error}', file=sys.stderr)
        return 2
    failures = [route for route, scores in results.items()
                if any(score['bad'] for score in scores.values())]
    print()
    for route in failures:
        print('FAIL', route, report(results[route]))
    loads = sum(score['loads'] for scores in results.values() for score in scores.values())
    print(f'{len(results)} routes, {loads} loads, {len(failures)} routes differ')
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
