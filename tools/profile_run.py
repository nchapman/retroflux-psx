# SPDX-License-Identifier: GPL-2.0-only
# Adapted from Nick Chapman's retroflux-snes 4a19639; see LICENSE-profile-tools.
"""Drive trusted native capture binaries. Lab owns input verification and analysis."""

import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import tomllib

from profile_sample import sample

ROOT = Path(__file__).resolve().parents[1]
LAB = ['sh', 'tools/lab.sh']
HELPER_TIMEOUT = 600


def output(cmd, **kwargs):
    kwargs.setdefault('timeout', HELPER_TIMEOUT)
    return subprocess.check_output(cmd, cwd=ROOT, **kwargs)


def git(*args):
    return output(['git', *args], text=True).strip()


def build(source, target, *, counters=False, symbols=False, features=''):
    # Distinct target directories: a feature build must never replace a timing binary.
    cmd = ['cargo', 'build', '--quiet', '--locked', '--release', '--example', 'profile',
           '--target-dir', target]
    if counters:
        features = ' '.join(['profile', features]).strip()
    if features:
        cmd.extend(['--features', features])
    env = os.environ.copy()
    if symbols:
        env.update(CARGO_PROFILE_RELEASE_DEBUG='1', CARGO_PROFILE_RELEASE_STRIP='none')
    subprocess.run(cmd, cwd=source, env=env, check=True, timeout=HELPER_TIMEOUT)
    return target / 'release/examples/profile'


def baseline(commit, temp):
    archive = temp / 'base.tar'
    src = temp / 'base'
    src.mkdir()
    git('archive', '--format=tar', '--output', archive, commit)
    subprocess.run(['tar', '-xf', archive, '-C', src], check=True, timeout=HELPER_TIMEOUT)
    example = Path('examples/profile.rs')
    shutil.copyfile(ROOT / example, src / example)
    support = example.with_suffix('')
    shutil.copytree(ROOT / support, src / support, dirs_exist_ok=True)
    # Always re-extract the trusted source, but let Cargo reuse locked dependency
    # builds. Never let different base revisions share a runnable binary.
    return build(src, ROOT / 'target/profile-build/base' / commit / 'base-target')


def frozen_routes(suite, selected):
    # Lab workload v1 cannot express a firmware-backed path session. Have
    # Lab validate the suite pins/plan/lock, then use its frozen identities.
    local = ROOT / 'retroflux.local.toml'
    output([*LAB, '--local', local, 'doctor', '--suite', suite, '--json'])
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


def workload(args):
    data = frozen_routes(args.suite, args.case)
    if not data['cases'] or (args.case and len(data['cases']) != 1):
        raise ValueError('Unexpected workload selection')
    for case in data['cases']:
        end = case['frames'] if args.frames is None else args.first + args.frames - 1
        if not args.first <= end <= case['frames']:
            raise ValueError(f"Window outside {case['id']} ({case['frames']} frames)")
    return data


def compact(value):
    return json.dumps(value, separators=(',', ':'), allow_nan=False).encode()


def run_pass(binary, mode, data, args):
    cmd = [binary, '--mode', mode, '--first', str(args.first)]
    if args.frames is not None:
        cmd.extend(['--frames', str(args.frames)])
    if args.options:
        cmd.extend(['--options', args.options])
    rows = output(cmd, input=compact(data) + b'\n', timeout=args.timeout).splitlines()
    if len(rows) != len(data['cases']):
        raise ValueError('Missing or extra profile cases')
    return [json.loads(row) for row in rows]


def append_pass(capture, data, rows, args, mode):
    for i, (case, row) in enumerate(zip(data['cases'], rows, strict=True)):
        name = case['suite'] + '/' + case['id']
        length = args.frames or case['frames'] - args.first + 1
        identity = dict(name=name, first=args.first, content_id=case['content_id'],
                        recording_checksum=case['recording_checksum'])
        if i == len(capture['cases']):
            capture['cases'].append(dict(**identity, digest=row['digest'], trials=[], counters={}, stacks=[]))
        dst = capture['cases'][i]
        if any(row[k] != v for k, v in identity.items()) or row['digest'] != dst['digest']:
            raise ValueError(f'{name}: identity, order, window or output digest changed')
        if mode == 'time':
            if len(row['ns']) != length:
                raise ValueError(f'{name}: incomplete timing interval')
            dst['trials'].append(row['ns'])
        else:
            if not row['counters'] or any(len(v) != length for v in row['counters'].values()):
                raise ValueError(f'{name}: incomplete counter interval')
            # A full suite would otherwise store mostly empty opcode series
            # per game. Keep instruction totals and drill down with --case.
            dst['counters'] = {key: values for key, values in row['counters'].items()
                               if '.opcode.' not in key or (args.case and any(values))}


