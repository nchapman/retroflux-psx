# Porting Sony PlayStation (PSX)

**Emulator ports are NOT clean-room reimplementations.** Read the pinned
upstream emulator source and use it to port behavior into idiomatic Rust.
The frontend research policy does not apply to emulator cores. Record the
revision, license and attribution; respect file-specific terms and notices.
Do not copy reference code, except for Beetle's game patches: see
[patches](patches/README.md).

Start implementing a working power-on path early. Use targeted probes and
frozen replay to check the implementation, not as a prerequisite to understanding
every device. Reuse existing pilots; don't wait for a full recording campaign.

Read [PLAN.md](PLAN.md) for scope and [ROADMAP.md](ROADMAP.md) for the next
milestone. Keep one Rust machine behind the native SDK and libretro export.
The starter bar and tone test the wiring, not the target hardware.

## Start with Retroflux Lab

- Run `mise run check` for ROM-free checks and `mise run lab -- suite list` to
  find existing suites. Reuse frozen inputs; replay needs no AI or saves.
- If there’s no baseline, follow [gameplay verification](suites/gameplay/README.md).
  Pin one trusted reference build and mode. Record with the
  approved AI playtester, [using these settings](suites/gameplay/README.md#record-with-openrouter).
  If unavailable, stop. Don’t substitute scripts or the offline default.
- Inspect and watch one pilot before batching. Label a gameplay event and
  frame, freeze it and confirm the reference matches itself offline.

## Port one behavior at a time

Build the candidate at the path in `retroflux.local.toml` before comparing.
With trusted local paths and a frozen suite, run:

```sh
mise run build:export
mise run doctor
mise run lab -- --local retroflux.local.toml suite run --suite shared-psx --case crash-bandicoot
```

Always specify both IDs: `shared-psx` can repeat case IDs from `ntsc`. Start at power-on. Find the first
difference, add a failing test, fix the machine behavior and replay. Never
special-case a game, weaken comparisons or change pins to make a test pass.

The interpreter must match Beetle exactly. The recompiler only has to be as good
as an interpreter with a tiny timing error. Before chasing a recompiler drift,
read [when to fix a difference](docs/quality.md#when-to-fix-a-difference): fix
what has a clear cause and is worth it, and don't add complexity for the rest.

## Which checks to run

The replay checks are slow. Don't run all of them for every change:

| When | Run |
| --- | --- |
| While working | `mise run check` and the one or two cases affected |
| Before committing emulator changes | also `mise run verify` |
| Before committing recompiler or timing changes | also `mise run verify:fast` and `mise run verify:drift` |
| Before committing recompiler or save state changes | also `mise run verify:rollback` |
| Docs, tools and options that leave emulation alone | `mise run check` only |

Run them once, on the final code. Replay cases in parallel (`--jobs 8`): Lab
runs one at a time by default. Don't time anything while they run.

## Done for the declared scope

- `mise run check` passes. Check native/export parity and required reset,
  state and save behavior separately.
- For emulator changes, `mise run verify` matches **every** frozen
  acceptance case on every agreed channel through the final frame. A fast
  subset or reference self-match is not candidate parity.
- Report revision, lock digest and matched/differing/blocked counts. Give the
  first mismatch and replay command for failures. Missing coverage is blocked.

Keep ROMs, saves, recordings, binaries, private paths, endpoints and
credentials out of Git.
