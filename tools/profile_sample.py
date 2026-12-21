# SPDX-License-Identifier: MIT
"""Sample a native replay, retaining only stacks rooted at profile_window."""

from collections import Counter
from contextlib import contextmanager
from itertools import chain
import os
from pathlib import Path
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time


_TIMEOUT = 300
_MAX_COUNT = (1 << 53) - 1


def _mac_paths(lines):
    # sample prints inclusive counts. Charge only the residual at each node
    # to its own stack, including when the node also has children.
    rows = iter(lines)
    for line in rows:
        if line.strip() == 'Call graph:':
            break
    stack = []
    for line in chain(rows, ['']):
        match = re.match(r'([ +!:|]*)(\d+) (.+)', line)
        indent = len(match[1]) if match else 0
        while stack and stack[-1][0] >= indent:
            _, name, count = stack.pop()
            if count:
                yield [node[1] for node in stack] + [name], count
        if not line.strip():
            break
        if not match:
            raise ValueError('Malformed sample call graph')
        name = re.split(r'\s+\(in ', match[3], maxsplit=1)[0].strip()
        count = int(match[2])
        if stack:
            stack[-1][2] -= count
            if stack[-1][2] < 0:
                raise ValueError('Inconsistent sample call graph counts')
        stack.append([indent, name, count])


def _perf_paths(lines):
    # perf script -F time,ip,sym,dso separates leaf-first chains by blank lines.
    stack = []
    for line in lines:
        if not line.strip() or re.match(r'\s*\d+\.\d+:', line):
            if stack:
                yield stack[::-1], 1
                stack.clear()
        match = re.match(r'\s*(?:\d+\.\d+:\s+)?[\da-fA-F]+\s+(.+?)\s+\(.*\)\s*$', line)
        if match:
            stack.append(re.sub(r'\+0x[\da-fA-F]+$', '', match[1]))
    if stack:
        yield stack[::-1], 1


def _window(name):
    # Also recognize the v0 encoding when no demangler is installed.
    return bool(re.search(r'(?:^|::)profile_window(?:::h[0-9a-f]+)?$', name)
                or re.fullmatch(r'_+RNv\w*14profile_window(?:\.llvm\.\d+)?', name))


def _demangle(names):
    symbols = sorted(name for name in names if name.startswith(('_R', '__R')))
    if not symbols:
        return {}
    for tool in ('rustfilt', 'llvm-cxxfilt', 'c++filt'):
        binary = shutil.which(tool)
        if not binary:
            continue
        data = '\n'.join(name.removeprefix('_') if name.startswith('__') else name
                         for name in symbols) + '\n'
        result = subprocess.run([binary], input=data, text=True, capture_output=True, timeout=30)
        decoded = result.stdout.splitlines()
        if not result.returncode and len(decoded) == len(symbols):
            return dict(zip(symbols, decoded))
    return {}


def _label(name):
    if '/' in name or '\\' in name:
        return '[unknown]'
    name = ' '.join(name.split())
    if not name or not name.isprintable():
        return '[unknown]'
    # Long generic Rust names can exceed Lab's 512-byte label budget.
    encoded = name.encode()
    if len(encoded) > 512:
        return encoded[:250].decode(errors='ignore') + '…' + encoded[-250:].decode(errors='ignore')
    return name


def _fold(paths):
    scoped = Counter()
    for path, count in paths:
        for index, name in enumerate(path):
            if _window(name):
                scoped[tuple(path[index:])] += count
                break
    if not scoped:
        raise ValueError('No profile_window samples; check symbols and unwinding or increase --repeat')
    if sum(scoped.values()) > _MAX_COUNT:
        raise ValueError('Sample count exceeds the JavaScript safe integer range')
    decoded = _demangle({name for path in scoped for name in path})
    folded = Counter()
    for path, count in scoped.items():
        folded[tuple(_label(decoded.get(name, name)) for name in path)] += count
    return [{'frames': list(path), 'count': count} for path, count in sorted(folded.items())]


@contextmanager
def _process(command, **kwargs):
    with subprocess.Popen(command, **kwargs) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.kill()


