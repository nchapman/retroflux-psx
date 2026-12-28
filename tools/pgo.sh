#!/bin/sh
set -eu

# Only exports use the switch. Explicit PGO commands always use the SDK tool.
if [ "${1:-}" = export ]; then
    shift
    case "${RETROFLUX_PGO:-0}" in
        0) exec cargo build --release --locked --workspace "$@" ;;
        1) set -- build "$@" ;;
        *) echo 'Set RETROFLUX_PGO to 0 or 1' >&2; exit 2 ;;
    esac
fi

# Use the SDK that the core depends on, not another version in the graph.
script=$(cargo metadata --format-version=1 --locked | python3 -c '
import json, pathlib, sys
try:
    data = json.load(sys.stdin)
    graph = data["resolve"]
    root = next(node for node in graph["nodes"] if node["id"] == graph["root"])
    sdk, = (p for p in data["packages"] if p["name"] == "retroflux-sdk" and p["id"] in root["dependencies"])
    tool = pathlib.Path(sdk["manifest_path"]).parents[2] / "tools/pgo.py"
except (ValueError, KeyError, TypeError, StopIteration, IndexError):
    sys.exit("pgo: expected one direct retroflux-sdk dependency in the core workspace; check cargo metadata --locked")
if not tool.is_file():
    sys.exit("pgo: pinned retroflux-sdk is missing tools/pgo.py; update the SDK revision")
print(tool)')
# Ours covers both CPU modes.
if [ "${1:-}" = record ]; then
    [ $# -eq 1 ] || { echo 'pgo: record takes no options here; it replays every acceptance suite' >&2; exit 2; }
    exec python3 -B tools/record_play.py "$(dirname "$script")"
fi
exec python3 -B "$script" "$@"
