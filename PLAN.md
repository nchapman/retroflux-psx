# PlayStation architecture

**This is a source-informed port of Beetle PSX, not a clean-room rewrite.**
Read the pinned source alongside implementation. Use the reference binary to
verify the Rust machine. See [port policy](AGENTS.md).

Design a deterministic Rust machine behind the native SDK and one thin
libretro export. Match the observable behavior of the pinned **Beetle PSX
software** build, including full BIOS boot. The [roadmap](ROADMAP.md) defines
acceptance; the [suite guide](suites/gameplay/README.md) owns replay commands.
The recording is a workload, not an input to the hardware design.

## Ownership and boundaries

```text
SDK / libretro: options, media and firmware acquisition, host I/O
    └─ machine: integer time, bus arbitration, RAM, interrupt lines
         ├─ R3000A + GTE        ├─ GPU + VRAM + scanout
         ├─ DMA + timers        ├─ SPU + sound RAM + mixer
         ├─ serial pad/card     └─ CD controller + decoder + MDEC data paths
```

The [SDK adapter](src/lib.rs) owns one [machine](src/system.rs) per instance.
The machine owns all mutable hardware. Adapters do not run clocks, pace the
disc, reset the machine between frames or maintain shadow RAM. Make bus
transactions and lines explicit. Prefer concrete device state and narrow
methods over a global mutable context, shared locks or a generic graph of
callbacks. Neither a CPU instruction nor a DMA transfer may bypass a device's
register semantics.

### Separate media from the drive

