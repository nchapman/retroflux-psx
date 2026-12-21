#!/bin/sh
set -eu

# Only an explicit override may bypass the project's pinned toolchain.
if [ -n "${RETROFLUX_LAB:-}" ]; then
    exec "$RETROFLUX_LAB" "$@"
fi

rev=7acdbb24bb406b2a426a9c1ad5082a7c3d2a9a0d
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
