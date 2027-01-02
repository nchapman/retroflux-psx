# Retroflux PSX

A Sony PlayStation emulator for Retroflux and libretro, ported from Beetle PSX to Rust.

[Releases](https://github.com/nchapman/retroflux-psx/releases) · Technical preview · [Build and test](#build-and-test) · [Verification](#verification)

## Quick start

1. Download the [v0.4.0 ZIP](https://github.com/nchapman/retroflux-psx/releases/tag/v0.4.0) for your frontend's OS and CPU.
   Choose Windows x86-64, macOS ARM64, Linux x86-64, Linux ARM64 (glibc 2.28+),
   Linux ARMv7 (hard-float) or Android ARM64.
   Verify it against `SHA256SUMS`. In RetroArch, extract the library to **Cores** and `retroflux_psx_libretro.info`
   to **Core Info**.
2. Put your US BIOS `scph5501.bin` directly in the frontend's **System**
   directory. The core checks the exact name, size (512 KiB) and BLAKE3 digest.
3. Choose **Load Core** and select the PSX library, then **Load Content** and open
   your single-disc NTSC-U game. Prefer a self-contained CHD v4 or v5 (raw Mode 2
   and audio tracks). You can also open a raw single-track MODE2/2352 `.bin`
   or, on macOS and Linux, a [`.cue` with sibling BINs](#playtesting-and-diagnosing-load-failures).

Expect a full BIOS boot with a digital pad on port 1 and one memory card.
Other regions and fast boot aren't supported. The core needs a full file
path; it can't launch from bytes or without content. Native SDK hosts supply
firmware separately.

The core also offers a [second digital pad](#controllers-and-second-card-playtesting-only)
and a [second card](#second-memory-card), DualShock with rumble and
[multi-disc playlists](#multi-disc-games-playtesting-only).

New in v0.4.0: [game patches](#game-patches-playtesting-only),
[widescreen](#widescreen-playtesting-only), [longer draw distance](#draw-distance-playtesting-only)
and disc changes through the frontend's disk controls.

## Controllers and second card (playtesting only)

Set pad types before loading a game. DualShock starts in analog
mode and rumble requires host support. See [controller settings](docs/playtesting.md#controllers-and-second-card-playtesting-only)
for both ports, analog switching and startup options.

### Second memory card

**Back up your save and use a separate save directory before enabling slot 2.**
Two cards double the raw save size from 128 to 256 KiB. Follow the
[card migration instructions](docs/playtesting.md#second-memory-card) to preserve slot 1.
Save states exclude card data. They may not load in another version: those from
v0.3.0 and earlier don't load in v0.4.0. Save in the game before you update.

## Enhanced graphics (playtesting only)

These core options need a reload, and stock graphics are the default. They
change only the picture: game logic, sound, saves and save states stay those
of the console.

- **Internal resolution** draws at 2× or 4×, on up to five extra threads.
- **Geometry correction** steadies wobbling polygons (`vertices`) and also
  straightens warped textures (`textures`). It works at 1× too, but needs the
  much slower interpreter.
- **Deinterlacing** is on for enhanced pictures. It shows 480i games as whole
  frames, without combing on moving objects, except in 24-bit video.
- **Renderer** is `auto` by default: the GPU draws enhanced pictures, up to
  8×, and is left alone without any. It draws on the frontend's own Vulkan
  device or OpenGL ES 3.0 context; RetroArch may switch its video driver for
  this. Without a usable GPU the core says so and continues in software, at 4×
  at most. A GPU that cannot do 8× draws at 4×. `software` never uses the GPU.
  Cores for macOS and 64-bit Linux have this option; others always draw in
  software.

The console's own picture is always drawn as well, so every enhancement
costs extra time. Loading a state shows the console's picture until the game
draws the next one. [How it works](PLAN.md#enhanced-pictures).

## Game patches (playtesting only)

**Fast loading** is on by default and only affects games that have a patch for
it, from Beetle PSX's Patch Manager. Files then come straight from the disc
image. So far, these US games have one:

- Burning Road
- Final Fantasy VII
- Ridge Racer. The game that it shows while it loads still runs for its usual
  time unless you press Start.
- Ridge Racer Revolution
- Wipeout

Set
`retroflux_psx_fast_io` to `disabled` for the drive's own speed.
[How patches work](PLAN.md#game-patches).

## Widescreen (playtesting only)

**Widescreen** shows more at the sides at 16:9, 16:10, 21:9 or 32:9. It is off
by default, needs a reload, and works with the enhanced graphics above. Set the
frontend's aspect ratio to the one the core provides.

These US games have a patch, from Beetle PSX, that also keeps their 2D in shape
and moves it to the edges. Their menus stay 4:3.

- Burning Road
- Ridge Racer
- Ridge Racer Revolution
- Wipeout

**Widescreen in all other games too** is a second option. It widens only what a
game draws in 3D. Menus, text and backgrounds are stretched, and some games
leave gaps at the sides, where they expect nothing to be seen. Spyro the
Dragon looks right in the scene we checked; Crash Bandicoot has gaps.
[How it works](PLAN.md#widescreen).

## Draw distance (playtesting only)

**Longer draw distance** shows scenery sooner in the same four US games as
above. It is off by default, needs a reload, and works with widescreen. It
also comes from Beetle PSX.

It takes more work, mostly on every other frame. On our ARM test board, Ridge
Racer and Wipeout average up to 13 ms a frame over ten seconds of a race,
within the 16.7 ms that there is. About one frame in five takes longer than
that, often 20 ms or more, so slow handhelds may stutter.

## Multi-disc games (playtesting only)

On macOS and Linux, launch the `.m3u` playlist, not an individual
image. Use the frontend’s disk controls to open the tray, select the next
image and close the tray. The **Disc command** option remains available for
hosts without disk controls. See [playlist format and disc swaps](docs/playtesting.md#multi-disc-games-playtesting-only).

## Playtesting and diagnosing load failures

For multi-track BINs, open the CUE, not track 1. Keep the CUE and all its
BINs in one directory. The [disc and firmware guide](docs/playtesting.md#playtesting-and-diagnosing-load-failures)
covers supported layouts and a preflight command that diagnoses load errors
without running a frame.

<a id="building-locally"></a>

## Build and test

From a Git checkout, use mise, Python 3.11+ and a C compiler/linker. On
Ubuntu, also install `pkg-config`, `libasound2-dev` and `libudev-dev`.
Review [mise.toml](mise.toml) before trusting it. Mise installs Rust and
Cargo fetches the pinned [SDK](https://github.com/nchapman/retroflux-sdk/commit/d8d51d9d1b6ef8e4c197e51a0093dd13b701de80).
These steps need no BIOS, disc or reference core:

```sh
mise trust
mise install
mise run check
mise run build:export
```

`check` verifies formatting, runs Clippy, builds docs and code, and runs
the public tests. `build:export` writes the library to `target/release/`.
Unlike v0.3.0, v0.4.0 uses [play profiles](docs/quality.md#cpu-recompiler)
for ARM64, x86-64 and 32-bit ARM. To use them locally, run
`RETROFLUX_PGO=1 mise run build:export` with Python 3.12+.
The native [SDK adapter](src/lib.rs) and [libretro export](libretro/) run the
same [PlayStation machine](src/system.rs).

To generate RetroArch metadata for your build, use the macOS path below
or substitute `.so` on Linux. The [Lab wrapper](tools/lab.sh) builds and
caches Lab at the SDK revision unless `RETROFLUX_LAB` selects a trusted
executable. Lab loads native code in-process to read the library's name,
version, extensions and full-path flag. It doesn't boot a game.

```sh
core=target/release/libretroflux_psx_libretro.dylib
mise run lab -- core-info --core "$core" --metadata libretro/core-info.toml --output-dir target
cat target/retroflux_psx_libretro.info
```

## R3000A execution

The [CPU](src/cpu.rs) uses checked instruction maps after the timed fetch
and interrupt check. The machine owns pending loads, branch delay slots,
coprocessor access, memory timing and exception retirement. Frame execution
does not require recording or a compiler.

By default, the core recompiles guest code into ARM64, x86-64 or 32-bit ARM
code, which is much faster than interpreting it. The recompiler's
[timing is less exact](src/cpu/recompiler.rs), so frames can differ. Set the
`retroflux_psx_cpu` option to `interpreter` for exact timing: that is the only
mode we compare with Beetle. Geometry correction, and hosts that forbid
generated code such as iOS, always use the interpreter.

Run `mise run test:cpu` for the release CPU tests or the [standalone CPU
benchmark](docs/quality.md#standalone-cpu-benchmark) for interpreter
throughput without a BIOS or disc.

## Verification

On the interpreter, the export matches the pinned Beetle PSX software reference
on every frame of all 64 [frozen gameplay routes](suites/gameplay/README.md#frozen-coverage).
All compare video, audio and AV metadata. The original 20 and the 4 for fast
loading also compare system RAM (2 MiB) and save RAM. This covers those US CHDs
and recorded inputs, not every game or configuration. The [stock profile](ROADMAP.md#frozen-configuration) uses the
interpreter, stock clocks and disc speed, 1× software rendering, a digital
pad on port 1, port 2 disconnected and one card. See [architecture](PLAN.md)
and [acceptance requirements](ROADMAP.md#stock-acceptance-contract).

See [quality checks](docs/quality.md) for opt-in BIOS tests, native/export
cross-restore, boot benchmarks and profiling. Lab's standalone `conformance`
uses an empty system directory, so even with `--content` it cannot supply the
required BIOS. Metadata generation is not a conformance test.

`mise run doctor:public` checks public plans and pins. For private replay,
follow the [gameplay guide](suites/gameplay/README.md). Review every path in
your untracked `retroflux.local.toml` against the [example](retroflux.local.example.toml)
before authorizing native code. After `build:export`, `mise run doctor` checks
local readiness; `mise run verify` rebuilds and replays all 64 routes, including
40 in [shared-psx](suites/gameplay/README.md#shared-gameplay-acceptance).
Only a full comparison on every required channel can establish gameplay parity.

Keep firmware, disc images, saves, recordings, binaries, captures, local
paths and credentials private. No firmware or games are supplied.

## License

The emulator port is **GPL-2.0-or-later**. See [COPYING](COPYING) and
[NOTICE-Beetle](NOTICE-Beetle) for the license and pinned upstream provenance.
[NOTICE-Retroflux](NOTICE-Retroflux) covers the original starter material
separately. See [profiling tool licensing](docs/quality.md#profiling-frozen-gameplay)
for the Python tools.
