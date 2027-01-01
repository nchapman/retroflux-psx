# PlayStation roadmap

The checklist shows development order. Release timing and version numbers
are separate decisions.

Keep the stock profile as the default and run its acceptance gate after
changes. Add opt-in profiles and separate evidence for new behavior; do not
change the reference pins to make an enhancement pass.

## Controllers

- [x] Select digital or DualShock independently on both ports. Preserve the
  existing digital P1, disconnected P2 and independent memory card options.
- [x] Support both sticks, optional timed button combinations for analog
  switching, digital or analog startup and game-controlled mode locking.
- [x] Route weak and strong rumble per port without requiring a capable host.
- [x] Test two-player input, in-flight restore, reset and native/export parity.
- [x] Verify independent analog steering, two-player gameplay and nonzero
  motor commands against Beetle in the separate [R4 compatibility route](suites/gameplay/README.md#two-dualshock-compatibility).

## Multi-disc games

- [x] Load bounded M3U playlists and expose tray and disc selection to both hosts.
- [x] Model single-disc eject, closed empty trays, no-disc responses, spin-up
  and disc handoff. Report drive status independently of the command menu.
- [x] Integrate the SDK’s fixed disc controls with the PSX tray model.
  Keep `retroflux_psx_disc` for hosts without disk controls.
- [x] Share saves across a set. Bind states to the set, active disc and tray.
- [x] Cross-restore an open tray and disc 2 spin-up on both hosts during boot
  with a real two-disc playlist (`PSX_M3U` in the private export test).
- [x] Replay an [in-game disc prompt](docs/quality.md#final-fantasy-vii-probe)
  against Beetle and cross-restore on either side of the handoff.

## International compatibility

- [ ] Detect region, validate regional firmware and add NTSC-J first.
- [ ] Add PAL scanout, clocks and AV changes; verify audio and video timing.
- [ ] Freeze separate regional boot and gameplay comparisons.

## Everyday usability

- [ ] Offer fast boot with validated firmware, preserving full boot by default.
- [x] Go on exactly after loading a state, in both CPU modes.
- [ ] Turn on rewind, run-ahead and netplay, once tested in RetroArch.
- [ ] Keep save states working from one release to the next.
- [ ] Add aspect, overscan and dithering controls, and deinterlacing without
  other enhancements.
- [ ] Support GameShark codes and additional media formats including PBP.
- [ ] Implement multitap routing and verify more than two players.

## Enhanced rendering

- [x] Render at 2× and 4× in software without changing emulated state.
- [x] Add PGXP geometry stabilization and perspective-correct textures.
- [x] Render on the GPU too, and at 8×.
- [x] Draw on the frontend's Vulkan device and show the image from there.
- [x] Draw through OpenGL ES 3.0 too, for handhelds without a Vulkan driver.
- [x] Time and tune OpenGL ES on small GPUs: a Mali-G31 board and a TrimUI
  Brick.
- [ ] Time Vulkan on a handheld. Its shaders run at full precision, since the
  shader compiler drops `mediump`.
- [ ] Track more vertices in Tony Hawk and Tekken 3, where most lose precision.

## Game patches

Port these from Beetle PSX's Patch Manager. [How they work](PLAN.md#game-patches).

- [x] Fast loading in Ridge Racer, Ridge Racer Revolution, Wipeout, Final
  Fantasy VII and Burning Road.
- [x] Widescreen in Ridge Racer, Ridge Racer Revolution, Wipeout and Burning
  Road, and without a patch in any other game.
- [x] Longer drawing distances in the same four games.
- [x] Let generated code reach the memory of patches directly.
- [ ] Higher frame rates.

## Stock acceptance contract

[Architecture](PLAN.md) · [Required Lab and replay guide](suites/gameplay/README.md)

**Port Beetle PSX into Rust. This is not a clean-room project.** Read the
[pinned upstream source](suites/gameplay/README.md) for device behavior,
timing and quirks. Follow [the port policy](AGENTS.md) for provenance and
licensing. Use the [64 frozen gameplay routes](suites/gameplay/README.md#frozen-coverage)
to find the first divergence and probe specific uncertainties. No
recorded-state shortcuts, and nothing specific to a game except the
[patches](PLAN.md#game-patches) that Beetle applies too.

### Frozen configuration

NTSC-U, full pinned US BIOS boot, interpreter, stock clocks and disc speed,
1× software rendering, no enhancements or fast boot. Fast loading on, as in
Beetle, which only affects games that have a patch for it. Digital P1 only, P2
disconnected, one clean card in slot 1. Analog controllers, multitaps, other
regions and disc swaps are outside this gate. No prior saves or states at startup.

### Evidence required, in any implementation order

- **Host integration.** The original in-memory loader failed before frame 0:
  Crash's CHD is 464,272,975 bytes, above the 256 MiB limit. Keep bounded
  full-path CHD loading rather than raising the limit. Prove identical
  disc identity and sector reads in both adapters. Exercise oversized
  synthetic media, cross-hunk reads, truncation, invalid tracks and reopen.
  Check firmware name, size and digest before boot. Missing or altered firmware
  blocked reference preflight; enabling BIOS skip on the comparison side
  differed at step 1, system byte 0. Staging the BIOS alone is not proof of use.
- **Load boundary.** Three independent Crash workers agreed: 2,097,152 bytes
  of system RAM, initial 320×240, aspect 1.2190477, 59.94 fps, 44,100 Hz audio
  and 131,072 bytes of exposed save RAM. Initial save SHA-256:
  `78b6d4ac9ab4d23caf7e5f04f83539bf5d994cccfb0a709d14ac53d05c8e21ef`.
  A disposable one-byte mutation read back and did not leak to another worker.
  These are observations, not values to hardcode; compare exact AV metadata,
  not rounded numbers. Verify slot presence independently over serial I/O.
- **Exact gameplay.** Match `video,audio,av` on `shared-psx` and
  `video,audio,av,system,save` on all other acceptance suites from load through
  every step, including BIOS, display transitions, disc handoff and playback.
  Reference VRAM was unavailable at load; test candidate GPU readback and
  rendering independently. Crash's jump at 4,200 and respawn at 4,680 locate
  gameplay, not stopping points. All 4,920 frames independently matched on
  the reference. Require the entire frozen corpus, not only the pilot.
- **Lifecycle.** Compare soft reset with the reference and test cold loads,
  title and instance isolation, native/export equivalence and bidirectional
  cross-restore. Repeatedly branch from load, during BIOS mode changes and
  gameplay with pending DMA or audio. Require exact output and continuation
  state against uninterrupted execution. Test a real card write, state-only
  ownership, full-context replay, transfer and fresh-process persistence.
  A successful RAM injection is not a serial write or disk persistence test.

Run `mise run check`, `mise run doctor:public`, `mise run build:export`, `mise run doctor`,
`mise run verify` and the [lifecycle checks](suites/gameplay/README.md#verify).
Report revisions, build and lock digests, matched/differing/blocked counts and
unexercised probes. Include the last match, first difference, channel, values
and a single-case command. Missing coverage blocks completion. Reduce failures
to device tests; never repin, filter channels or skip startup to hide drift.