The native adapter and libretro export use the same full-path loader for
[disc images and playlists](README.md#quick-start). The [media backend](src/media.rs)
provides bounded read-only access to track layout, absolute positions, sector
type, data and audio. It owns file access, decompression and expendable
hunk caches. It must not decide when bytes arrive. A warm cache, a slow read
and a reopened file must produce the same guest timeline for identical media.
Reject missing tracks, parent dependencies, unsupported layouts and short
reads explicitly. No path-based identity, whole-disc copy per restore or
synthetic zero sectors on I/O error.

The emulated drive owns location, seek, command and response queues,
interrupt acknowledgement, sector deadlines, data FIFO, XA history and CD-DA
position. Model CPU and DMA reads from the same FIFO. Separate a guest-visible
disc error from a host failure to supply the pinned bytes. Keep BIOS and disc
immutable; bind snapshots to both identities, not file handles. A host media
API change belongs in the shared SDK, not a private second emulator in the
export.

The SDK supplies firmware separately and identifies the selected file.
For CUE and M3U, the machine also binds snapshots to the referenced media.
Native workload v1 cannot carry firmware. Use the [adapter integration
tests](docs/quality.md#opt-in-bios-tests) with the same verified media, BIOS
and recorded inputs. Lab's [paired libretro benchmark](docs/quality.md#comparing-gameplay-against-beetle)
supports firmware but does not replace full acceptance replay.

## One timeline, multiple producers

Use integer time and exact ratios with carried remainders for CPU, display,
timers, SPU and disc. Keep one authoritative deadline per pending event.
GBA `src/timeline.rs` illustrates firing coincident events deliberately and
rescheduling from the due time, not the late service time. Use PSX-specific
ordering backed by tests; an instruction boundary is not always a safe
synchronization point. SNES `src/clock.rs` and NES `src/machine.rs` show why
bus accesses, not just frame ends, must be timed.

- **Execution.** Keep delayed loads, branch slots, exception PC, bus aliases,
  cache behavior and GTE result visibility explicit. A register access is a
  timed transaction with width, lane, wait and side effects. Debug peeks are
  not reads. Interrupt lines are derived from latched sources and masks,
  not direct calls from devices into the interpreter.
- **Competition.** DMA owns channel state, arbitration and partial transfers.
  A device reports readiness; the machine schedules the next transfer. If a
  GPU FIFO fills, the CPU may stall while scanout, CD and SPU continue. Avoid
  recursively running devices until another device is ready. Exercise backpressure
  and IRQ acknowledgement on the same tick, including across a checkpoint.
- **Rendering.** Keep GP0 packet assembly, GP1 control, transfer cursors and
  command execution distinct from display fetch. VRAM is authoritative for
  drawing, readback and texture feedback. Preserve primitive submission order,
  integer edge rules, masks, blending and dithering. Finish affected scanout
  under the old mode before applying a display change. Never treat the last
  host framebuffer as the emulated VRAM. MDEC produces data via its FIFOs and
  DMA; it is not a host movie player.
- **Sound.** Advance voices and mixer to the write timestamp. Retain ADPCM,
  interpolation, envelopes, reverb and CD mix history, including pending
  samples. Keep sample arithmetic, saturation and ordering deterministic.
  Presentation drains what is due, not a rounded samples-per-frame quota.
- **Serial I/O.** Latch host input at the agreed step boundary, then model
  polling, selection, shift position, ACK timing and card transactions on
  guest time. A card command in flight and the durable bytes it may eventually
  change have different lifetimes.

A step publishes the actual display, repeat status, AV changes and stereo
samples. It is not a global synchronization reset. In particular, restoring
across a BIOS mode change must recover the old display state and the pending
transition, not retain geometry or timing from the discarded future.

## Enhanced pictures

The stock 1× renderer always runs. Its VRAM is the only one that the guest
reads, that timing depends on and that states save. With an enhancement on,
[`gpu/enhanced.rs`](src/gpu/enhanced.rs) passes the same draws to a second
renderer that owns a scaled copy of VRAM and is only ever shown.

- Textures and palettes come from 1× VRAM, so there is no scaled texture to
  go stale. The GPU keeps decoded pages until something writes to them.
  Uploads and restored states replicate native pixels.
- [`precision.rs`](src/precision.rs) follows projected vertices from the GTE
  through registers and RAM to GPU commands. A vertex whose rounded position
  does not match the command is drawn as the console would.
- In 480i the console skips the rows of the field on screen, so weaving fields
  combs moving objects. The enhanced picture draws every row and, like Beetle
  PSX's hardware renderers, reads both fields once the frame is complete.
- [`software.rs`](src/gpu/enhanced/software.rs) and
  [`scene.rs`](src/gpu/enhanced/scene.rs) draw the same
  [primitives](src/gpu/enhanced/prim.rs). Software draws them in integer math.
  The GPU draws triangles, so that it can use the parts that every GPU is
  fastest at. It may round a color, texel or edge the other way; tests limit
  how often and by how much. [`lanes.rs`](src/gpu/enhanced/lanes.rs) spreads
  the software one over up to four threads, each with its own rows, while the
  console and its own drawing thread continue. The number of threads never
  changes a pixel. `scene.rs` collects a frame and merges draws that need no
  particular order; both APIs draw the result with the same
  [shader](src/gpu/enhanced/scene.glsl) and
  [passes](src/gpu/enhanced/passes.rs).
- The GPU is the frontend's, through the SDK's hardware video.
  [`vulkan.rs`](src/gpu/enhanced/vulkan.rs) keeps scaled VRAM there, draws into
  the image that the frontend shows and never reads it back. It submits draws
  itself and leaves only the last pass to the frontend, which may drop a frame
  with its commands. A new context starts over from the console's VRAM.
- [`gles.rs`](src/gpu/enhanced/gles.rs) does the same through OpenGL ES, which
  is all that some handhelds have. We ask for it before Vulkan unless the
  frontend prefers Vulkan. Version 3.0 is enough. The frontend shares its
  context, so we put back the state that we change.
- A frontend with neither gets software pictures. A GPU that lacks what the
  renderer needs shows software pictures through the same context, and one that
  runs out of memory drops to a lower scale. Any other GPU error, such as a
  lost device, ends the session.
- [`build.rs`](build.rs) compiles the shaders to SPIR-V, so the core contains no
  shader compiler of its own. OpenGL ES drivers compile the same source. The
  shaders need no optional features of either API.

## Game patches

A [patch](src/patch.rs) is data: code of its own, and the few words of the game
that lead there. Patches do nothing else to a game. Players choose by what a
patch does, not by game.

- The code is in 1 MiB of memory just past the RAM. It is there only for games
  that have patches, so others run on the console as it was.
- Before each frame, a patch that is on goes in if the game's own words are all
  there, and one that is off comes out. States therefore move between settings.
  They keep the memory that a patch says it stores to, not its code, so their
  size depends on the game.
- Some games load code over other code. A patch for such code waits until it is
  the same before two frames in a row, as in Beetle, since the game may still
  be copying it.
- [Patches take no time](src/cpu/patch.rs). The clock and interrupts stand still
  while one runs, in both CPU modes, and the pipeline goes on as if it had not.
  The recompiler generates code for patches too, since unpacking a file can take
  millions of instructions. Blocks of a patch and of the game never link.
- A patch asks for sectors through [a port](src/system/patches.rs) that no
  console has. If that fails, for example with the tray open, it uses the drive.
  Other ports fill sound memory, unpack files and have some of the game's own
  code take no time either.
- A patch runs from start to end within one instruction of the game, so a state
  is never from inside one. That suits loading and drawing. Beetle's patches
  for higher frame rates wait for interrupts in their own code. They need the
  idle port, and states that keep the pipeline of the game they left.

Beetle has the same patches on in the `shared-psx` and `fast-io-*` acceptance
suites, so those compare them.

### Widescreen

The console draws as many pixels as ever, and the frontend shows them wider.
The GTE projects vertices closer to the middle by as much (`Gte::project`), so
more fits at the sides. That changes what a game reads back, so unlike the
enhanced pictures this can change how a game runs.

- A game's patch keeps a word that says whether the picture is one to widen.
  The GTE looks at it for each projection. The patch also narrows the game's 2D,
  in drawing lists of its own.
- Those lists are in the memory of patches. The GPU's DMA follows them there and
  takes no time for it, nor does the GPU for drawing them.
- Without a patch, the GTE always projects that way, if the player asks for it.
- The scale is a setting, not part of a state, so states move between shapes.

### Draw distance

A patch draws what the game leaves out for being far, from lists in the memory
of patches. Like all patches it takes no time, so games keep their pace.

- Wipeout's far scenery goes through the GPU as the game's own does, so there
  the GPU draws eight times as fast (`Needs::gpu_shift`).
- States keep those lists whether the patch is on or not. That adds about
  200 KiB to both Ridge Racers' and 520 KiB to Wipeout's and Burning Road's.

## Design for branching from day one

Use a versioned, content- and configuration-bound state layout. Each device
owns its continuation data: pipeline and partial commands, pending transfers,
FIFO contents, clocks, IRQs, decoder histories and any retained output needed
to repeat a frame. As in GB `docs/save-states.md` and SNES `src/state`, stage
and validate before committing. Check cross-device invariants, not just field
sizes. Reject incompatible or malformed states without touching live memory,
card bytes or host-visible RAM mappings. Reconstruct derived caches; never
serialize handles, pointers, profiler counters or decompressed media caches.

State-only restore preserves the current host-owned card. Full branch replay
also restores the captured card bytes. Reset, power-on, eject/unload and fresh
load are separate operations. A serial write must commit exactly once even
when a checkpoint bisects it. Test alternate futures from the same checkpoint
and compare the selected continuation to uninterrupted execution, including
subsequent state, not just the first matching picture.

## Diagnosability and performance

Use opt-in transaction traces keyed by guest tick, PC, logical and physical
address, bus master, stalls, IRQ changes and queue depth. Observe committed
writes, not just attempted stores. Reuse Retroflux tracing, state layout and
profiling tools. Keep normal execution free of per-access formatting and
unbounded logs. A trace must not consume a FIFO or change event order.

Keep a conservative execution mode for differential tests. Borrow the GBA
batched-versus-deadline technique: compare different chunk sizes around DMA,
scanout and sound edges with cold and warm caches. Only batch work until the
next observable dependency. Profile representative workloads before adding
special cases; do not introduce host-thread scheduling into guest ordering.
