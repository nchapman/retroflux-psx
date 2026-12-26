#!/bin/sh
# Build around, check or record the play profile with the pinned SDK's tool.
set -eu

# Only an explicit override may bypass the project's pinned SDK.
script=${RETROFLUX_PGO:-}
if [ -z "$script" ]; then
    script=$(cargo metadata --format-version=1 --locked | python3 -c '
import json, pathlib, sys
packages = json.load(sys.stdin)["packages"]
sdk = next(p for p in packages if p["name"] == "retroflux-sdk")
print(pathlib.Path(sdk["manifest_path"]).parents[2] / "tools/pgo.py")')
fi
exec python3 -B "$script" "$@"
