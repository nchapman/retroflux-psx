# PlayStation controllers, saves and disc images

Start with the [BIOS and core setup](../README.md#quick-start). The commands
below run from the repository root after [installing the build tools](../README.md#build-and-test).

## Controllers and second card (playtesting only)

The table shows all startup options in v0.4.0. v0.3.0 lacks fast loading,
widescreen and draw distance.
Set them in the frontend or pass `Load::path(&disc).options(&choices).firmware(&files)`
to `NativeSession::<Core>::load`. Use an absolute disc path, key/value pairs
for `choices` and `[("scph5501.bin", bios.as_slice())]` for `files`.
**Close and reload the content** after a change. Reset retains the pad types.

| Startup key | Default | Other values |
| --- | --- | --- |
| `retroflux_psx_cpu` | `recompiler` | `interpreter` (exact timing, much slower) |
| `retroflux_psx_internal_resolution` | `1x` | `2x`, `4x`, `8x` (only with a GPU) |
| `retroflux_psx_renderer` | `auto` | `software`. Only on macOS and 64-bit Linux |
| `retroflux_psx_geometry_correction` | `disabled` | `vertices`, `textures` (includes vertices). Both use the interpreter |
| `retroflux_psx_deinterlacing` | `enabled` | `disabled`. Only affects enhanced pictures |
| `retroflux_psx_fast_io` | `enabled` | `disabled` (load at the drive's speed) |
| `retroflux_psx_widescreen` | `disabled` | `16:9`, `16:10`, `21:9`, `32:9` |
| `retroflux_psx_widescreen_any_game` | `disabled` | `enabled` (also games without a patch) |
| `retroflux_psx_draw_distance` | `disabled` | `enabled` |
| `retroflux_psx_pad1` | `digital` | `dualshock` |
| `retroflux_psx_pad2` | `disabled` | `enabled` (digital), `dualshock` |
| `retroflux_psx_card2` | `disabled` | `enabled` |
| `retroflux_psx_analog_toggle` | `disabled` | `enabled` (start digital), `enabled-analog` (start analog) |
| `retroflux_psx_analog_toggle_combo` | `l1+r1+select` | `l1+l2+r1+r2+start+select`, `l1+r1+start`, `l1+r1+l3`, `l1+r1+r3`, `l2+r2+select`, `l2+r2+start`, `l2+r2+l3`, `l2+r2+r3`, `l3+r3` |
| `retroflux_psx_analog_toggle_hold` | `1` | `0`–`5` seconds |

Map each connected player to a joypad. DualShock starts in analog
mode with both sticks and L3/R3, and manual switching is disabled. To enable
switching while keeping analog startup, select `enabled-analog`. After loading,
hold **L1 + R1 + Select** alone for one second (or your chosen combination
and duration). Release before toggling again. The game still receives those
buttons and can lock the mode. Reset restores the configured starting mode.
Weak and strong rumble require host and controller support. Use `digital` for
games that don't recognize a DualShock.

### Second memory card

The default is 128 KiB of host-managed card save RAM. Save states don't
include card data: restore both to replay a checkpoint with its original card.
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

Snapshots in v0.4.0 use version 14 and require matching pad types, active
analog toggle settings and card layout. Earlier snapshots, including version 9
from v0.3.0, are incompatible.

The serial routing follows Beetle PSX [frontio.c](https://github.com/libretro/beetle-psx-libretro/blob/0e58788ab10521f18a96c5b0a956589044a7c6c1/mednafen/psx/frontio.c#L896-L915):
with DTR asserted, control bit `0x2000` selects the second socket. Switching
sockets cancels the old ACK and any uncommitted sector write. Neither
socket 2 nor DualShock is part of the stock acceptance claim. A separate
[R4 split-screen replay](../suites/gameplay/README.md#two-dualshock-compatibility)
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
must load before boot. For multi-track BINs, list the CUE, not track 1.

Use the frontend's **disk controls** for playlists and single images. v0.3.0
lacks them: use the **Disc command** option below instead.

1. Eject and resume so the game sees the open tray.
2. Select the next image (or no disc, to close empty). Opening alone keeps
   the previous selection. The list is fixed: append and replace are unavailable.
3. Close the tray and resume. Allow one emulated second for spin-up.

Native SDK hosts call `set_disc_ejected(true)`, `select_disc(Some(index))`
(zero-based, or `None` for no disc), then `set_disc_ejected(false)`. Before
execution, `set_initial_disc(index, path)` overrides the boot option without
cycling the lid. The SDK checks the remembered path against the loaded slot
and falls back to disc 1 on mismatch. Paths are metadata, not saved state.

For hosts without disk controls, the **Disc command** core option
(`retroflux_psx_disc`) defaults to `1`. Choose `open`, resume, then choose
the one-based disc number or `empty` to close. Changing discs without
opening first leaves the drive alone.

The set shares one host save buffer. Keep launching the same playlist;
opening an image directly may select a different save. Snapshots require the
same images in the same order and restore the tray, selection and motor timer.
The option shows the last **command**, not the drive state. After restore, the
core reports a differing drive state on hosts that support messages. Select
`status` to check the drive without moving the tray, then choose the desired
command again. A separate [Final Fantasy VII probe](quality.md#final-fantasy-vii-probe)
matched Beetle through an in-game disc change. It is not part of stock acceptance.

## Playtesting and diagnosing load failures

Use a self-contained CHD v4 or v5 (up to 1 GiB, 100 minutes) with raw Mode 2
or audio tracks, without recorded subchannels or postgaps. The shared
`retroflux-disc` reader verifies block checksums and accepts bounded chains
of hunk references; previous versions accepted only direct references.
Read-ahead affects host I/O only, not the emulated drive or saved states.

For multi-track BINs **open the CUE, not track 1**. A standalone BIN has
no track table. BIN/CUE is playtest support, not part of the [CHD replay
results](../README.md#verification). Use a UTF-8 sheet (≤128 KiB) with consecutive tracks 01–99,
`FILE "name.bin" BINARY`, `TRACK 01 MODE2/2352`, and `INDEX 01 00:00:00`.
Subsequent tracks can also be AUDIO (little-endian CD-DA). Each file starts
at offset zero and contains whole 2352-byte sectors. Later tracks may have
either a stored INDEX 00 or a virtual PREGAP. No compressed audio, cooked
sectors, additional indexes or POSTGAP. The disc including gaps must fit
100 minutes.

Keep the sheet and all its BINs in one directory as regular files, not
links. Use plain filenames, not absolute paths or subdirectories. The
SDK path is metadata only. The core verifies the open handle’s directory via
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
different BIOS won't fix it. For CUE errors, check the directives,
filename spelling and sector alignment. Separate quoted filenames from
`BINARY` with whitespace and omit NUL bytes, even in comments. The pinned libretro
export does not forward detailed core validation errors.
