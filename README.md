# retroflux-psx

[Download v0.2.1](https://github.com/nchapman/retroflux-psx/releases/tag/v0.2.1) · Technical preview (requires your own BIOS)

**Rust port of Beetle PSX.** The native [Retroflux SDK adapter](src/lib.rs)
and [libretro export](libretro/) run the same [PlayStation machine](src/system.rs).
The export matched the pinned software reference on all 20 [frozen gameplay
routes](suites/gameplay/README.md#frozen-coverage): 114,720 frames of video,
audio, AV metadata, system RAM and save RAM. This covers the recorded inputs
and settings, not every game or hardware configuration.

The default acceptance target is single-disc NTSC-U with full BIOS boot,
an interpreter, stock clocks and disc speed, 1× software rendering, a digital
pad on port 1, port 2 disconnected and one memory card in slot 1. DualShock
and player 2, along with multi-disc playlists, are opt-in playtest features
on the development branch. Other regions and fast boot are out of scope. See [architecture](PLAN.md) and
[acceptance requirements](ROADMAP.md).

Loading requires both:

- A full path to a self-contained CHD v5 CD image (raw Mode 2 and audio
  tracks), a raw single-track MODE2/2352 `.bin`, or, on macOS and Linux,
  a `.cue` with sibling BIN files or an `.m3u` playlist of supported images.
  No byte-backed or no-content launch.
- The pinned US `scph5501.bin` (512 KiB, checked by name, size and BLAKE3).
  Supply it separately to the SDK or in the libretro system directory.

By default the core exposes 2 MiB of system RAM and 128 KiB of card save RAM.
Machine states are separate from host-managed card data. Restore both to
replay a checkpoint with its original card.

## Controllers and second card (playtesting only)

Set these options in the frontend or pass key/value pairs to the SDK at load.
**Close and reload the content** after a change. Reset retains the pad types.

| Startup key | Default | Other values |
| --- | --- | --- |
| `retroflux_psx_pad1` | `digital` | `dualshock` |
| `retroflux_psx_pad2` | `disabled` | `enabled` (digital), `dualshock` |
| `retroflux_psx_card2` | `disabled` | `enabled` |
| `retroflux_psx_analog_toggle` | `disabled` | `enabled` (start digital), `enabled-analog` (start analog) |
| `retroflux_psx_analog_toggle_combo` | `l1+r1+select` | `l1+l2+r1+r2+start+select`, `l1+r1+start`, `l1+r1+l3`, `l1+r1+r3`, `l2+r2+select`, `l2+r2+start`, `l2+r2+l3`, `l2+r2+r3`, `l3+r3` |
| `retroflux_psx_analog_toggle_hold` | `1` | `0`–`5` seconds |

Map each connected player to a joypad. By default DualShock starts in analog
mode with both sticks and L3/R3, and manual switching is disabled. To enable
switching while keeping analog startup, select `enabled-analog`. After loading,
hold **L1 + R1 + Select** alone for one second (or your chosen combination
and duration). Release before toggling again. The game still receives those
buttons and can lock the mode. Reset restores the configured starting mode.
Weak and strong rumble require host and controller support. Use `digital` for
games that don't recognize a DualShock.

### Second memory card

Controller selection doesn't change the save format. Enabling
`retroflux_psx_card2` connects slot 2 independently of the pad. Save RAM
becomes exactly 262144 bytes: two raw 131072-byte cards in slot order.
New sessions initialize both formatted; reset preserves their contents.

**Never point both layouts at the same save file.** The frontend owns the
file and may truncate, pad or overwrite it. Before changing the card option:

1. Close the frontend, back up the original raw save, and select a separate
   save directory/profile for two cards. If you cannot isolate saves, keep
   slot 2 disabled. Disable automatic state loading for the new profile.
2. Start fresh there, or migrate a copy **before** launching with slot 2:

   ```sh
   cargo run --locked --example expand_card -- "$BACKUP_128K" "$NEW_PATH_256K"
   ```

   Use the exact new filename your frontend expects. The tool requires an
   uncompressed 131072-byte input, copies it unchanged into slot 1, appends
   an empty formatted slot 2 and refuses to replace any existing destination.
   It checks size, not filesystem integrity. The core never converts files.
3. To switch back, close the frontend, disable slot 2 and reselect the
   original save directory. Changes made in the new profile stay there.

Development snapshots use version 9 and require matching pad types, active
analog toggle settings and card layout. Earlier snapshots, including version 6 from 0.2.0, are incompatible.
Snapshot restore never restores the card contents. Save and restore the
matching host buffer separately.

The serial routing follows Beetle PSX [frontio.c](https://github.com/libretro/beetle-psx-libretro/blob/0e58788ab10521f18a96c5b0a956589044a7c6c1/mednafen/psx/frontio.c#L896-L915):
with DTR asserted, control bit `0x2000` selects the second socket. Switching
sockets cancels the old ACK and any uncommitted sector write. Neither
socket 2 nor DualShock is part of the stock acceptance claim. A separate
[R4 split-screen replay](suites/gameplay/README.md#two-dualshock-compatibility)
matched Beetle for 6,753 frames with two DualShocks, including both ports'
weak and strong motor commands. It does not test a second memory card.

## Multi-disc games (playtesting only)

On macOS and Linux, open the **playlist**, not an individual disc. Use a
UTF-8 `.m3u` (≤128 KiB) listing 1–8 images in order, one per line:

```text
Disc 1.chd
Disc 2.chd
```

Blank lines and `#` comments are ignored. Use files in the playlist directory
or its subdirectories. A single leading `/` means the playlist directory,
not the filesystem root. No `..`, links, URLs or nested playlists. All images
must load before boot. Use a CUE for each multi-track image.

Use the **Disc command** core option (SDK key `retroflux_psx_disc`), not the
frontend's disk-control menu. It defaults to `1` and also works for a single
image. At a swap prompt:

1. Select `open` and resume so the game sees the open tray.
2. Select the one-based disc number and resume. Allow one emulated second
   for spin-up. To close without a disc, choose `empty` instead. Changing
   discs without opening first leaves the drive alone.

The set shares one host save buffer. Keep launching the same playlist;
opening an image directly may select a different save. Snapshots require the
same images in the same order and restore the tray, selection and motor timer.
The menu shows the last **command**, not the drive state. After restore, the
core reports a differing drive state on hosts that support messages. Select
`status` to check the drive without moving the tray, then choose the desired
command again. A separate [Final Fantasy VII probe](docs/quality.md#final-fantasy-vii-probe)
matched Beetle through an in-game disc change. It is not part of stock acceptance.

## Playtesting and diagnosing load failures

For multi-track discs **open the CUE, not track 1**. A standalone BIN has
no track table. BIN/CUE is playtest support, not part of the CHD replay
claim above. Use a UTF-8 sheet (≤128 KiB) with consecutive tracks 01–99,
`FILE "name.bin" BINARY`, `TRACK 01 MODE2/2352`, and `INDEX 01 00:00:00`.
Subsequent tracks can also be AUDIO (little-endian CD-DA). Each file starts
at offset zero and contains whole 2352-byte sectors. Later tracks may have
either a stored INDEX 00 or a virtual PREGAP. No compressed audio, cooked
sectors, additional indexes or POSTGAP. The disc including gaps must fit
100 minutes.

Keep the sheet and all its BINs in one directory as regular files, not
links. Use plain filenames, not absolute paths or subdirectories. The
pinned SDK passes a file handle only; the core verifies its directory via
`F_GETPATH` on macOS or `/proc/self/fd` on Linux. If unavailable, use CHD.
Do not edit mounted files. Snapshots bind to both the sheet and every BIN;
the SDK recording ID alone covers only the selected file.

If the frontend reports `machine or firmware validation failed`, use the
same SDK load path without running a frame:

```sh
cargo run --locked --example preflight -- "$DISC" "$SYSTEM_DIRECTORY"
```

Point the second argument at the **directory**, not the BIOS. Put the
regular file `scph5501.bin` directly inside (exact lowercase, 524288 bytes).
A BLAKE3 mismatch means the dump is not the pinned US revision; renaming a
different BIOS won't fix it. For CUE errors, check the reported directive
or track, filename spelling and sector alignment. The pinned libretro
export does not forward detailed core validation errors.

## Building locally

Cargo fetches the pinned [SDK](https://github.com/nchapman/retroflux/commit/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032)
from GitHub. The [Lab wrapper](tools/lab.sh) separately builds and caches
[Lab with multiplayer analog and rumble support](https://github.com/nchapman/retroflux/commit/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032)
on first use unless `RETROFLUX_LAB` selects a trusted executable.

With that SDK available, install mise and a C compiler/linker (on Linux also
install `pkg-config`, `libasound2-dev` and `libudev-dev`). Review `mise.toml`
before trusting it. The following needs no BIOS, disc or reference core:

```sh
mise trust
mise install
mise run check
mise run build:export
```

Generate RetroArch metadata from the trusted release library (use `.so` on
Linux). Lab executes native code in-process to read the exported name,
version, extensions and full-path flag. This does not boot a game.

```sh
core=target/release/libretroflux_psx_libretro.dylib
mise run lab -- core-info --core "$core" --metadata libretro/core-info.toml --output-dir target
cat target/retroflux_psx_libretro.info
```

## R3000A execution

The [CPU](src/cpu.rs) uses checked instruction maps after the timed fetch
and interrupt check. The machine owns pending loads, branch delay slots,
coprocessor access, memory timing and exception retirement. Frame execution
does not require recording or a compiler.

Run `mise run test:cpu` for the release CPU tests. To measure standalone
interpreter throughput without a BIOS or disc:

```sh
cargo build --locked --release --example cpu_bench
./target/release/examples/cpu_bench
```

The example prints one SDK `bench::Report` JSON line for
`psx/cpu/integer-load-branch`. Each of the 120 `frames` is **94,208 CPU
instructions**, not a video frame. After one untimed warmup window, the
cached loop mixes integer operations, RAM loads and stores, load dependencies
and alternating branch outcomes with useful delay slots. The timed run and
a fresh replay must both match a pinned BLAKE3 digest of each window's PC,
cycle count, general registers and data word. Hashing is outside the timed
windows. This measures `Cpu::step` on a minimal bus, not boot or gameplay.

## Verification

See [quality checks](docs/quality.md) for opt-in BIOS tests, native/export
cross-restore, boot benchmarks and profiling. Lab's standalone `conformance`
uses an empty system directory, so even with `--content` it cannot supply the
required BIOS. Metadata generation is not a conformance test.

`mise run doctor:public` checks public plans and pins. For private replay,
follow the [gameplay guide](suites/gameplay/README.md). Review every path in
your untracked `retroflux.local.toml` against the example before authorizing
native code. After `build:export`, `mise run doctor` checks local readiness;
`mise run verify` rebuilds and replays the acceptance suites. Only a full
comparison on every required channel can establish gameplay parity.

Keep firmware, disc images, saves, recordings, binaries, captures, local
paths and credentials private. No firmware or games are supplied.

## License

The emulator port is **GPL-2.0-or-later**. See [COPYING](COPYING) and
[NOTICE-Beetle](NOTICE-Beetle) for the license and pinned upstream provenance.
[NOTICE-Retroflux](NOTICE-Retroflux) covers the original starter material
separately.
