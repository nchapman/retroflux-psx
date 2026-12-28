#!/usr/bin/env python3
"""Replay the frozen acceptance suites in both CPU modes and replace the play profile.

The SDK's own `record` replays each case once, as `retroflux.toml` sets it up:
with the interpreter. Most players use the recompiler, so releases need both.
Only use trusted local cores and suites: this runs native code.
"""

import json
import os
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def suites(project):
    """Lock files of the acceptance suites."""
    workspace = ROOT / project["project"].get("workspace", ".retroflux")
    return [workspace / suite["workspace"] / "lock.json"
            for suite in project["suites"].values() if suite["group"] == "acceptance"]


def timing(lock, core, firmware):
    """A Lab run that replays without comparing, for frames need not match."""
    names = json.loads(lock.read_text(encoding="utf-8"))["plan"].get("firmware", {})
    given = [arg for name in names for arg in ("--firmware", f"{name}={firmware[name]}")]
    return ["sh", "tools/lab.sh", "suite", "bench", "--candidate", str(core), *given, "--trials", "1",
            "--candidate-option", "retroflux_psx_cpu=recompiler", str(lock)]


def main(sdk_tools):
    sys.path.insert(0, sdk_tools)
    import pgo

    work = ROOT / "target/pgo"
    work.mkdir(parents=True, exist_ok=True)
    env = {key: value for key, value in os.environ.items()
           if key not in ("CARGO_BUILD_TARGET", "CARGO_TARGET_DIR")}
    triple = pgo.rust()[1]
    paths = tomllib.loads((ROOT / "retroflux.local.toml").read_text(encoding="utf-8"))["paths"]
    project = tomllib.loads((ROOT / "retroflux.toml").read_text(encoding="utf-8"))
    firmware = {name: ROOT / path for name, path in paths.get("firmware", {}).items()}
    core = pgo.instrumented(ROOT, triple, env, work)
    with tempfile.TemporaryDirectory(dir=work) as tmp:
        config = Path(tmp) / "local.toml"
        config.write_text(pgo.local_config(paths, core), encoding="utf-8")
        env = dict(os.environ, LLVM_PROFILE_FILE=f"{tmp}/%4m.profraw")
        jobs = min(32, max(1, (os.cpu_count() or 1) // 4))
        subprocess.run(["sh", "tools/lab.sh", "--local", config, "suite", "run", "--group", "acceptance",
                        "--jobs", str(jobs)], cwd=ROOT, check=True, env=env)
        for lock in suites(project):
            subprocess.run(timing(lock, core, firmware), cwd=ROOT, check=True, env=env)
        pgo.store(ROOT / pgo.PROFILE, sorted(Path(tmp).glob("*.profraw")), triple)


if __name__ == "__main__":
    os.chdir(ROOT)
    main(sys.argv[1])
