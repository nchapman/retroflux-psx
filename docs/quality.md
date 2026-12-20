# Checking retroflux-psx

The [SDK adapter](../src/lib.rs) handles media, firmware and host callbacks.
The [libretro export](../libretro/src/lib.rs) wraps that adapter. Both use
[System](../src/system.rs) for console execution, device scheduling and
machine states. The [CHD reader](../src/media.rs) supplies sectors; the
[CD controller](../src/cd.rs) handles guest-visible timing. See the
[local SDK prerequisite](../README.md#building-locally) before building.

## Interpreting the Wipeout mismatch

The frozen `ntsc` suite targets stock behavior, but the Wipeout entry in
lock `41f4f46e` resolves `beetle_psx_patch_scus94301_fastio=enabled`.
The option is a per-title default, not an explicit plan setting. Reproduce
with the trusted paths and private bundle from the [gameplay guide](../suites/gameplay/README.md):

```sh
mise run build:export
mise run lab -- --local retroflux.local.toml suite run --suite ntsc --case wipeout
```

At `5101920`, frame 890 matches. At 891 the first differing `system` byte
is `0x19a7c` (reference `0x14`, candidate `0x7f`). Beetle `0e58788` registers
`scus94301_xram_writes` for Fast I/O in `patch_manager/patch_manager.c`.
Its 16 redirected calls account for all 48 differing RAM bytes. These are
writes by the reference patch manager, not by the emulated CPU or DMA.

A separate diagnostic replay with only Fast I/O disabled on the reference
matched all five channels through frame 5,400. This does **not** pass the
frozen case. Do not override the option for acceptance, filter the writes,
or implement title detection in the machine. Resolving the conflict between
the stock profile and the frozen reference requires a baseline-owner decision.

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
accepts no `--workload`; Lab's `bench:suite` workload v1 cannot supply the BIOS.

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
