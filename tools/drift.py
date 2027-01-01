# SPDX-License-Identifier: GPL-2.0-or-later
"""Find the games that play differently on the recompiler.

Replays the frozen NTSC routes with each press on the frame where the game is
ready for it, and compares the pictures with the interpreter's. Fails if a route
drifts that suites/gameplay/drift.json does not list. Only those, or all with
--full, are replayed by slightly wrong interpreters too, which show whether any
change of timing would upset them. See docs/quality.md."""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
from pathlib import Path
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
KNOWN = ROOT / 'suites/gameplay/drift.json'
# For one game: eight replays, of a few minutes at most.
TIMEOUT = 3600
CPU = 'retroflux_psx_cpu'
NUDGES = {'issue99': 'retroflux_psx_issue_cost=99', 'issue101': 'retroflux_psx_issue_cost=101',
          'draw95': 'retroflux_psx_draw_cost=95', 'draw105': 'retroflux_psx_draw_cost=105'}
RUNS = ['self', 'recompiler', *NUDGES, 'mute']
# Digital pad in port 1 and nothing in port 2, which is the core's default.
PADS = ['1=1', '2=0']
MOST_SLIP = 7
GROUPS = {
    'clean': 'plays the same',
    'suspect': 'only the recompiler drifts',
    'fragile': 'a slightly wrong interpreter drifts too, so this cannot tell',
    'drifts': 'as listed, and not replayed with timing errors',
    'no evidence': 'no nudge changes anything, or the route passes without its presses',
}


def passes(score):
    """Whether a run plays like the reference. Up to 1% of its pictures may be off."""
    off = max(score['mean_off'], score['worst_off'])
    return (score['reached'] and off * 100 <= score['frames'] and score['slip'] <= MOST_SLIP
            and score['forced'] == 0 and score['retried'] == 0)


def group(scores):
    if passes(scores['mute']):
        return 'no evidence'
    if passes(scores['recompiler']):
        return 'clean'
    # A nudge that changes no picture says nothing about the route.
    nudges = [scores[n] for n in NUDGES if scores[n]['unlike']]
    if not nudges:
        return 'no evidence'
    return 'suspect' if all(map(passes, nudges)) else 'fragile'


def verdict(scores):
    if 'mute' in scores:
        return group(scores)
    return 'clean' if passes(scores['recompiler']) else 'drifts'


def judge(groups, known):
    """Return the routes that drift but are not known to, and the known that do not."""
    names = {k['route'] for k in known}
    drifting = {route for route, g in groups.items() if g != 'clean'}
    return sorted(drifting - names), sorted((names & groups.keys()) - drifting)


def describe(score):
    off = 100 * max(score['mean_off'], score['worst_off']) / score['frames']
    parts = [f'{off:.1f}% off', f"slip {score['slip']}",
             f"{100 * score['exact'] / score['frames']:.0f}% exact"]
    parts += [f'{score[key]} {key}' for key in ('forced', 'retried') if score[key]]
    if not score['reached']:
        parts.append('stuck')
    if score['first_off']:
        parts.append(f"first off at {score['first_off']}")
    return ', '.join(parts)


def routes(suites):
    """Commands for the player, by route."""
    config = tomllib.loads((ROOT / 'retroflux.toml').read_text())
    firmware = tomllib.loads((ROOT / 'retroflux.local.toml').read_text())['paths']['firmware']
    found = {}
    for suite, expected in suites.items():
        folder = ROOT / '.retroflux/gameplay' / suite
        lock = json.loads((folder / 'lock.json').read_text())
        cases = lock['plan']['cases']
        if len(cases) != expected:
            raise RuntimeError(f'{suite} has {len(cases)} routes, not {expected}')
        mode = config['modes'][config['suites'][suite]['mode']]['candidate_options']
        options = [o for o in mode if not o.startswith(CPU + '=')]
        for case in cases:
            route = f"{suite}/{case['id']}"
            if not case.get('single_pad') and case.get('candidate_controllers') != PADS:
                raise RuntimeError(f'{route} needs other controllers')
            pins = lock['expected'][case['id']]
            exact = ','.join([f'{CPU}=interpreter', *options])
            command = ['--disc', folder / case['content'], '--recording', folder / case['recording'],
                       '--bios', ROOT / firmware['scph5501.bin'], '--content-id', pins['content'],
                       '--checksum', pins['recording_checksum'], '--reference', exact,
                       '--run', 'recompiler:' + ','.join([f'{CPU}=recompiler', *options])]
            for name, nudge in NUDGES.items():
                command += ['--run', f'{name}:{exact},{nudge}']
            found[route] = [str(part) for part in command]
    return found


def quick(command):
    """Only what decides whether a route drifts: the interpreter and the recompiler."""
    first = command.index('--run')
    return [*command[:first + 2], '--controls', 'off']


def take_over(command, frames):
    """The same runs, but each from the interpreter's state after each frame."""
    first = command.index('--run')
    runs = [run.split(':', 1) for run in command[first + 1::2]]
    return command[:first] + [part for name, options in runs for frame in frames
                              for part in ('--run', f'{name}@{frame}:{options}')]