def _ready(stream, prefix, message):
    deadline = time.monotonic() + _TIMEOUT
    line = bytearray()
    while len(line) < 4096:
        if not select.select([stream], [], [], max(0, deadline - time.monotonic()))[0]:
            raise ValueError(f'Timed out: {message}')
        byte = os.read(stream.fileno(), 1)
        if not byte:
            break
        line.extend(byte)
        if byte == b'\n':
            if line.startswith(prefix):
                return
            break
    raise ValueError(message)


def _prepare(target, workload):
    # The second newline releases the measured loop. Never send it before
    # the sampler has acknowledged attachment, even for a tiny replay.
    data = memoryview(workload + b'\n')
    deadline = time.monotonic() + _TIMEOUT
    fd = target.stdin.fileno()
    os.set_blocking(fd, False)
    while data:
        if not select.select([], [fd], [], max(0, deadline - time.monotonic()))[1]:
            raise ValueError('Timed out sending sample workload')
        data = data[os.write(fd, data):]
    os.set_blocking(fd, True)
    _ready(target.stdout, b'READY\n', 'Sample replay did not signal READY')


def _replay(target, recorder):
    if recorder.poll() is not None:
        raise ValueError('Sampler exited before replay')
    output, _ = target.communicate(b'\n', timeout=_TIMEOUT)
    if target.returncode or output.strip() != b'DONE':
        raise ValueError('Sample replay failed or did not signal DONE')
    if recorder.wait(timeout=30):
        raise ValueError('Sampler failed; check profiling permissions')


def _mac(target, tool, directory):
    report = directory / 'report'
    command = [tool, str(target.pid), str(_TIMEOUT + 30), '1', '-mayDie', '-file', report]
    with _process(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as recorder:
        # The PID-specific banner is sample's only attachment signal. The
        # report is written on exit, not on attach. Require actual in-window
        # stacks below: a short run can finish during symbol collection.
        _ready(recorder.stdout, f'Sampling process {target.pid} '.encode(),
               'sample could not attach; check permissions')
        _replay(target, recorder)
    with report.open(errors='replace') as lines:
        return _fold(_mac_paths(lines))


def _linux(target, tool, directory):
    data = directory / 'perf.data'
    control, peer = socket.socketpair()
    with control, peer:
        fd = peer.fileno()
        command = [tool, 'record', '--no-buildid-cache', '-o', data, '-p', str(target.pid), '-e', 'cpu-clock:u',
                   '-F', '997', '--call-graph', 'dwarf', '--delay=-1', '--control', f'fd:{fd},{fd}']
        with _process(command, pass_fds=(fd,), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as recorder:
            peer.close()
            control.sendall(b'enable\n')
            _ready(control, b'ack\n', 'perf could not attach; check perf permissions and --control support')
            _replay(target, recorder)
    with tempfile.TemporaryFile(mode='w+', errors='replace', dir=directory) as script:
        result = subprocess.run([tool, 'script', '-i', data, '-F', 'time,ip,sym,dso'],
                                stdout=script, stderr=subprocess.DEVNULL, timeout=_TIMEOUT)
        if result.returncode:
            raise ValueError('perf script failed to decode samples')
        script.seek(0)
        return _fold(_perf_paths(script))


def sample(binary, workload, first, frames, repeat):
    """Run one single-line Lab workload and return weighted root-first stacks."""
    workload = workload.rstrip(b'\r\n')
    if not workload or b'\n' in workload or b'\r' in workload:
        raise ValueError('Sample workload must be one JSON line')
    if sys.platform not in ('darwin', 'linux'):
        raise ValueError('Sampling requires macOS sample or Linux perf')
    mac = sys.platform == 'darwin'
    name = 'sample' if mac else 'perf'
    tool = shutil.which(name)
    if not tool:
        raise ValueError(f'Sampling requires {name} on PATH')
    command = [binary, '--mode', 'sample', '--first', str(first), '--repeat', str(repeat)]
    if frames is not None:
        command.extend(['--frames', str(frames)])
    try:
        with tempfile.TemporaryDirectory() as directory:
            with _process(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as target:
                _prepare(target, workload)
                return (_mac if mac else _linux)(target, tool, Path(directory))
    except subprocess.TimeoutExpired as error:
        raise ValueError('Sampling timed out') from error
    except OSError as error:
        raise ValueError(f'Cannot sample replay with {name}: {error.strerror}') from error
