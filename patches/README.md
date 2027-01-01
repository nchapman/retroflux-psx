# Source of the game patches

The core contains patches from Beetle PSX's Patch Manager as words of machine
code, in [`src/patch`](../src/patch). This is the source that those words are
built from, unchanged from `patch_manager` at the revision in
[NOTICE-Beetle](../NOTICE-Beetle). Building the core does not need it.

| Directory | Patch | Words |
| --- | --- | --- |
| `burning-road` | Fast loading, widescreen and draw distance, `SLUS-00324` | [`burning_road.rs`](../src/patch/burning_road.rs) |
| `final-fantasy-vii` | Fast loading, `SCUS-94163` to `SCUS-94165` | [`final_fantasy_vii.rs`](../src/patch/final_fantasy_vii.rs) |
| `ridge-racer` | Fast loading, widescreen and draw distance, `SCUS-94300` | [`ridge_racer.rs`](../src/patch/ridge_racer.rs) |
| `ridge-racer-revolution` | Fast loading, widescreen and draw distance, `SLUS-00214` | [`ridge_racer_revolution.rs`](../src/patch/ridge_racer_revolution.rs) |
| `wipeout` | Fast loading, widescreen and draw distance, `SCUS-94301` | [`wipeout.rs`](../src/patch/wipeout.rs) |

Widescreen is the same source, `ridge-racer/rr_ws.c`, for all four games.
Draw distance is `*gfx*` in each directory.

To rebuild them, use the `build.sh` or `generate.py` beside each source
[upstream](https://github.com/libretro/beetle-psx-libretro/tree/0e58788ab10521f18a96c5b0a956589044a7c6c1/patch_manager)
and a `mipsel-linux-gnu` GCC.

To add a patch, describe it in a file in `src/patch` and list its game in
[`src/patch.rs`](../src/patch.rs). Tests check every patch in that list. Then
[record the game](../suites/gameplay/README.md#record-with-openrouter) with the
patch on in Beetle, and compare.
