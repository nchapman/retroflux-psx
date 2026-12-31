# Source of the game patches

The core contains patches from Beetle PSX's Patch Manager as words of machine
code, in [`src/patch`](../src/patch). This is the source that those words are
built from, unchanged from `patch_manager` at the revision in
[NOTICE-Beetle](../NOTICE-Beetle). Building the core does not need it.

| Directory | Patch | Words |
| --- | --- | --- |
| `ridge-racer` | Fast loading, `SCUS-94300` | [`ridge_racer.rs`](../src/patch/ridge_racer.rs) |

To rebuild them, use upstream's [`build.sh`](https://github.com/libretro/beetle-psx-libretro/blob/0e58788ab10521f18a96c5b0a956589044a7c6c1/patch_manager/rr/build.sh)
and a `mipsel-linux-gnu` GCC.

To add a patch, describe it in a file in `src/patch` and list its game in
[`src/patch.rs`](../src/patch.rs). Tests check every patch in that list.
