#!/bin/sh
set -eu

# Only an explicit override may bypass the project's pinned toolchain.
if [ -n "${RETROFLUX_LAB:-}" ]; then
    exec "$RETROFLUX_LAB" "$@"
fi

rev=e68ef87a23d675746b1d59c338a0769eaedf89bd
cache="${XDG_CACHE_HOME:-${HOME:+$HOME/.cache}}"
case "$cache" in
    /*) ;;
    *) echo "Lab needs an absolute, private XDG_CACHE_HOME or HOME" >&2; exit 2 ;;
esac
root="$cache/retroflux/lab/$rev"
lab="$root/bin/retroflux-lab"
if [ ! -x "$lab" ]; then
    (umask 077; cargo install --locked --root "$root" --git https://github.com/nchapman/retroflux.git \
        --rev "$rev" retroflux-lab)
fi
exec "$lab" "$@"
