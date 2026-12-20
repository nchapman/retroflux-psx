# retroflux-psx port plan

Reference: [libretro/beetle-psx-libretro](https://github.com/libretro/beetle-psx-libretro)
([libretro core documentation](https://docs.libretro.com/library/beetle_psx/)).
No build or playback mode is pinned yet.

Start with the software renderer. Decide firmware, disc layout, controller
and memory card policy before recording. Prove that replay verifies the
actual disc data as well as any descriptor, from a clean card state.

Target the behavior of one pinned reference build in one documented mode.
Record its source revision, build options, binary SHA-256, settings and
exclusions. Use only authorized content; do not import reference code.

Before implementing devices, generate a pilot with an approved player,
watch the replay and name the event and frame. Freeze the reviewed inputs,
check that the reference matches itself and demonstrate a known mismatch.
Have someone else reproduce the case offline without saves or a player.
See [port verification](https://github.com/nchapman/retroflux/blob/19eada9736986bad05ca0400e7838cba22669ae2/docs/port-verification.md).

Only enable the commented project tables after preparing the actual files.
With trusted private paths configured:

```sh
mise run doctor:public
mise run build:export
mise run doctor
mise run verify
```
