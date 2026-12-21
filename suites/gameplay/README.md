# Gameplay verification

Start with one mode and a single route. Use an approved player and a trusted
reference binary. Capture an observable event from power-on, watch the replay,
then inspect and freeze it. A reference self-match proves reproducibility,
not parity with this emulator.

- `presets/`: source plans for new trials, never generation over approved files.
- `acceptance/`: portable plans and SHA-256 pin manifests for release gates.
- `compatibility/`: broader frozen comparisons, including known differences.
- `diagnostics/`: live observations with explicit blockers, not parity claims.

## Required Lab and reference

The project launcher builds [Lab `659bffd`](https://github.com/nchapman/retroflux/commit/659bffdfd91c15d1c83331dccd193cabdfdc173e)
with multiplayer analog recording, rumble comparison and support for Beetle's
controller list. Every **stock acceptance** case connects a digital P1 and
disconnects P2. Keep `single_pad` enabled for those suites.

The macOS ARM64 reference is **Beetle PSX**, not PSX HW, from the
[official nightly directory](https://buildbot.libretro.com/nightly/apple/osx/arm64/latest/).
It reports version 0.9.44.1 [0e58788](https://github.com/libretro/beetle-psx-libretro/tree/0e58788ab10521f18a96c5b0a956589044a7c6c1).
The directory is mutable; verify the extracted library against `retroflux.toml`.
Build flags are not independently known. Retain upstream licensing and notices;
no core, BIOS or game data is distributed with this project.

## Frozen coverage

Both NTSC-U suites are required: `ntsc` (19 games) and `ntsc-wipeout`
(1 game). Together they cover 20 distinct games, 21 observed milestones
and 114,720 frames. Both use the same 59 stock reference options and check
`video,audio,av,system,save` from load. A reference self-match is not
candidate parity. Follow [verification](#verify) for the full gate.

Beetle exposes seven Wipeout patch switches only when that disc is loaded.
Lab applies options suite-wide and rejects unknown keys, so `ntsc-wipeout`
disables all seven in its own plan. Its recording preserves the original
5,400 inputs and adds 1,440 model-played frames to account for stock loading
time. At frame 5,700 the racer approaches the FEISAR banner on lap one.
For future titles, check resolved per-game options before recording: native
CD speed alone does not turn off Fast I/O.

## Two-DualShock compatibility

The frozen [`dualshock` suite](compatibility/dualshock.json) is separate from
acceptance. Its `r4` case matched Beetle for 6,753 frames from full BIOS boot
through R4: Ridge Racer Type 4's Helter Skelter VS Battle. Both players held
Cross and steered with different left-stick values. At frame 6,273 both cars
are moving in split screen. At 6,333 they face opposite walls.

The comparison includes raw motor commands, not physical vibration. At frame
6,240 both controllers reported weak/strong levels of `65535/46260`. At 6,435
P1 reported `65535/0` and P2 `0/38550`. The candidate also passed 120-frame
full-context replays from both checkpoints. Neither window changed save RAM.

With the [private bundle](#verify) and a fresh export, replay offline:

```sh
shasum -a 256 -c suites/gameplay/compatibility/dualshock.sha256
mise run lab -- --local retroflux.local.toml doctor --suite dualshock
mise run lab -- --local retroflux.local.toml suite run --suite dualshock
```

### Recording another pilot

Use the [two-controller workflow](https://github.com/nchapman/retroflux/blob/659bffdfd91c15d1c83331dccd193cabdfdc173e/docs/playtest.md#two-controllers)
with the same BIOS and all `reference_options` from `presets/ntsc.json`.
Use `--player model` with an approved endpoint and `--preview replay` if a
checkpoint diverges. Pass `--reference-controller 1=517 --reference-controller
2=517 --rumble` instead of `--single-pad`, including when extending a prefix.
Check that Beetle reports DualShock on both ports. Offer simultaneous choices
such as `p1:b+p1:lx=-18000+p2:b+p2:lx=21000` and inspect both players in the
resulting recording.

For offline `diff --replay-input`, the recording supplies controller IDs;
do not pass controller flags again. Select the candidate's devices with
`--candidate-option retroflux_psx_pad1=dualshock --candidate-option
retroflux_psx_pad2=dualshock`. Compare `video,audio,av,system,save,rumble`.
A suite plan needs `"reference_controllers": ["1=517", "2=517"]`, no
`single_pad`, and the same six channels. Verify nonzero motor output separately:
matching two silent devices does not demonstrate vibration.

## Reviewed pilot

Crash Bandicoot (US) starts at full BIOS boot, reaches the island map and
enters N. Sanity Beach. At frame 4,200 Crash is airborne beyond the first
crates; at 4,680 he is back at the crates after losing a life. The 4,920-frame
reference self-replay matched video, audio, AV metadata, system RAM and save
RAM. The reference did not expose VRAM at load. This is not candidate parity.

Use the firmware pin and reference options in the plan: US BIOS, software
1× rendering, stock clocks and CD speed, interpreter, no PGXP, no multitaps
and no second card. Use an empty save directory; do not inject an existing
card. The pilot does not prove card writes survive a restart.

## Disc path checks for future recordings

Pilot: **Crash Bandicoot (US)**, from full BIOS boot to movement
and a jump under player control in the opening level. The intro, title
screen and attract mode do not count. Target 20 distinct US single-disc
games; include later cases with streamed audio, movies and card writes.

1. Prefer a self-contained CHD with no parent. Check the reference build
   actually accepts it. Reject playlists and multi-disc sets. A CUE digest
   alone does not identify BIN track data; do not substitute it.
2. Prove a disc larger than 256 MiB can reach both the native candidate
   and its export. At SDK `b7f3b5d`, the export requests in-memory content
   and the Retroflux loader caps that path at 256 MiB. A full-path reference
   load alone cannot validate the candidate. Use a synthetic large file to
   test bounded reads, content identity, truncation and reopen after reset.
3. Pin the exact US BIOS filename, length and digest in the suite. Check
   the expected boot sequence and confirm a missing or incorrect BIOS
   blocks the run rather than selecting another firmware or HLE.
4. Check the resolved software renderer, native resolution, digital pad,
   normal clock and disc speed. Start each replay with isolated save and
   system directories. Prove card persistence separately by writing a save
   and restarting with only that card; never seed the gameplay route.
5. Inspect AV transitions through boot, menus, movies and gameplay. Confirm
   that compared frames, duplicate video callbacks, audio counts and RAM
   regions are meaningful before freezing the pilot.

## Capture and promote

Checkpoint previews diverged at BIOS frame 96 on the pilot: the restored
frame was 640×239 instead of 640×236. Use standalone Lab `playtest` with
`--single-pad --player model --env-file .env --preview replay` and the
pinned firmware and options for the initial segment. `--preview-jobs` only
parallelizes isolated emulation workers, not decisions. Continue a verified
AI recording with `--prefix-input` and the same content and settings. After
frame 2,640, checkpoint previews worked for the pilot; retry any divergence
with replay previews in a fresh trial. Inspect the **complete** route from
power-on. A menu-only prefix does not count as a game.

For project trials when checkpoint previews are stable, set `MODE`, `CASE`,
a fresh `TRIAL` name and `DECISION_URL` locally:

```sh
mise run lab -- --local retroflux.local.toml suite generate --mode "$MODE" \
  --case "$CASE" --trial "$TRIAL" --player model --endpoint "$DECISION_URL"
mise run lab -- --local retroflux.local.toml suite inspect --trial "$TRIAL"
```

Watch the replay and record the observed event and frame. Retry menu-only
runs in a fresh trial. Freeze only after review, then replay offline on the
reference. Freezing does not promote a trial; follow the
[project workflow](https://github.com/nchapman/retroflux/blob/659bffdfd91c15d1c83331dccd193cabdfdc173e/docs/projects.md#prepare-a-new-trial)
to install and pin the reviewed inputs.

## Verify

Implementation agents use frozen inputs, **not generation**. The release
target is 20 NTSC-U single-disc games. Expected acceptance suite IDs: `ntsc` and
`ntsc-wipeout`.
Check `mise run lab -- suite list` and `mise run doctor:public`. An empty
project or missing manifest means the handoff is incomplete. Do not turn
a pilot into a passing release gate by itself.

For each suite, obtain the matching private bundle from the recording owner:

```text
.retroflux/gameplay/<suite>/
  lock.json
  recordings/<case>.rfr
  roms/<exact content name from plan>
```

The `roms` directory can link to the authorized collection for that mode.
A content root in local configuration does not substitute for the recorded
workspace. Keep filenames, recording checksums and lock bytes intact. Check
the public plan and lock against `suites/gameplay/<group>/<suite>.sha256`
from the project root with `shasum -a 256 -c`. Stop on any difference.
Never repair a missing private input by changing a pin.

For acceptance, review the trusted paths in `retroflux.local.toml` first.
The following local checks require real pins, private inputs and trusted
binaries. `doctor` checks readiness without loading cores. `verify` rebuilds
the release export and executes both cores for frozen acceptance replay.

```sh
mise run build:export
mise run doctor
mise run lab -- --local retroflux.local.toml suite run --suite ntsc --case crash-bandicoot
mise run lab -- --local retroflux.local.toml suite run --suite ntsc-wipeout --case wipeout
mise run verify
mise run lab -- --local retroflux.local.toml suite transitions --group acceptance
mise run lab -- --local retroflux.local.toml suite saves
```

Run transitions **after** complete gameplay parity. Check per-probe
counts, not only exit status: reset and full-context replay must cover
every route. The project sets host-owned saves and checks `system,save`
on restore and during replay. The midpoint window can miss writes. `suite saves`
finds the first card change and requires state-only save ownership, full-context
replay and cold transfer on at least 17 `ntsc` routes and on `ntsc-wipeout`.
Jet Moto and Twisted Metal 2 leave the card unchanged; report those skips
separately. The [serial tests](../../src/frontio/tests.rs) also exercise a
sector write, host file and readback in a fresh process.

No synthetic route counts as game coverage. Keep setup instructions,
measured results and resolved investigations separate.