def play(player, route, command, logs, running, expected=RUNS):
    if logs:
        folder = logs / route
        folder.mkdir(parents=True, exist_ok=True)
        command = [*command, '--log', str(folder)]
    with subprocess.Popen([player, *command], cwd=ROOT, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True) as process:
        running.add(process)
        try:
            output, errors = process.communicate(timeout=TIMEOUT)
        finally:
            process.kill()
            running.discard(process)
    if process.returncode:
        raise RuntimeError(f'{route} is blocked: {errors.strip()[-400:]}')
    scores = {row['run']: row['score'] for row in map(json.loads, output.splitlines())}
    if list(scores) != expected:
        raise RuntimeError(f'{route} has runs {list(scores)}')
    return scores


def report(scores):
    return f"{verdict(scores)} ({describe(scores['recompiler'])})"


def play_all(player, found, logs, jobs, expected=RUNS, report=report):
    """Print each route as it finishes. A run takes a while."""
    results, running, start = {}, set(), time.monotonic()
    print(f'{len(found)} routes, {jobs} at a time', flush=True)
    with ThreadPoolExecutor(jobs) as pool:
        waiting = {pool.submit(play, player, route, command, logs, running, expected): route
                   for route, command in found.items()}
        try:
            for count, future in enumerate(as_completed(waiting), 1):
                route = waiting[future]
                results[route] = scores = future.result()
                spent = time.monotonic() - start
                left = spent / count * (len(found) - count)
                # The first few to finish say little about the rest.
                guess = f', about {left / 60:.0f} left' if count >= 2 * jobs else ''
                print(f'[{count}/{len(found)}, {spent / 60:.1f} min{guess}] '
                      f'{route}: {report(scores)}', flush=True)
        except BaseException:
            pool.shutdown(wait=False, cancel_futures=True)
            for process in list(running):
                process.kill()
            raise
    return dict(sorted(results.items()))


def trace(player, route, command, logs, frames):
    """Print how each run plays that takes over after each frame."""
    command = take_over(command, frames)
    names = [part.split(':', 1)[0] for part in command[command.index('--run') + 1::2]]
    scores = play(player, route, command, logs, set(), ['self', *names])
    for name in names:
        result = 'passes' if passes(scores[name]) else 'DRIFTS'
        print(f'{name}: {result} ({describe(scores[name])})', flush=True)


def frame_list(text):
    frames = [int(part) for part in text.split(',')]
    if min(frames) < 1 or len(set(frames)) != len(frames):
        raise ValueError(text)
    return frames


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--player', required=True, help='the `aligned` example, built with timing-controls')
    parser.add_argument('--route', action='append', help='only this SUITE/CASE (repeatable)')
    parser.add_argument('--logs', type=Path, help='write where each frame belongs to this private directory')
    parser.add_argument('--takeover', type=frame_list, metavar='FRAMES',
                        help='for one route: start from the interpreter after each of these '
                             'frames (comma-separated), to find where a drift begins')
    parser.add_argument('--output', type=Path, help='write all scores as JSON')
    parser.add_argument('--full', action='store_true',
                        help='replay every route with the timing errors too')
    parser.add_argument('--jobs', type=int, default=8)
    args = parser.parse_args()
    if args.takeover and (len(args.route or ()) != 1 or args.output):
        parser.error('--takeover needs exactly one --route, and no --output')
    known = json.loads(KNOWN.read_text())
    try:
        found = routes(known['routes'])
        missing = set(args.route or ()) - found.keys()
        if missing:
            raise RuntimeError(f"no such route: {', '.join(sorted(missing))}")
        if args.route:
            found = {route: found[route] for route in args.route}
        logs = args.logs and args.logs.resolve()
        player = str(Path(args.player).resolve())
        if args.takeover:
            trace(player, args.route[0], found[args.route[0]], logs, args.takeover)
            return 0
        if args.full:
            results = play_all(player, found, logs, args.jobs)
        else:
            results = play_all(player, {route: quick(command) for route, command in found.items()},
                               logs, args.jobs, ['recompiler'])
            drifting = {route: verdict(scores) for route, scores in results.items()}
            new, _ = judge(drifting, known['known'])
            if new:
                print('\nNew drifts, now with the timing errors:')
                results |= play_all(player, {route: found[route] for route in new}, logs, args.jobs)
        if args.output:
            args.output.write_text(json.dumps(results, indent=1) + '\n')
    except (OSError, KeyError, TypeError, ValueError, RuntimeError,
            subprocess.TimeoutExpired) as error:
        print(f'blocked: {error}', file=sys.stderr)
        return 2
    groups = {route: verdict(scores) for route, scores in results.items()}
    for name, meaning in GROUPS.items():
        members = [route for route, g in groups.items() if g == name]
        print(f'\n{name}: {len(members)} ({meaning})')
        for route in members if name != 'clean' else ():
            print(f"  {route}: {describe(results[route]['recompiler'])}")
    failures, better = judge(groups, known['known'])
    print()
    for route in failures:
        print('FAIL', route, 'drifts and is not a known one')
    for route in better:
        print('Clean again, so drop it from the known ones:', route)
    exact = sum(s['recompiler']['exact'] for s in results.values())
    frames = sum(s['recompiler']['frames'] for s in results.values())
    print(f'{len(results)} routes, {len(failures)} new drifts, '
          f'{100 * exact / frames:.1f}% of pictures exact')
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
