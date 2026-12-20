# PSX implementation and verification milestones

## L0 — starter (current)

The moving bar and tone exercise SDK and libretro wiring only. Run
`mise run check` and `mise run lab -- suite list` to establish the baseline.
No device, gameplay or parity milestone has passed.

## L1 — reproducible pilot (next)

Complete the [mode and identity gate](PLAN.md) for the Crash Bandicoot
candidate. Probe BIOS boot, actual disc data, controller input, clean card
and exposed memory on fresh reference instances. Resolve blockers before
scaling. Follow the [suite guide](suites/gameplay/README.md) for one reviewed
route. Hand off the lock digest, case ID, event frame, self-match, negative
control and independent offline replay. Do not start device work without it.

## L2 — diagnostic checkpoints

Keep one deterministic Rust machine behind the native SDK and thin libretro
export. Replace the fixture and benchmark together. Use small synthetic tests
for mechanisms and frozen reference observations for observable behavior.

1. **Step boundary:** define the scheduler's integer time unit, input latch,
   bus and interrupt ordering, presentation cutoff, overshoot, repeat frames
   and fractional audio phase. Test a deadline-crossing instruction and split
   versus uninterrupted execution. Exercise input → RAM → video and stereo
   output on both adapters, then unload and start fresh.
2. **Reset vector to BIOS display:** bring up the R3000A interpreter, delayed
   loads and branches, exceptions, bus aliases, RAM, scratchpad and BIOS.
   Add timers, IRQs, DMA and GPU commands/scanout as boot needs them. Compare
   initial memory, first presentation, display changes and interrupt timing.
3. **Boot to disc execution:** test CD command/status ordering, seek and
   sector delivery, DMA and error paths. Follow full BIOS boot to executable
   handoff. Check SPU timing, first non-silent samples and audio drain counts
   from boot; include CD audio and MDEC where the route exercises them.
4. **First playable event:** exercise GTE transforms, textured primitives,
   depth ordering by command submission, pad polling and serial card traffic.
   Replay through the reviewed event and final frame on every pinned channel.

At each divergence, replay from power-on and trace candidate events around
only the first bad boundary. Reduce to a failing test, fix one cause, rerun
the unchanged case. Never special-case a title. With trusted local mappings
and a configured suite, substitute the actual suite and case IDs:

```sh
mise run doctor:public
mise run build:export
mise run doctor
mise run lab -- --local retroflux.local.toml suite run --suite NAME --case ID
```

## L3 — lifecycle and persistence

- Compare reset after a matching prefix with the reference. Test fresh load,
  unload/reload and isolation between titles and instances.
- Check native/export parity and cross-restore in both directions within this
  core. Checkpoint during pending DMA or audio work; compare resumed output,
  timing and memory with uninterrupted execution. Reject corrupt, truncated
  and wrong-content states without mutation. Never compare opaque state
  formats between emulators.
- Exercise a real card write. Verify reset and state-only restore preserve
  current host-owned card bytes, full-context replay reproduces the checkpoint,
  and save transfer plus disk reload in a fresh process retain the write.
  Record exercised counts; skipped probes are not passes.

## L4 — 20-game acceptance

Review additional routes for distinct coverage (2D, 3D, video, streaming
sound, loading and saving). Repeat identity and freeze checks per game. Keep
fast cases in the same baseline. Require `mise run check`, integration and
lifecycle gates, self-replay of each build and `mise run verify` across every
frozen acceptance case. Report gaps and first differences as in [PLAN.md](PLAN.md);
measure release performance separately, only after parity.
