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

**The SDK pin `98c7763` is unpublished.** It is a local commit in the sibling
`../retroflux` checkout. Cargo uses a Git dependency, not a relative path:
it must already have the revision cached or be configured to fetch it from
that checkout. A fresh fetch from the public URL alone is insufficient.
[Lab](tools/lab.sh) remains pinned separately to `b7f3b5d`; the wrapper builds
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

## CPU toolkit pilot

Stock execution remains the default. With `cpu-toolkit`, [nine R3000A rows](src/cpu/toolkit.rs)
handle ADD, ADDU, SUBU, ADDIU, SLL, BEQ, BNE, LW and SW. After the timed
fetch and interrupt check, the pilot decodes and executes each word immediately.
Other words fall back to stock without a second fetch. Branches and memory
accesses use the guest’s existing helpers for delay slots, pending loads,
bus timing and faults. The core has no plan cache, runtime IR or compiler.

The [differential tests](src/cpu/toolkit/tests.rs) also reuse compact plans
from the same decoder. A plan holds only the original word and a row tag.
Before reading live operands or issuing an effect, the tests check the full
word against the actual fetch. They compare ordered bus events, cycles and
serialized CPU state with stock. A separate [test-only recorder](src/cpu/toolkit/tests/prepared.rs)
uses the shared `Word` operations for the five arithmetic rows and declines
branches and memory accesses.

For a CPU-only effect with ordinary load retirement, follow BEQ: use
`issue_cpu` and read operands from the supplied snapshot. A pending load
may already have changed the register file. Use the dedicated load and
store paths for bus operations. Update the independent ownership matrix
in `tests.rs` and add a focused behavior test. The matrix also checks
recorder support and stale plans; there are no separate opcode lists for them.

```sh
mise run test:cpu
cargo build --locked --release -p retroflux-psx-libretro --features cpu-toolkit --target-dir target/pilot
```

For replay, point a separate private local config at that pilot export and
run `mise run lab -- --local CONFIG verify`. The ordinary `mise run verify`
rebuilds the stock export.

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