def capture(args, data, temp):
    base = git('rev-parse', '--verify', '--end-of-options', args.base + '^{commit}') if args.base else None
    revision = git('rev-parse', 'HEAD')
    if git('status', '--porcelain'):
        revision += '-dirty'
    common = dict(schema='retroflux.profile.v1', project=data['project'],
                  toolchain=output(['rustc', '-V'], text=True).strip())
    if base:
        common.update(pairing='ab-ba', pair_id=secrets.token_hex(32))
    candidate = dict(**common, revision=revision, cases=[])
    before = dict(**common, revision=base, cases=[])
    targets = ROOT / 'target/profile-build'
    # Features such as `hardware` change the binary, so keep each apart.
    suffix = args.features and '-' + args.features.replace(',', '-').replace(' ', '-')
    builds = [(candidate, build(ROOT, targets / ('time' + suffix), features=args.features))]
    if base:
        builds.insert(0, (before, baseline(base, temp)))
    instrument = None if args.timing_only else build(
        ROOT, targets / ('instrument' + suffix), counters=True, features=args.features)
    sampling = build(ROOT, targets / 'sample', symbols=True) if args.sample else None
    for i in range(args.trials):
        print(f'Timing {i + 1}/{args.trials}', file=sys.stderr)
        for report, binary in builds[::1 if i % 2 == 0 else -1]:
            append_pass(report, data, run_pass(binary, 'time', data, args), args, 'time')
        if base:
            for a, b in zip(before['cases'], candidate['cases'], strict=True):
                if a['digest'] != b['digest']:
                    raise ValueError(f"{a['name']}: base and candidate output differ")
    if instrument:
        print('Counting guest work (separate build)', file=sys.stderr)
        mode = 'instrument' if args.case else 'summary'
        append_pass(candidate, data, run_pass(instrument, mode, data, args), args, 'instrument')
    if sampling:
        print('Sampling selected window (separate build)', file=sys.stderr)
        candidate['cases'][0]['stacks'] = sample(sampling, compact(data), args.first, args.frames, args.repeat)
    return candidate, before if base else None


MAX_CAPTURE = 32 * 1024 * 1024


def pack_series(values):
    runs = []
    for value in values:
        if runs and runs[-1] == value:
            runs[-2] += 1
        else:
            runs.extend((1, value))
    packed = {'runs': runs}
    return packed if len(compact(packed)) < len(compact(values)) else values


def encode_capture(capture):
    cells = sum(len(series) for case in capture['cases'] for series in case['counters'].values())
    if cells > MAX_CAPTURE // 2:
        raise ValueError('Too many counter cells; select a shorter window or one case')
    data = compact(capture)
    if len(data) <= MAX_CAPTURE:
        return data
    # Keep small captures compatible with older readers. Never drop idle
    # buckets or thin out frames to make a suite fit.
    cases = [dict(case, counters={key: pack_series(values)
                                  for key, values in case['counters'].items()})
             for case in capture['cases']]
    data = compact(dict(capture, schema='retroflux.profile.v2', cases=cases))
    if len(data) > MAX_CAPTURE:
        raise ValueError('Capture exceeds 32 MiB; select fewer trials, frames or cases')
    return data


def write_capture(path, data):
    # Keep complete input for offline recovery if Lab report generation fails.
    partial = path.with_suffix('.tmp')
    partial.write_bytes(data)
    partial.replace(path)


def publish(directory, candidate, base):
    current = encode_capture(candidate)
    previous = encode_capture(base) if base else None
    directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    path = directory / 'capture.json'
    write_capture(path, current)
    cmd = [*LAB, 'profile', 'compare' if base else 'report', '--input', path,
           '--output', directory / 'report.json', '--html', directory / 'index.html']
    if base:
        path = directory / 'base.json'
        write_capture(path, previous)
        cmd.extend(['--base', path])
    subprocess.run(cmd, cwd=ROOT, check=True, timeout=HELPER_TIMEOUT)
    print(f"{len(candidate['cases'])} routes · {directory / 'index.html'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--suite', default='ntsc', choices=['ntsc', 'ntsc-wipeout'])
    parser.add_argument('--case')
    parser.add_argument('--first', type=int, default=1, help='first measured frame (one-based)')
    parser.add_argument('--frames', type=int, help='window length (default: through end)')
    parser.add_argument('--trials', type=int, default=3, help='trials per side (default: 3)')
    parser.add_argument('--compare', action='store_true', help=argparse.SUPPRESS)
    parser.add_argument('--base', help='compare against a trusted Git revision (executes native code)')
    parser.add_argument('--timeout', type=int, default=1800, help='seconds per timing or counter process')
    parser.add_argument('--sample', action='store_true', help='sample one --case with sample or perf')
    parser.add_argument('--repeat', type=int, default=12, help='sample replay count, including pre-roll')
    parser.add_argument('--options', help='comma-separated core options, as key=value')
    parser.add_argument('--features', default='', help='Cargo features to build, such as hardware')
    parser.add_argument('--timing-only', action='store_true', help='skip work counters')
    parser.add_argument('--output', type=Path, help='new private directory (default: target/profiles/<run>)')
    args = parser.parse_args()
    if (args.options or args.features) and (args.base or args.sample):
        parser.error('--options and --features conflict with --base and --sample')
    if args.compare and not args.base:
        parser.error('profile:compare requires --base REV')
    if args.sample and (not args.case or args.timing_only):
        parser.error('--sample requires --case and conflicts with --timing-only')
    if not (1 <= args.first and (args.frames is None or args.frames > 0) and args.timeout > 0
            and (2 if args.base else 1) <= args.trials <= 64 and 1 <= args.repeat <= 1000):
        parser.error('expected positive window/timeout, 1–64 trials (2+ for --base), 1–1000 repeats')
    dest = args.output or ROOT / 'target/profiles' / secrets.token_hex(6)
    if dest.exists():
        parser.error('output directory already exists')
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        publish(dest.absolute(), *capture(args, workload(args), Path(tmp)))


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
