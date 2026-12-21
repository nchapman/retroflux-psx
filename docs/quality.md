# Checking retroflux-psx

The [SDK adapter](../src/lib.rs) handles media, firmware and host callbacks.
The [libretro export](../libretro/src/lib.rs) wraps that adapter. Both use
[System](../src/system.rs) for console execution, device scheduling and
machine states. The [CHD reader](../src/media.rs) supplies sectors; the
[CD controller](../src/cd.rs) handles guest-visible timing. See the
[local SDK prerequisite](../README.md#building-locally) before building.

## Stock Wipeout replay

Run the dedicated [acceptance case](../suites/gameplay/README.md#frozen-coverage)
after building the export and installing the reviewed private inputs:

```sh
mise run lab -- --local retroflux.local.toml suite run --suite ntsc-wipeout --case wipeout
```

The old combined lock (`41f4f46e`) inherited Beetle’s Fast I/O default.
At frame 891, `system` offset `0x19a7c` was `0x14` on the reference and
`0x7f` on the candidate. In Beetle `0e58788`, the patch manager’s
`scus94301_xram_writes` redirects 16 calls, accounting for all 48 differing
bytes. These are not emulated CPU or DMA writes. The stock plan disables
the patches on the reference, without changing the emulator or filtering
RAM. Use the new recording and lock together; the old recording ends at
the starting lights with stock disc timing.

## RAM diagnostics

With `--features diagnostics`, the SDK's observed step accepts a Retroflux
`Watch` targeting a physical byte in `system` RAM. CPU writes preserve the
logical alias and instruction PC. DMA writes report the RAM address without
a CPU PC. The watch observes committed bytes, including unchanged stores;
it is not part of the saved machine or the normal export.

## Public checks

Start with `mise run check`. The two lint reviews, `mise run lint:strict`
and `mise run lint:complexity`, are advisory. Inspect panic paths and large
functions in context. Explain surprising timing constants with a regression
test. For a fast path, compare against simple execution both inside its safe
window and at the first event that must stop it.

- `mise run coverage` reports native library and integration tests with
  default features. CI installs `cargo-llvm-cov` 0.9.1 and
  `mise exec -- rustup component add llvm-tools-preview`. Inline tests
  contribute to the total. Look for missed branches in image validation,
  restore and device scheduling, not a target percentage.
- `mise run audit` needs `cargo-deny` (tested with 0.22.3) and current
  RustSec data. It checks advisories, licenses, duplicate versions and
  sources, including development dependencies. Inspect warnings and review
  [the policy](../deny.toml) on lockfile changes. The license check excludes
  unpublished packages, including this workspace and the pinned SDK. Review
  those manually and resolve distribution rights separately.

## Opt-in BIOS tests

`mise run check` includes all-feature workspace tests but skips ignored tests.
The public [headless tests](../tests/headless.rs) cover missing or invalid
firmware and reject no-content and byte-backed loads. To exercise a real boot,
set `PSX_CHD` and `PSX_BIOS` in your private shell to absolute paths to a
supported US disc and the pinned `scph5501.bin`. From the workspace root:

```sh
cargo test --release --locked -p retroflux-psx --test headless --features profile -- --ignored
cargo test --release --locked -p retroflux-psx-libretro -- --ignored
```

The first compares native output with direct machine execution and checks
card ownership, restore, reset and counters. The [export test](../libretro/src/parity.rs)
compares the two adapters and exercises cross-restore at load and around a
BIOS display mode change, then checks reset and cold reload. Set `PSX_OTHER_CHD`
to the absolute path of a different supported US disc to also exercise
concurrent native sessions and rejection of a foreign title’s state by both
adapters. Set `PSX_RECORDING` to the absolute path of the matching single-pad
`.rfr` to additionally replay the whole route on both adapters. This checks
video, stereo output and AV on each step, then branches twice at frame 921
(during a CD DMA transfer on the Crash pilot), halfway through the recording
and four frames before the end. Each branch compares four steps of output,
full continuation state and card bytes with uninterrupted execution.
Neither test compares against Beetle PSX.

The lower-level [system tests](../src/system.rs) instead read the BIOS from
`firmware/scph5501.bin` in the workspace, **not** `PSX_BIOS`. The RAM test
needs only that file. The disc test uses `PSX_DISC` and defaults to two frames;
set `PSX_FRAMES` for a longer run with checkpoint replay at selected frames.

```sh
cargo test --release --locked -p retroflux-psx --lib boot_rom_initializes_ram -- --ignored
PSX_DISC="$PSX_CHD" PSX_FRAMES=120 cargo test --release --locked -p retroflux-psx --lib boot_disc -- --ignored
```

## Comparing boot throughput

Keep `PSX_CHD` and `PSX_BIOS` set to the same private files for both runs.
The [native benchmark](../examples/bench.rs) times the first 120 frames
without pad input or warm-up, excluding load time. It reports per-frame
percentiles and the slowest individual frame. A fresh untimed pass hashes
video, audio, AV parameters and final system and save RAM, not a full state.

```sh
mise run bench:native
mise run bench:compare -- HEAD --pairs 4 --json
```

The [comparison driver](../tools/bench_compare.py) needs Python 3, Git and
tar. It executes both revisions, so choose a trusted base with a compatible
`examples/common` and committed lockfile. It copies the current `bench.rs`
into the base, builds separate release binaries and alternates trial order.
Frame counts and digests must agree. A negative median paired change means
less elapsed time. This checks repeatability, not hardware accuracy. The probe
accepts no `--workload`; the native workload v1 format cannot supply the BIOS.

## Iterating on a gameplay window

For a quick local comparison, set `PSX_BIOS` and `PSX_CHD` as for boot,
`PSX_RECORDING` to a matching frozen recording, `PSX_SKIP` to the number of
frames before the window and `PSX_CHECKPOINTS` to a private scratch directory.
Run `cargo run --locked --release --example window`. The first run plays the
prefix and saves the machine and card. Repeats restore both and time only
the next 120 frames. Compare the printed frame count, nanoseconds and final
machine-plus-card digest against the same window on the baseline. Use fresh
checkpoints after changing firmware, disc, settings or state format; cached
runs deliberately skip the full disc hash. Never commit these files. Check
full replay separately: a restored window cannot detect prefix divergence
or transient differences in audio and video.

The scheduler considers only cached RAM polls with repeatable pipeline
state. Unlike Beetle PSX `0e58788ab10521f18a96c5b0a956589044a7c6c1`
(`cpu.c`, `CPU_PollStep`), discovery needs no patch list. A turn must finish
before the next device deadline. Counter stores are never combined under
`diagnostics`, so watchpoints see every write.

## Comparing gameplay against Beetle

Use Lab's paired libretro benchmark for firmware-backed playback. Build the
release export, then time both suites serially on an otherwise idle host:

```sh
mise run build:export
mise run lab -- --local retroflux.local.toml suite bench --suite ntsc --paired --verify-first --trials 1
mise run lab -- --local retroflux.local.toml suite bench --suite ntsc-wipeout --paired --verify-first --trials 1
```

The preflight checks the frozen comparisons outside the timed trials. Omit
`--verify-first` only after verifying the same export, locks and settings
separately. Without `--paired`, Lab times only the candidate. Compare the
same frame range from power-on, sum elapsed times across both suites before
computing throughput, and check individual routes too. One pair is a survey;
repeat close results with multiple trials so the order alternates. Keep the
reports private. Neither the native boot probe nor a selected fast interval
establishes a gameplay win.

## Profiling boot work

With the same environment, collect [per-frame counters](../src/profile.rs)
separately from timing. Keep the output private:

```sh
umask 077
mkdir -p target
cargo run --release --locked --example profile --features profile > target/boot.jsonl
```

The [profile example](../examples/profile.rs) emits 120 JSON lines, each
with a one-based `frame` and `counts` for `video.frames`, `cpu.cycles` and
`audio.samples` (stereo pairs). These are work counts, not wall-clock times
or a Lab `profile report` capture. Leave `profile` off for normal exports.
