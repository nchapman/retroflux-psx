# retroflux-psx

**Rust port of Beetle PSX.** The native [Retroflux SDK adapter](src/lib.rs)
and [libretro export](libretro/) run the same [PlayStation machine](src/system.rs).
The export matched the pinned software reference on all 20 [frozen gameplay
routes](suites/gameplay/README.md#frozen-coverage): 114,720 frames of video,
audio, AV metadata, system RAM and save RAM. This covers the recorded inputs
and settings, not every game or hardware configuration.

The target is single-disc NTSC-U with full BIOS boot, an interpreter, stock
clocks and disc speed, 1× software rendering, a digital pad on port 1, port 2
disconnected and one memory card in slot 1. Other regions, analog controllers,
disc swaps and fast boot are out of scope. See [architecture](PLAN.md) and
[acceptance requirements](ROADMAP.md).

Loading requires both:

- A full path to a self-contained CHD v5 CD image (raw Mode 2 and audio
  tracks). No byte-backed or no-content launch is supported.
- The pinned US `scph5501.bin` (512 KiB, checked by name, size and BLAKE3).
  Supply it separately to the SDK or in the libretro system directory.

The core exposes 2 MiB of system RAM and 128 KiB of card save RAM. Machine
states are separate from host-managed card data. Restore both to replay a
checkpoint with its original card.

## Building locally

**The SDK and Lab pin `e069954` is unpublished.** It is a local commit in the sibling
`../retroflux` checkout. Cargo uses a Git dependency, not a relative path:
it must already have the revision cached or be configured to fetch it from
that checkout. A fresh fetch from the public URL alone is insufficient.
The [Lab wrapper](tools/lab.sh) builds
and caches it on first use unless `RETROFLUX_LAB` selects a trusted executable.

With that SDK available, install mise and a C compiler/linker (on Linux also
install `pkg-config`, `libasound2-dev` and `libudev-dev`). Review `mise.toml`
before trusting it. The following needs no BIOS, disc or reference core:

```sh
mise trust
mise install
mise run check
mise run build:export
```

Generate RetroArch metadata from the trusted release library (use `.so` on
Linux). Lab executes native code in-process to read the exported name,
version, extensions and full-path flag. This does not boot a game.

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

Run `mise run test:cpu` for the release CPU tests. To measure standalone
interpreter throughput without a BIOS or disc:

```sh
cargo build --locked --release --example cpu_bench
./target/release/examples/cpu_bench
```

The example prints one SDK `bench::Report` JSON line for
`psx/cpu/integer-load-branch`. Each of the 120 `frames` is **94,208 CPU
instructions**, not a video frame. After one untimed warmup window, the
cached loop mixes integer operations, RAM loads and stores, load dependencies
and alternating branch outcomes with useful delay slots. The timed run and
a fresh replay must both match a pinned BLAKE3 digest of each window's PC,
cycle count, general registers and data word. Hashing is outside the timed
windows. This measures `Cpu::step` on a minimal bus, not boot or gameplay.

## Verification

See [quality checks](docs/quality.md) for opt-in BIOS tests, native/export
cross-restore, boot benchmarks and profiling. Lab's standalone `conformance`
uses an empty system directory, so even with `--content` it cannot supply the
required BIOS. Metadata generation is not a conformance test.

`mise run doctor:public` checks public plans and pins. For private replay,
follow the [gameplay guide](suites/gameplay/README.md). Review every path in
your untracked `retroflux.local.toml` against the example before authorizing
native code. After `build:export`, `mise run doctor` checks local readiness;
`mise run verify` rebuilds and replays the acceptance suites. Only a full
comparison on every required channel can establish gameplay parity.

Keep firmware, disc images, saves, recordings, binaries, captures, local
paths and credentials private. No firmware or games are supplied.

## License

The emulator port is **GPL-2.0-or-later**. See [COPYING](COPYING) and
[NOTICE-Beetle](NOTICE-Beetle) for the license and pinned upstream provenance.
[NOTICE-Retroflux](NOTICE-Retroflux) covers the original starter material
separately.
