# Gameplay verification

Start with one mode and a single route. Use an approved player and a trusted
reference binary. Capture an observable event from power-on, watch the replay,
then inspect and freeze it. A reference self-match proves reproducibility,
not parity with this emulator.

- `presets/`: source plans for new trials, never generation over approved files.
- `acceptance/`: portable plans and SHA-256 pin manifests for release gates.
- `compatibility/`: broader frozen comparisons, including known differences.
- `diagnostics/`: live observations with explicit blockers, not parity claims.

## Review the disc path before the pilot

Proposed case: **Crash Bandicoot (US)**, from full BIOS boot to movement
and a jump under player control in the opening level. The intro, title
screen and attract mode do not count. Target 20 distinct US single-disc
games; include later cases with streamed audio, movies and card writes.

1. Prefer a self-contained CHD with no parent. Check the reference build
   actually accepts it. Reject playlists and multi-disc sets. A CUE digest
   alone does not identify BIN track data; do not substitute it.
2. Prove a disc larger than 256 MiB can reach both the native candidate
   and its export. At SDK `19eada9`, the export requests in-memory content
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

Only after the mode, preset, trusted paths and approved decision service
are ready, set `MODE`, `CASE`, a fresh `TRIAL` name and `DECISION_URL` locally:

```sh
mise run lab -- --local retroflux.local.toml suite generate --mode "$MODE" \
  --case "$CASE" --trial "$TRIAL" --player model --endpoint "$DECISION_URL"
mise run lab -- --local retroflux.local.toml suite inspect --trial "$TRIAL"
```

Watch the replay and record the observed event and frame. Retry menu-only
runs in a fresh trial. Freeze only after review, then replay offline on the
reference. Freezing does not promote a trial; follow the
[project workflow](https://github.com/nchapman/retroflux/blob/19eada9736986bad05ca0400e7838cba22669ae2/docs/projects.md#prepare-a-new-trial)
to install and pin the reviewed inputs.

## Verify

Configure `retroflux.toml` and keep actual inputs and locks in `.retroflux/`.
From the project root, `mise run lab -- suite list` starts empty. Once you
have public plans and pins, run `mise run doctor:public` to validate them.
This checks no private data and fails if no suites are configured.

For acceptance, review the trusted paths in `retroflux.local.toml` first.
The following local checks require real pins, private inputs and trusted
binaries. `doctor` checks readiness without loading cores. `verify` rebuilds
the release export and executes both cores for frozen acceptance replay.

```sh
mise run build:export
mise run doctor
mise run verify
```

No synthetic route counts as game coverage. Keep setup instructions,
measured results and resolved investigations separate.
