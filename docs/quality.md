# Checking retroflux-psx

The [SDK adapter](../src/lib.rs) handles media, firmware and host callbacks.
The [libretro export](../libretro/src/lib.rs) wraps that adapter. Both use
[System](../src/system.rs) for console execution, device scheduling and
machine states. The [media backend](../src/media.rs) supplies sectors; the
[CD controller](../src/cd.rs) handles guest-visible timing. Start with the
[ROM-free build and tests](../README.md#build-and-test).

## Disc handoff

On macOS or Linux, keep `PSX_CHD` and `PSX_BIOS` set as in the
[opt-in BIOS tests](#opt-in-bios-tests). Set `PSX_M3U` to the absolute path
of a supported playlist with at least two entries. The export test exercises
standard SDK and libretro eject and empty-close operations during boot,
then reinserts via the compatibility option. To also replay an in-game handoff, set:

- `PSX_HANDOFF_RECORDING`: a single-pad `.rfr` recorded against that playlist.
  The recording identifies the M3U bytes, not its members. Verify the disc
  hashes separately and keep the playlist order intact. Next to `route.rfr`
  supply `route.ram.b3`: one raw 32-byte BLAKE3 digest of the reference's
  full 2 MiB system RAM after each frame, starting with frame 1. No header.
  Record these with a reference host that performs the same disc commands,
  after watching the handoff and checking reference repeatability. Ordinary
  Lab recordings do not contain tray events or produce this sidecar.
- `PSX_OPEN_AFTER`: number of frames to complete before opening the tray at
  the prompt. The test selects the second playlist entry 120 frames later.
  Use a recording of at least 2,000 frames with at least 200 after eject.

```sh
cargo test --release --locked -p retroflux-psx-libretro -- --ignored
```

The test cross-loads native and export states before eject, with the tray
open, during spin-up, after spin-up and near the end. Each branch replays
four frames twice. It also compares system RAM on every forward step with
Beetle so that a stalled or mistimed swap cannot pass on adapter agreement
alone. Keep both files private.

### Final Fantasy VII probe

Use the US release in **disc 2, disc 1** order. Starting New Game from
physical disc 2 requests disc 1 without a save. Use the [NTSC preset](../suites/gameplay/presets/ntsc.json),
`--single-pad` and explicitly disable all four `beetle_psx_patch_scus94163_`
options (`fastio`, `fps`, `opt`, `xram`). These are reference options for
this probe only. Beetle `0e58788` maps both discs to the same patch set.
With Fast I/O enabled, `scus94163_xram_writes` changes system RAM at
`0x115bc` on frame 893. Leaving P2 connected also changes the guest's
controller poll. Neither configuration represents the stock machine.

For the separate reference comparison, use Beetle's disk interface to eject,
then select zero-based index 1 and close the tray. On the candidate send
`retroflux_psx_disc=open` and then `2` at the same boundaries. This needs
a host probe: the regular Lab suite runner does not schedule disc events.

In the watched run, the game displayed “Please insert DISC 1” at frame
5,100. We opened the tray after that frame and closed it after 5,220.
By 5,820 the opening star field was visible. Two reference runs and the
candidate matched on video, audio, AV, system RAM and save RAM through
all 5,820 frames. The offline test below reuses the reference RAM trace
and compares both adapters. Delaying eject by 100 frames as a negative
control failed the RAM check at frame 5,101.

With the private bundle installed and `PSX_CHD` and `PSX_BIOS` set:

```sh
shasum -a 256 -c suites/gameplay/probes/ff7-handoff.sha256 &&
PSX_M3U="$PWD/.retroflux/handoff/set.m3u" \
PSX_HANDOFF_RECORDING="$PWD/.retroflux/handoff/swap.rfr" \
PSX_OPEN_AFTER=5100 cargo test --release --locked -p retroflux-psx-libretro -- --ignored
```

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

## Release packaging

A version tag starts this repository's [release workflow](../.github/workflows/release.yml).
It runs the packaging scripts shared by all Retroflux cores at a pinned
revision. That revision accepts `chd|cue|bin|m3u` on macOS and Linux, and
`chd|bin` on Windows and Android. Check both the native export and generated
`.info` on each target.

[`libretro/Cargo.toml`](../libretro/Cargo.toml) lists the platforms that include
the GPU renderer: macOS and 64-bit Linux. The others draw enhanced pictures in
software and offer no renderer option.

## Audio qualification

- **Hardware fidelity.** Check key delay, ADPCM history, interpolation and alternating reverb in `src/spu/tests.rs`. A reference match alone does not measure the physical SPU or output stage. Independent hardware captures are still needed.
- **Signal integrity.** Verify that grouped synthesis matches single samples, including pending stereo pairs and fractional phase across restore. Compare the SPU-only drain separately from whole-machine CD playback.
- **Playback quality.** Capture the 44,100 Hz guest output before host conversion. Check queue depth, underruns, drops and latency separately on desktop and handheld. Level-matched listening during pause, resume and rate changes is still needed.

For an output-preserving change require identical sample counts, PCM digests
and restored output, and no new steady-state allocations. The historical
[paired calibration](https://github.com/nchapman/retroflux/blob/c3f47c0b7dec7b9ec516ce0c4f8c6b4bda75ba4e/docs/dsp.md#post-review-calibration)
measured 142,771 ns p95 per 735-pair window (not a game frame) on `spu/cd`.
Use that result as a reference, not a portable time limit. Recalibrate with
identical builds on the test host, then alternate base and candidate.
Investigate repeatable slowdowns outside the same-build noise on each
workload. Record intentional sound changes against a separate audio baseline.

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
- `mise run audit` installs `cargo-deny` and needs current RustSec data. CI
  runs it too. It checks advisories, licenses, duplicate versions and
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
card ownership, restore, reset and counters. It also checks cold-boot
repeatability with SDK conformance, including RAM, card and state.
The [export test](../libretro/src/parity.rs)
compares the two adapters and exercises cross-restore at load and around a
BIOS display mode change, then checks reset and cold reload. It also reloads
with two DualShock pads, varies each player's sticks independently and checks
cross-restore, reset and idle motor callbacks. The [serial tests](../src/frontio/tests/dualshock.rs)
cover nonzero motor commands, analog switching and negotiation, including
restores inside a poll. These tests do not exercise physical vibration or
replace the separate [two-player gameplay comparison against Beetle](../suites/gameplay/README.md#two-dualshock-compatibility).
Set `PSX_OTHER_CHD`
to the absolute path of a different supported US disc to also exercise
concurrent native sessions and rejection of a foreign title’s state by both
adapters. Set `PSX_RECORDING` to the absolute path of the matching single-pad
`.rfr` to additionally replay the whole route on both adapters. This checks
video, stereo output and AV on each step, then branches twice at frame 921
(during a CD DMA transfer on the Crash pilot), halfway through the recording
and four frames before the end. Each branch compares four steps of output,
full continuation state and card bytes with uninterrupted execution.
Neither test compares against Beetle PSX. For multi-disc replay, see
[Disc handoff](#disc-handoff).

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
percentiles and the slowest overlapping 60-frame window (one-based start).
The SDK boots the same disc and firmware again with the interpreter for an
untimed digest of video, audio, AV changes, final state and persistent memory.
This digest is not comparable with the previous PSX-specific boot digest.

```sh
mise run bench:native
mise run bench:compare -- HEAD --pairs 4 --json
```

The pinned Lab `bench-compare` command needs Python 3, Git and
tar. It executes both revisions, so choose a trusted base with a compatible
SDK and committed lockfile. It copies `bench.rs` and `examples/common/mod.rs`
into the base, builds separate release binaries and alternates trial order.
Frame counts and digests must agree. A negative median paired change means
less elapsed time. This checks repeatability, not hardware accuracy. The probe
accepts no `--workload`; use the frozen gameplay profiler below for recorded input.

## Standalone CPU benchmark

To measure interpreter throughput without a BIOS or disc:

```sh
cargo build --locked --release --example cpu_bench
./target/release/examples/cpu_bench
```

The example prints one `retroflux_test_host::bench::Report` JSON line for
`psx/cpu/integer-load-branch`. Each of the 120 `frames` is **94,208 CPU
instructions**, not a video frame. After one untimed warmup window, the
cached loop mixes integer operations, RAM loads and stores, load dependencies
and alternating branch outcomes with useful delay slots. The timed run and
a fresh replay must both match a pinned BLAKE3 digest of each window's PC,
cycle count, general registers and data word. Hashing is outside the timed
windows. As in the boot benchmark, `slowest_ns` covers 60 consecutive
frames, checking every possible start. This measures `Cpu::step` on a minimal
bus, not boot or gameplay.

## CPU recompiler

The recompiler itself is the SDK's `retroflux-recompiler`, which knows no
PlayStation code and has its own tests for each kind of processor. Ours are:

```sh
cargo test --release --locked -p retroflux-psx --lib recompiler
```

They run random PlayStation programs through the interpreter and the
recompiler. Registers, memory and device accesses must match exactly, and the
cycle count closely.

`mise run verify` sets `retroflux_psx_cpu=interpreter`, though the recompiler is
the default. The recompiler's timing differs, so its frames are not expected
to match the frozen ones. `mise run pgo:record` replays the suites in both modes, so
release builds are fast in either. That writes the shared profile, which ARM64
uses. x86-64 and 32-bit ARM have [their own](https://github.com/nchapman/retroflux-sdk/blob/dac36eb1984e3bc59bbdd3cd0f0f2e92914b0a3b/docs/pgo.md#how-it-works),
recorded in an emulator. Record all three again when one is out of date: a
release stops if less than 90% of a profile matches the source. CI only reports
the match on x86-64 Linux, so read its `pgo:check` step before tagging.

### How accurate is accurate enough

The interpreter is our exact mode: it has to match Beetle on every frame of
every acceptance case. That shows that we match Beetle, not a real console.

The recompiler does not have to match frame for frame. It should be **no worse
than an interpreter with a tiny timing error**:

1. Routes that none of the four small timing errors upset have to pass
   `verify:drift`, or have an explained exception in
   [drift.json](../suites/gameplay/drift.json).
2. Over all routes, about as many pass as with a 1% error in CPU cost, and no
   more get stuck. The task does not check this. Compare the scores that
   `tools/drift.py --full --output` writes.
3. Players see no crash, hang, broken picture or bad sound that the interpreter
   does not have too. This matters most and is tested least: `verify:drift`
   ignores sound, and a stuck replay may only be a press at the wrong moment.

On December 31, 2026 (`382221d`), it met the first two:

| Run | Routes that pass, of 60 | Stuck | Pictures exact |
| --- | --- | --- | --- |
| Recompiler | 40 | 4 | 88.2% |
| Interpreter, CPU cost 99% | 34 | 4 | 84.7% |
| Interpreter, CPU cost 101% | 33 | 3 | 78.4% |
| Interpreter, drawing cost 95% | 42 | 1 | 89.1% |
| Interpreter, drawing cost 105% | 40 | 0 | 88.6% |

No timing error upsets 28 of the routes, and the recompiler passes all of those
but Devil Dice. There, a 1% error that starts midway drifts just as far.

The four stuck routes are Tekken 3, Twisted Metal, Twisted Metal 2 and WWF
WrestleMania. These games choose opponents by timing: small timing errors give
the interpreter other opponents too. The recorded presses then belong to another
fight, and the replay never gets to the recorded end. On the recompiler, Tekken 3
has the same opponent, but the fight goes another way. Pictures every 150 or 300
frames show all four playing on with nothing visibly broken. We did not listen
to the sound or play them by hand.

#### When to fix a difference

Keep looking for bugs, but weigh what a fix gains against what it adds. **Fix**
a difference if we can name its cause and one of these holds:

- A player would notice.
- It breaks a route that no timing error upsets.
- The fix is small and makes the code simpler or more correct.

**Leave** it if one of these holds, unless a player would notice:

- A tiny timing error upsets the interpreter just as much.
- The fix needs a special case, another mode or a tuned constant.
- It makes the recompiler measurably slower.
- We know which subsystem it comes from, but still cannot name a cause.

Nothing here allows special cases for a game. The known drifts are a baseline,
not a list of things to do.

Two examples. Sound transfers ended a block early: a clear cause and about ten
lines, which fixed three games at no measurable cost, so we fixed it. Exact
timing for all devices took drifting routes from 21 to only 18, and each frame
took 1.5 to 2.5 times as long, so we did not.

### Checking fast mode against the interpreter

Use `suite fast-mode` from the pinned Lab. With the frozen NTSC bundle
installed and `PSX_BIOS` pointing to the matching firmware, build two
exports from the same revision. Keep **timing-controls** out of player and
benchmark builds. It is only for the exact side of this experiment.

```sh
cargo build --locked --release -p retroflux-psx-libretro
cargo build --locked --release -p retroflux-psx-libretro \
  --features timing-controls --target-dir target/controls
lib=libretroflux_psx_libretro.dylib  # .so on Linux
mise run lab -- suite fast-mode .retroflux/gameplay/ntsc/lock.json \
  --firmware "scph5501.bin=$PSX_BIOS" \
  --exact "target/controls/release/$lib" \
  --exact-option retroflux_psx_cpu=interpreter \
  --control retroflux_psx_issue_cost=95 \
  --control retroflux_psx_issue_cost=105 \
  --control retroflux_psx_draw_cost=70 \
  --control retroflux_psx_draw_cost=130 \
  --candidate "target/release/$lib" \
  --candidate-option retroflux_psx_cpu=recompiler \
  --window 600 --slip 4 --json
```

First substitute `interpreter` on the candidate and add `--case rtype
--from-frame 1` to check exact replay of one window. Each `--control` is a
**separate** interpreter run from the same exact state and card, not a
stack of overrides. Both startup options default to 100 (percent of cost,
not frequency) and reject nudges without an explicit interpreter. They
carry fractional ticks within a run; reset and restore retain the options
but clear fractions. Don't use a nudged run as a source of checkpoints.

- **Issue** scales the non-overlapped CPU tick, including halted fetches,
  not memory waits, device clocks or the whole instruction. Poll-loop
  folding is disabled for this nudge because successive turns need not
  take equal time.
- **Draw** scales newly issued GP0 work, including setup, fills, copies and
  palette loads, not existing debt, scanout or pixel values. Debt saturates
  at the normal snapshot limit. `70` tests 30% cheaper drawing.

A window outside controls warrants inspection, not a verdict. Use the
reported replay command. For host work add `--baseline PATH` with a trusted,
state-compatible previous player build, same compiler/profile and CPU mode.
Compare repeated candidate and baseline timings on the same host. Confirm
that generated code is available; unsupported hosts can fall back to the
interpreter. Never attribute the whole speed difference to one shortcut.

#### Limits

The interpreter is the accurate mode and has to match Beetle on every frame.
The recompiler only has to stay [close enough](#how-accurate-is-accurate-enough)
to the interpreter:

- What it may do differently is listed at the top of
  [recompiler.rs](../src/cpu/recompiler.rs). Any other difference is a bug.
- A window may be outside the controls by at most 0.001.
- Windows that are further out are listed in
  [fast-timing.json](../suites/gameplay/fast-timing.json), each with a limit of
  its own. Those limits are just above what we measured, so they catch
  regressions. They do not say that the difference is right. Most of these
  windows are **not explained** yet.

`mise run verify:fast` builds both exports and checks all 200 windows, which
takes about seven minutes on an M-series Mac. It exits 1 if a window is over its
limit and 2 if one could not run. While working on one game, run
`tools/fast_timing.py --case NAME` on exports that are already built. Raise a
limit or add a window only once you know why it moved, or if an interpreter with
a small timing error ends up as far outside. Say which in the file.

Being outside does not prove that the timing is wrong. Some games turn a few
cycles into another choice. Twisted Metal 2 (6601) and Tekken 3 (2401) do: move
the recorded buttons by a few frames, and the interpreter too leaves the
screen at once or loads another sector. The controls keep the buttons where
they are, so they do not show that.

Four windows that are inside show what the shortcuts do. We compared every
device write over 300 frames, except bank selects of the drive:

| Window | Writes | Largest shift in cycles | From |
| --- | --- | --- | --- |
| Wipeout 1500 | Same order | 110 | CPU stops for a transfer in one go, late interrupts |
| Wipeout 4500 | Same order | 237 | The same |
| Driller 2100 | Order parts after 129 frames | 9,236 before that | The estimate of drawing time, 6% over for one list |
| RayCrisis 4500 | Order parts after 65 frames | 6,580 before that | Sound transfers that ended a block early (about 770, fixed since), then transfers that run ahead |

These are deliberate: they are on the list in `recompiler.rs`, and neither the
picture nor the sound leaves the controls.

#### Shortcut accounting

The [recompiler inventory](../src/cpu/recompiler.rs) also lists
non-timing risks (stale instruction or texture cache contents, overlapping
VRAM and DMA races). These are not excused by timing controls. No isolated
speedup is established here; measure one change per build as above.
The following are test limits, **not** worst-case bounds for games:

- Generated blocks skip per-instruction dispatch and approximate load
  overlap and cache waits. `random_programs_take_as_long` checks 300 short
  programs per fetch mode: zero error uncached, at most 16 cycles cached,
  over 220 exact per mode on a supported JIT host.
- Loose GPU issue avoids waiting on each command and estimates raster and
  texture work from size. `loose_drawing_takes_about_as_long_over_many_random_shapes`
  requires less than 1/6 aggregate error per opcode/depth across 400 shapes;
  individual errors may be larger. A separate randomized clipped-sprite
  check isolates fixed charges from pixel work: 2 command + 16 setup +
  16 or 256 ticks per new palette, zero extra on reuse, in both engines.
- Batched device service can let transfers lead by 4096 clocks, and IRQs
  lag by the rest of a block. There is no general bound on the resulting
  game divergence or a randomized cost proof for the entire scheduler.

ROM-free checks:

```sh
cargo test --locked --lib --features timing-controls system::timing
cargo test --locked --lib -- random_programs_take_as_long loose_drawing loose_palette
```

### Checking whole games on the recompiler

`verify:fast` restarts from an exact state every 600 frames, so it cannot show
where a game ends up. Replaying a whole recording on the recompiler does not
show it either: once loading takes a frame more, every later press is early.
`mise run verify:drift` handles that. [align.rs](../examples/aligned/align.rs)
compares each picture with those of the interpreter to find out how far the
game is, and gives each press when the game is where it was recorded. It knows
nothing about the PlayStation, so other cores can use it too.

A run **passes** if all of these hold:

- At most 1% of its pictures are off, by the mean color or in the worst of 48
  areas. The mean alone misses a fighter who stands elsewhere.
- It is never more than 7 frames ahead or behind.
- It gets to the end, and no press had to be repeated or given up.

We chose these limits after seeing the first results. They sort routes and are
not a measure of accuracy. Sound is not compared.

To save time, the task replays each route on the interpreter and the recompiler
only. A route that newly drifts runs again on the interpreter: without changes
(which has to match itself on every frame), with four small timing errors, and
without any presses. `--full` does that for every route. Use it after adding
routes, as only it finds those that pass without their presses. That gives four
groups:

| Group | Meaning |
| --- | --- |
| Clean | The recompiler passes. |
| Suspect | The recompiler drifts, and no timing error makes the interpreter drift. Look here first. |
| Fragile | A timing error makes the interpreter drift too. The recompiler may still have a bug, but this route cannot tell. |
| No evidence | No timing error changes a picture, or the route passes without its presses. |

The 60 routes, all but those for fast loading, take about four minutes on a 16-core M-series Mac. It prints each route as
it finishes, and exits 1 if one drifts that
[drift.json](../suites/gameplay/drift.json) does not list, or 2 if one could
not run. Being listed does not make a drift right, and a listed route can get
worse without failing. For one game, use the player that the task built:

```sh
python3 -B tools/drift.py --player target/controls/release/examples/aligned \
  --route ntsc/devildice --full --logs .retroflux/drift
```

The logs have a line for each frame: the reference frame that it belongs to,
how different the two are and which buttons are held.

To find where a drift begins, add `--takeover 700,1100,1140`. The recompiler and
each timing error then start from the interpreter's state after each of those
frames. If the recompiler drifts from one frame and not from a later one, what
it does differently lies between them. Compare RAM there next. Timing errors
that start midway can also upset a route that they leave alone from power-on, so
try a few frames before you trust that a suspect is one.

This is how we found that sound transfers ended a block too early. A game that
starts the next transfer as one ends loaded faster, and Metal Slug X drifted.

This does not replace `verify`, which holds the interpreter to Beetle on every
frame.

### Checking that games go on exactly after loading a state

Rewinding, run-ahead and netplay load a state many times a minute, and each time
the game has to go on as if nothing had happened. `mise run verify:rollback`
checks that on all 64 acceptance routes, in both CPU modes. Each route plays on
two machines. Every 60 frames, one of them plays 8 frames with other buttons,
loads the state of the other and plays those frames again as recorded. From then
on, every picture and all sound have to be equal. So do the states and memory
cards, after each of the 8 frames and just before the next load.

The exit status is 1 if a route differs, or 2 if one could not run. For one game,
use the player that the task built:

```sh
python3 -B tools/rollback.py --player target/controls/release/examples/aligned \
  --route ntsc/einhander
```

If only the recompiler differs, look for something that a state does not hold but
that changes how long things take. What has been compiled must never do that.
Both bugs that this check first found were of that kind: the GPU forgot which
palette it had, and blocks took a cycle less if they ran on without a stop.

It does not show that two different computers agree, as netplay needs.

## Checking CPU code generation

Run `cargo rustc --offline --locked --release --lib -- --emit=asm` and inspect
`System::execute` in the resulting assembly under `target/release/deps`.
Check the actual dispatch loop, not just the presence of standalone helper
symbols elsewhere in the library.

On ARM64 with the CPU toolkit pinned at `ae7e1ff`, the primary and SPECIAL
selectors compiled to jump tables. The loop had no calls to the shared
`Word` operations or the [integer ALU](../src/cpu/toolkit/alu.rs). Signed
overflow used processor flags (`adds`/`subs`, then `cset vs`). The calls that
showed up in sampling and assembly were local instruction issue and delayed
writeback. Inlining those two helpers removed the calls and improved all
four measured replay windows. This is evidence for keeping the shared
decoder and arithmetic API, not a guarantee for other compilers or targets.
Keep PSX-specific load overlap and polling proofs in the port.

In a later ARM64 build, even non-trapping writes called `checked_result`
with a constant false overflow flag. Keeping their writeback inline while
sharing dependency handling removed those calls. Trapping operations can
still call the checked helper. The overlap selector now compiles to a
five-bit mask and byte load instead of a bounds branch. Together with
leaving an empty load slot untouched, this improved six alternating
120-frame windows by about 3–6% against `ed96bcc` (four runs per build,
matching end-state digests). These are iteration results, not full-route
comparisons against Beetle.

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

For a work breakdown, repeat with
`cargo run --locked --release --features profile --example window`. The
example prints counters to stderr for the same 120 frames, excluding the
prefix and checkpoint restore. Check that the digest still matches. Use
only **uninstrumented** builds for timing: alternate baseline and candidate
order, take medians, and keep the checkpoint and inputs fixed.

- Divide `gpu.short_texture_spans` by `gpu.texture_spans` to measure how
  often clipped textured rows have fewer than eight pixels. The five
  `dist.gpu.texture.*` counts partition samples, not spans: short rows,
  long rows kept scalar by the feedback guard, scalar tails, aligned
  horizontal batches and other (gather) batches. `gpu.raw_samples` overlaps
  these categories and includes transparent texels.
- Compare `spu.released_steps` and `spu.interpolations` with
  `spu.voice_steps`. Released steps still run decoder checks and advance
  pitch; frozen voices are excluded from all three counts. Noise samples
  bypass interpolation. Use both released-heavy and interpolation-heavy
  windows when evaluating mixer changes.

### Targeted release measurements

Use one-based positions in the frozen NTSC manifest, not playback order.
These are median frames/s for six runs per binary, reversing binary order
on alternate runs. Each row uses one checkpoint and requires identical
final machine-plus-card digests. The columns show successive changes from
the profiling baseline (`91bb794`) through the reverb and packed texture
line changes. Small differences can be noise; these are not full-route
comparisons to Beetle.

| Position | PSX_SKIP | Baseline | Reverb | Reverb + packed lines |
| ---: | ---: | ---: | ---: | ---: |
| 4 | 240 | 1542.6 | 1540.9 | 1547.4 |
| 4 | 2040 | 770.1 | 778.3 | 786.0 |
| 4 | 3480 | 430.7 | 431.9 | 433.2 |
| 7 | 2040 | 982.1 | 992.8 | 985.1 |
| 7 | 2520 | 737.5 | 739.7 | 737.7 |
| 7 | 3480 | 591.9 | 593.2 | 595.1 |
| 17 | 1200 | 1126.8 | 1133.4 | 1131.8 |
| 17 | 3000 | 975.6 | 976.7 | 989.1 |
| 19 | 2640 | 563.1 | 565.4 | 568.1 |
| 19 | 5520 | 618.1 | 622.7 | 622.4 |

### Polling and synchronization

For the passive status read and polling changes, compare against `be63a2e`
with the same six-run protocol. The separate instrumented runs repeated
twice with matching counters and digests. Executed plus folded instruction
counts agreed across builds.

| Position | PSX_SKIP | Synchronizations before → after | Frames/s before → after |
| ---: | ---: | ---: | ---: |
| 4 | 240 | 45,766 → 26,408 | 1551.2 → 1655.4 |
| 7 | 2520 | 503,725 → 169,478 | 744.8 → 834.9 |
| 17 | 1200 | 62,361 → 48,886 | 1134.5 → 1141.8 |
| 19 | 2640 | 121,290 → 54,522 | 573.0 → 581.8 |

The first window also increased folded instructions from 17,739,276 to
19,177,298. Check the actual read count without profiling using
`cargo test --locked --lib status_poll`.

The scheduler considers polling turns in cached code and immutable
firmware with repeatable pipeline state. Unlike Beetle PSX `0e58788ab10521f18a96c5b0a956589044a7c6c1`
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

## Checking enhanced pictures

`mise run check` covers the software renderer. `mise run test:hardware`
compares it with the GPU one on this machine, and needs a Vulkan driver. On
macOS that is MoltenVK (`brew install molten-vk`). On Linux, also run
`mise run test:gles`, since the two hand the same work to the GPU in their own
ways. Tests and tools run the GPU renderer on the SDK's `OffscreenVideo`, which
stands in for a frontend and copies pictures back to compare them. An export
never does.

A GPU may round a color, texel or edge the other way, so these tests limit how
many pixels differ and by how much. Do not raise a limit to pass on one GPU
before you know which draw differs and why. Small GPUs can also give up on a
draw that takes too long, which leaves it unfinished; the kernel log says so.

`mise run bench:hardware` times typical frames without a game, in software and
on the GPU, and prints what the driver offers. `PSX_GPU=gles` selects OpenGL ES
for that and for the replays below. The number of milliseconds is what
enhancement adds to the console alone, without the time to show the picture.

The comparisons above cannot see a missing barrier or a wrong image layout, which one
driver forgives and another does not. After changing `vulkan.rs` or `scene.rs`,
also run `mise run test:validation`. It needs the Khronos validation layer, for
which `VK_LAYER_PATH` may have to name the directory, can take an hour
and fails on any message. Arguments select tests by name.

To replay every frozen route beside the stock machine, and fail if RAM, audio,
saves or states differ:

```sh
python3 -B tools/enhanced_run.py --exact \
  --options retroflux_psx_internal_resolution=2x,retroflux_psx_deinterlacing=disabled
```

Without geometry correction or deinterlacing, `--exact` also finds each stock pixel in the
enhanced picture. To count the pixels in which the two renderers differ:

```sh
scaled=retroflux_psx_internal_resolution=2x,retroflux_psx_geometry_correction=textures
python3 -B tools/enhanced_run.py --features hardware \
  --against "$scaled,retroflux_psx_renderer=software" --options "$scaled"
```

These replays fail without a GPU. `mise run profile -- --options KEY=VALUE`
times a window with enhancements. With `--features hardware` it times the GPU
and fails without one, unless the options choose the software renderer. Each GPU time
includes waiting for it and copying the picture back, which play avoids. Rates
on one machine say little about another, so test handheld performance on the
device.

Neither covers the frontend's side. After changing what the core shares with
it, play a game in RetroArch at 2× and 8×.

## Profiling frozen gameplay

Use Python 3.11+ and the same trusted local configuration as `doctor`.
Choose a fresh private directory for every capture.
Start with one case, then omit `--case` for a suite map. The profiler supports
`ntsc` and `ntsc-wipeout`, not `shared-psx`. A full map replays every route multiple times.

```sh
mise run profile -- --suite ntsc --case "$CASE" --trials 1 --output target/profiles/map
mise run profile -- --case "$CASE" --first 1501 --frames 120 --sample --repeat 2 --output target/profiles/zoom
mise run profile:compare -- --base HEAD --case "$CASE" --first 1501 --frames 120 --trials 2
mise run lab -- profile opportunities --input target/profiles/map/capture.json
```

Open `index.html` locally. Select a slow interval and compare counters
against typical frames. Use repeated `--input` arguments for distinct cases
from one build. Shared signals require multiple cases; time-weighted exposure
is time in affected routes, **not** a prediction of savings. Sample counts
estimate host cost, including inlined work attributed to its caller. The
paired libretro benchmark above, not the native profiler, measures the gap
to Beetle.

- The [PSX adapter](../tools/firmware_routes.py) and enhanced replays use
  `suite workload --v2 --reject-shutdown --json` with an explicit trusted
  `--local` file. Lab verifies the selected inputs and rejects even a final
  reference shutdown. Only pipe this private export to trusted local tools.
  The [native harness](../examples/profile.rs) uses test-host to recheck the
  single-pad recording, frame count, checksum, CHD and pinned firmware before
  playback. The core requires the stock US BIOS. Keep files stable throughout
  replay. Do not share workloads, captures, reports or sample files.
- Timing measures release SDK steps with counting sinks. Input preparation,
  pre-roll and verification are outside the timer. Every timing and counter
  pass also replays the **whole** recording, hashing video, audio, AV events,
  final machine state, RAM and card. Paired trials alternate order and require
  matching digests. Only compare trusted revisions with compatible state,
  SDK, dependencies and lockfile. Lab builds the current harness against
  both revisions. Bases predating test-host's `read_checked`, `load_checked`
  or `profile` worker API cannot build it. Use the checkpoint probe for rapid iteration.
- Instrumentation uses a separate `profile` build. [Counters](../src/profile.rs)
  are thread-local and drained per frame. `cpu.instructions` counts real
  dispatches including probe steps; `cpu.folded_instructions` counts skipped
  work separately. Individual cases include hexadecimal primary opcode,
  SPECIAL function and REGIMM rt buckets, with literal NOP separate.
  Opcode buckets unused throughout the selected window are omitted.
  RAM transactions include cache fills and DMA. DMA payload words exclude
  list headers. Scheduled batch budgets differ from cycles actually consumed.
- GPU submissions include rejected primitives; raster candidates precede
  transparency and mask checks. Compare them with writes, blends, texture
  fetches and scanout conversions. SPU voice steps exclude frozen voices;
  media sector reads include hits, hunk decodes only successful fills.
- Sampling requires macOS `sample` or Linux `perf` and permission to attach.
  A third optimized build retains symbols. Only stacks under `profile_window`
  count. Each repeat includes fresh pre-roll; zooming an existing report does
  not rescope samples. Recapture the shorter interval instead.

For boot-only JSON lines with `PSX_CHD` and `PSX_BIOS`, run
`cargo run --release --locked --example boot_profile --features profile`.
Leave `profile` off for normal exports.

The firmware adapter and tests retain code adapted from retroflux-snes 4a19639
(GPL-2.0-only, see [LICENSE-profile-tools](../LICENSE-profile-tools)).
Benchmark comparison, capture and stack sampling run in the pinned Lab.
