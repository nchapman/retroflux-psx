# Roadmap

- **L0 (here):** ROM-free machine, headless SDK checks and libretro export.
  No device implementation, playable games or verified reference yet.
- **L1:** Reproduce one frozen pilot against the reference. Document scope,
  provenance and licensing before writing device code.
- **L2:** Replace the fixture with one power-on path. Compare the first
  frame, audio and timing, then advance to the pilot event.
- **L3:** Expand reviewed routes and check reset, state and persistence
  where applicable. Report only the configurations and routes tested.
