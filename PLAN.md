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

Follow Game Boy's `src/machine.rs` / `src/sdk.rs` split. One instance owns
all mutable hardware. Adapters do not run clocks, pace the disc, reset the
machine between frames or maintain shadow RAM. Make bus transactions and
lines explicit. Prefer concrete device state and narrow methods over a global
mutable context, shared locks or a generic graph of callbacks. Neither a
CPU instruction nor a DMA transfer may bypass a device's register semantics.

### Separate media from the drive

The host verifies and opens a self-contained CHD. Native and full-path export
loads should converge on a bounded read-only sector interface exposing track
layout, absolute positions, sector type, data and audio. The backend owns
file access, decompression and expendable hunk caches. It must not decide
when bytes arrive. A warm cache, a slow read and a reopened file must produce
the same guest timeline for identical media. Reject missing tracks, parent
dependencies, unsupported layouts and short reads explicitly. No path-based
identity, whole-disc copy per restore or synthetic zero sectors on I/O error.

The emulated drive owns location, seek, command and response queues,
interrupt acknowledgement, sector deadlines, data FIFO, XA history and CD-DA
position. Model CPU and DMA reads from the same FIFO. Separate a guest-visible
disc error from a host failure to supply the pinned bytes. Keep BIOS and disc
immutable; bind snapshots to both identities, not file handles. A host media
API change belongs in the shared SDK, not a private second emulator in the
export. Preserve byte-backed cartridge loading for existing cores.

**SDK gap:** neither the starter SDK nor the recording Lab revision provides
this complete path. Opt in to full-path delivery per core, stream the same
whole-image identity through both adapters and supply firmware separately.
Native workload v1 cannot carry firmware; `bench:suite` is not a PSX parity
runner. Use an adapter integration test supplying the same verified media,
BIOS and recorded pad samples directly until workloads can express both.
Never benchmark a BIOS-free substitute as the acceptance workload.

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
