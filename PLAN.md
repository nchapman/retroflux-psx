# PSX port plan

**Target:** match one pinned software build of
[libretro/beetle-psx-libretro](https://github.com/libretro/beetle-psx-libretro)
as a black box. Use its observable behavior, not its implementation source,
as the oracle. This is route parity, not a claim about hardware accuracy.
The starter is still synthetic; no build, assets or routes are verified.

## One acceptance mode

- NTSC-U (US), one real US BIOS, full boot from power-on every time. No
  firmware substitution, fast boot, save states or existing saves at start.
- Interpreter, stock clocks and disc speed, native 1× software rendering.
  No enhancements, overclocking, frame skipping or accelerated loading.
- One digital controller on port 1, one clean memory card in slot 1, second
  port and card absent. One disc per game. Defer analog, multitap, disc swaps,
  other regions and enhanced modes.
- Target **20 distinct games** with at least one reviewed gameplay event each.
  **Crash Bandicoot** is the pilot candidate, not confirmed coverage. Aim for
  player-controlled movement and a jump in the first level, not title screens.

## Identity gate — prove before scaling

Use only trusted builds and authorized local assets. Keep binaries, firmware,
disc files, saves, recordings, locks and machine-local configuration private.
Commit portable plans and checksum pins only after review.

1. Record reference revision, platform, build flags, binary SHA-256, license
   and notices, Lab revision, effective options (including defaults), input
   mapping and boot settings. Confirm the selected mode actually takes effect.
2. Pin BIOS filename, size and BLAKE3 in the Lab plan. Stage only that image
   per worker. Reject missing or changed bytes; verify actual full BIOS boot
   separately. A staged file alone does not demonstrate use.
3. Bind each disc revision to the exact bytes loaded. Pin the whole image or
   the descriptor **and every referenced track**, including audio, sizes,
   order and layout. Prove a changed or missing track blocks replay even with
   an unchanged descriptor. If Lab cannot bind all inputs, stop or select a
   supported self-contained image and re-review it before recording.
4. Establish the card format, size and initial byte digest at a defined
   boundary. Confirm fresh isolated workers reproduce it, both see one card,
   and a write cannot leak into another run. Detect a dirty or substituted
   card. Empty save directories alone do not prove identical initialization.

## Freeze and compare

Follow [gameplay verification](suites/gameplay/README.md). Generate one fresh
trial with the approved model player and endpoint; stop if unavailable. Watch
and inspect it, label the actual event and frame, then freeze. Require exact
reference self-replay, detection of a deliberate mismatch on a disposable
fixture, and independent offline reproduction from the same lock without a
player or prior saves **before device work or batch generation**.

Compare from load (frame 0) through the final step, including boot and
shutdown behavior. Require exact video pixels and dimensions, stereo sample
counts and values per step, AV geometry, frame rate, sample rate and changes
(`video,audio,av`). Probe `system`, `vram` and `save` at load and per step;
pin every deterministic, layout-compatible region for exact byte comparison.
Document unavailable or incomparable observations; required gaps are blocked,
not passes. Never drop a failing channel or repin to hide drift.

During hardware implementation, test repeated branching at cold power-on
and mid-game. Try distinct inputs, restoring the same checkpoint after each
branch, including the full memory card context. Require the chosen continuation
to match an uninterrupted run exactly on every frame: video bytes, stereo
samples, AV mode and changes, and subsequent machine and storage state.

Run [the roadmap](ROADMAP.md) gates separately for lifecycle and integration.
Report revisions, mode, lock digest, event frames and matched/differing/blocked
counts separately for self-replay and candidate parity. Include the last match,
first differing step, channel and values, case ID and replay command. Missing
coverage blocks completion; a fast subset never substitutes for all 20 games.
