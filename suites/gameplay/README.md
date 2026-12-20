# Gameplay verification

Start with one mode and a single route. Use an approved player and a trusted
reference binary. Capture an observable event from power-on, watch the replay,
then inspect and freeze it. A reference self-match proves reproducibility,
not parity with this emulator.

- `presets/`: source plans for new trials, never generation over approved files.
- `acceptance/`: portable plans and SHA-256 pin manifests for release gates.
- `compatibility/`: broader frozen comparisons, including known differences.
- `diagnostics/`: live observations with explicit blockers, not parity claims.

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
