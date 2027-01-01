//! Stock NTSC-U power-on, CPU bus and device deadlines.

#[cfg(test)]
pub(crate) mod adapter_tests;
mod devices;
mod discs;
mod link;
mod patches;
mod state;
#[cfg(feature = "timing-controls")]
pub(crate) mod timing;
use crate::bus::{Interrupts, Memory, mask};
use crate::cpu::{Bus, Compiled, Cpu, PatchRun, Recompiler};
use crate::dma::Dma;
use crate::frontio::{FrontIo, Socket2};
use crate::gpu::{Geometry, Settings};
#[cfg(test)]
use crate::media::ChdDisc;
use crate::media::DiscImage;
use crate::patch::{Patches, port};
use crate::precision::{Move, Tag, Tracker};
use crate::spu::CYCLES_PER_SAMPLE;
use crate::timers::Timers;
use crate::widescreen::Squeeze;
use devices::Devices;
use retroflux_recompiler::CodeMap;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::io;

/// The longest that loose timing goes on beside the picture decoder.
const DECODER_WINDOW: u32 = 2048;

/// All mutable console state belongs to one instance.
pub struct System {
    cpu: Cpu,
    // Derived from RAM. Never part of a state.
    recompiler: Option<Recompiler>,
    bus: SystemBus,
    patches: Patches,
    // Only standalone run_frame callers retain audio for later inspection.
    // The SDK borrows the SPU batch directly and never allocates this buffer.
    audio: Vec<[i16; 2]>,
    // FrontIO_UpdateInput fills the buffer that input_update reads next frame.
    motor_output: [[u8; 2]; 2],
}

struct SystemBus {
    devices: Devices,
    discs: Vec<DiscImage>,
    selected: u8,
    open_empty: bool,
    interrupts: Interrupts,
    serial: FrontIo,
    link: link::Link,
    timers: Timers,
    dma: Dma,
    dma_elapsed: u32,
    /// Of the drive, which also clocks the sound, and DMA: whether the drive
    /// was scheduled last. As in Beetle, it then goes first on a shared clock.
    drive_first: bool,
    /// Whether patches may have sectors without waiting for the drive.
    fast_io: bool,
    squeeze: Squeeze,
    /// While a patch runs.
    patch_run: PatchRun,
}

impl System {
    /// Power up at the CPU reset vector with an empty formatted card.
    ///
    /// # Errors
    /// Rejects unknown or damaged firmware before executing any instructions.
    pub fn power(name: &str, bios: &[u8]) -> Result<Self, &'static str> {
        Ok(Self::from_memory(Memory::new(name, bios)?))
    }

    fn from_memory(memory: Memory) -> Self {
        Self::configured(memory, Socket2::default())
    }

    fn configured(memory: Memory, socket2: Socket2) -> Self {
        let mut timers = Timers::default();
        timers.set_vblank(true);
        Self {
            cpu: Cpu::default(),
            recompiler: None,
            bus: SystemBus {
                devices: Devices::new(memory),
                interrupts: Interrupts::default(),
                serial: FrontIo::new(socket2),
                link: link::Link::default(),
                timers,
                dma: Dma::default(),
                dma_elapsed: 0,
                drive_first: false,
                fast_io: false,
                squeeze: Squeeze::Never,
                patch_run: PatchRun::default(),
                discs: Vec::new(),
                selected: 0,
                open_empty: false,
            },
            patches: Patches::default(),
            audio: Vec::new(),
            motor_output: [[0; 2]; 2],
        }
    }

    /// Mount one disc for the lifetime of this console.
    ///
    /// # Errors
    /// Fails if firmware validation or initial media access fails.
    pub fn load(name: &str, bios: &[u8], disc: impl Into<DiscImage>) -> io::Result<Self> {
        let mut disc = disc.into();
        disc.read_sector(0).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot read PlayStation sector 0: {e}"))
        })?;
        Self::load_configured(name, bios, vec![disc], Socket2::default())
    }

    pub(crate) fn load_configured(
        name: &str,
        bios: &[u8],
        discs: Vec<DiscImage>,
        socket2: Socket2,
    ) -> io::Result<Self> {
        let mut system =
            Self::configured(Memory::new(name, bios).map_err(io::Error::other)?, socket2);
        system.bus.discs = discs;
        Ok(system)
    }

    /// Run the CPU as generated code, where the host allows it. That is much
    /// faster. Returns whether it is on. Geometry correction and lab timing
    /// nudges require the interpreter.
    pub fn recompile(&mut self, on: bool) -> bool {
        #[cfg(feature = "timing-controls")]
        let on = on && !self.cpu.issue_cost.changed() && !self.gpu().draw_cost.changed();
        if self.recompiler.is_some() {
            let memory = &self.bus.devices.memory;
            self.cpu.recall_cache(|address| memory.read(address, 4));
        }
        self.recompiler = (on && !self.follows_vertices())
            .then(|| Recompiler::new(self.bus.devices.memory.has_patches()))
            .flatten();
        let on = self.recompiler.is_some();
        self.bus.devices.memory.follow_code(on);
        self.bus.devices.gpu.set_loose(on);
        self.cpu.note_cache();
        on
    }

    pub(crate) fn follows_vertices(&self) -> bool {
        self.bus.devices.tracker.is_some()
    }

    // Guest memory was replaced behind the recompiler's back.
    fn restart_recompiler(&mut self) {
        if let (Some(recompiler), Some(map)) =
            (&mut self.recompiler, self.bus.devices.memory.code_map())
        {
            recompiler.clear(map);
            self.cpu.note_cache();
        }
    }

    /// Reset guest hardware without replacing media, RAM mappings or card bytes.
    pub fn reset(&mut self) {
        self.cpu.adopt(Cpu::default());
        self.audio.clear();
        self.motor_output = [[0; 2]; 2];
        let bus = &mut self.bus;
        bus.devices.memory.reset();
        self.patches.mount(&mut bus.devices.memory);
        bus.link = link::Link::default();
        bus.devices.gpu.reset();
        if let Some(tracker) = &mut bus.devices.tracker {
            tracker.clear();
        }
        bus.devices.spu = Default::default();
        bus.devices.mdec = Default::default();
        bus.devices.cd.power();
        bus.interrupts = Default::default();
        bus.serial.reset();
        bus.timers = Timers::default();
        bus.timers.set_vblank(true);
        bus.dma = Default::default();
        bus.dma_elapsed = 0;
        bus.drive_first = false;
        self.restart_recompiler();
    }

    #[cfg(feature = "diagnostics")]
    pub(crate) fn watch(&mut self) -> &mut Option<retroflux_trace::watch::Watch> {
        &mut self.bus.devices.watch
    }

    /// Non-consuming CPU inspection.
    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }
    /// System memory without the bus mirrors.
    pub fn ram(&self) -> &[u8] {
        self.bus.devices.memory.ram()
    }
    /// Nonvolatile card bytes in slot order.
    pub fn card(&self) -> &[u8] {
        self.bus.serial.card()
    }
    /// How often a program has written to a card.
    pub(crate) fn card_changes(&self) -> u64 {
        self.bus.serial.card_changes()
    }
    /// Import a host card before the next serial transfer.
    pub fn card_mut(&mut self) -> &mut [u8] {
        self.bus.serial.card_mut()
    }
    /// Last completed display and its dimensions.
    pub fn frame(&self) -> (Cow<'_, [u32]>, usize, usize) {
        self.bus.devices.gpu.frame()
    }
    /// Draw an additional, enhanced picture. The console itself, including
    /// its RAM and save states, does not change. But generated code does not
    /// follow vertices, so correcting geometry turns the recompiler off.
    pub(crate) fn enhance(&mut self, settings: Settings) {
        if settings.geometry != Geometry::Console && self.recompiler.is_some() {
            self.recompile(false);
        }
        let devices = &mut self.bus.devices;
        devices.tracker = (settings.geometry != Geometry::Console).then(Tracker::default);
        devices.gpu.enhance_picture(settings);
    }
    pub(crate) fn gpu(&self) -> &crate::gpu::Gpu {
        &self.bus.devices.gpu
    }
    #[cfg(feature = "hardware")]
    pub(crate) fn gpu_mut(&mut self) -> &mut crate::gpu::Gpu {
        &mut self.bus.devices.gpu
    }
    /// Last completed display from the enhanced renderer, if one is enabled.
    pub(crate) fn picture(&self) -> crate::gpu::Picture<'_> {
        self.bus.devices.gpu.picture()
    }
    /// Largest enhanced picture dimensions relative to the console's.
    pub fn video_scale(&self) -> u32 {
        self.bus.devices.gpu.video_scale()
    }
    /// Presentation metadata can change without a pixel dimension change.
    pub fn display_timing(&self) -> (u32, bool) {
        let gpu = &self.bus.devices.gpu;
        (gpu.crop_clocks(), gpu.timing_interlaced())
    }

    /// Stereo sample pairs produced by the last frame.
    pub fn audio(&self) -> &[[i16; 2]] {
        &self.audio
    }

    /// Execute until display publication, not a rounded CPU cycle quota.
    ///
    /// # Errors
    /// Propagates host media failures and a stalled raster.
    pub fn run_frame(&mut self, buttons: u16) -> io::Result<()> {
        self.run_pads([buttons, 0])?;
        self.bus.devices.spu.drain_frame(&mut self.audio);
        Ok(())
    }

    pub(crate) fn motor_output(&self, port: usize) -> Option<[u8; 2]> {
        self.bus
            .serial
            .dualshock(port)
            .then(|| self.motor_output[port])
    }

    pub(crate) fn controllers(&mut self) -> &mut FrontIo {
        &mut self.bus.serial
    }

    pub(crate) fn drain_audio<T>(&mut self, write: impl FnOnce(&[[i16; 2]]) -> T) -> T {
        self.bus.devices.spu.drain_batch(write)
    }

    pub(crate) fn run_pads(&mut self, buttons: [u16; 2]) -> io::Result<()> {
        self.patches
            .sync(&mut self.bus.devices.memory, &mut self.cpu);
        let devices = &mut self.bus.devices;
        let shift = self.patches.gpu_shift(&devices.memory);
        devices.gpu.speed_up(shift);
        // The frontend and save states expect the canvas in its place.
        self.bus.devices.gpu.lend();
        let result = self.run_frame_events(buttons);
        self.bus.devices.gpu.settle();
        result
    }

    fn run_frame_events(&mut self, buttons: [u16; 2]) -> io::Result<()> {
        self.motor_output = [0, 1].map(|port| self.bus.serial.motors(port));
        self.bus.serial.set_buttons(buttons[0]);
        self.bus.serial.set_second_buttons(buttons[1]);
        let start = self.bus.devices.gpu.frame_count();
        let frame_start = self.cpu.cycles();
        let limit = frame_start + 3_000_000;
        while self.bus.devices.gpu.frame_count() == start {
            self.execute(true)?;
            if self.cpu.cycles() >= limit {
                return Err(io::Error::other("display deadline exceeded"));
            }
        }
        // Beetle forces outstanding device work before exposing frame RAM.
        self.bus.service_dma();
        self.bus
            .serial
            .finish_frame((self.cpu.cycles() - frame_start) as u32);
        self.bus.devices.gpu.rephase_draw();
        self.bus.sample_lines();
        Ok(())
    }

    /// Issue one instruction or perform a halted fetch during DMA.
    ///
    /// # Errors
    /// Fails when the mounted media cannot supply requested sectors.
    pub fn step(&mut self) -> io::Result<()> {
        self.execute(false)
    }

    fn execute(&mut self, batch: bool) -> io::Result<()> {
        if self.bus.devices.tracker.is_some() {
            self.execute_with::<true>(batch)
        } else {
            self.execute_with::<false>(batch)
        }
    }

    fn execute_with<const TRACKED: bool>(&mut self, batch: bool) -> io::Result<()> {
        let before = self.cpu.cycles();
        let bus = &mut self.bus;
        let mut port = CpuPort::<TRACKED> {
            bus,
            accessed: false,
            scheduled: 0,
            now: before,
            vertex: None,
            result: Ok(()),
        };
        if port.bus.dma.cpu_halted(&port.bus.devices) {
            let until_event = if port.bus.devices.gpu.loose() {
                port.bus.cpu_window()
            } else {
                port.bus.next_event()
            };
            port.scheduled = until_event;
            if self.recompiler.is_some() {
                self.cpu.stall(until_event);
            } else {
                self.cpu.halt_fetch(&mut port, until_event);
            }
            #[cfg(feature = "profile")]
            crate::profile::add(
                crate::profile::Counter::SystemDmaHaltCycles,
                self.cpu.cycles() - before,
            );
        } else {
            self.cpu
                .set_dma_cycle_steal(port.bus.dma.cycle_steal(&port.bus.devices));
            self.cpu.set_irq(port.bus.interrupts.pending());
            // Writes and consuming reads can change the next deadline or IRQ level.
            // Only the poll proof may cross an unchanged CD bank selection.
            // Generated code writes past a watch.
            #[cfg(feature = "diagnostics")]
            let batch = batch && (self.recompiler.is_none() || port.bus.devices.watch.is_none());
            // Dots arrive at the end of a window, which only loose timing allows.
            let loose = port.bus.devices.gpu.loose();
            if batch && (loose || !port.bus.timers.dot_clock_active()) {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::SystemBatches, 1);
                port.scheduled = port.bus.cpu_window();
                #[cfg(feature = "profile")]
                crate::profile::add(
                    crate::profile::Counter::SystemBatchWindowCycles,
                    u64::from(port.scheduled),
                );
                let deadline = before + u64::from(port.scheduled);
                if let Some(recompiler) = &mut self.recompiler {
                    if port.scheduled >= 256 {
                        let window = port.poll_window();
                        self.cpu.seek_drive_poll(&mut port, deadline, window);
                    }
                    recompiler.run(&mut self.cpu, &mut port, deadline);
                } else {
                    if port.scheduled >= 64 {
                        let window = port.poll_window();
                        self.cpu.seek_poll(&mut port, deadline, window);
                    }
                    while self.cpu.cycles() < deadline && !port.accessed {
                        self.cpu.run_chunk(&mut port, deadline);
                    }
                }
                #[cfg(feature = "profile")]
                {
                    crate::profile::add(
                        crate::profile::Counter::SystemBatchCycles,
                        self.cpu.cycles() - before,
                    );
                    if port.accessed {
                        crate::profile::add(crate::profile::Counter::SystemBatchAccessExits, 1);
                    }
                }
            } else {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::SystemSingleSteps, 1);
                if self.recompiler.is_some() {
                    self.cpu.step_by_lines(&mut port);
                } else {
                    self.cpu.step(&mut port);
                }
            }
        }
        port.result?;
        // The CPU normally runs straight to this event. Reuse the deadline
        // unless a device transaction changed it, then handle any overshoot.
        let elapsed = (self.cpu.cycles() - port.now) as u32;
        // An uncached DMA hold can finish its fetch before the event.
        let first = elapsed.min(port.scheduled);
        if first != 0 {
            port.bus.advance_step(first)?;
        }
        port.bus.advance(elapsed - first)
    }
}

impl SystemBus {
    fn sample_lines(&mut self) {
        let pulses = self.timers.take_irqs();
        let levels = (u16::from(self.devices.gpu.irq_pending()) << 1)
            | (u16::from(self.devices.cd.irq()) << 2)
            | (u16::from(self.dma.irq()) << 3)
            | (u16::from(self.serial.irq()) << 7)
            | (u16::from(self.link.irq) << 8)
            | (u16::from(self.devices.spu.irq_asserted()) << 9);
        // Latch rising edges together, then lower pulses and inactive
        // device lines. Vblank is driven separately by the scan transition.
        const DEVICE_LINES: u16 = (0b111 << 7) | (0b111 << 1);
        self.interrupts.set(pulses | levels, true);
        self.interrupts
            .set(pulses | (DEVICE_LINES & !levels), false);
    }

    // Inert GPU/DMA service ticks cannot affect CPU-visible state. Keep
    // the normal grid if the decoder can run, or a timer can wrap: target
    // and carry handling on a single large increment is order-sensitive.
    fn cpu_window(&self) -> u32 {
        let d = &self.devices;
        if d.gpu.loose() {
            return self.loose_window();
        }
        let quiet = d.gpu.quiet_clocks();
        if quiet >= 128 && (self.dma.idle() || self.dma.waiting_for_gpu(d)) && d.mdec.is_blocked() {
            // Preserve real timer edges, not the periodic service cap. With
            // idle DMA and SPU IRQs off, audio can mix all due samples at once
            // unless CD input can change. At a coincident edge CD runs first.
            let mut window = self
                .timers
                .irq_deadline()
                .min(self.serial_deadline())
                .min(d.gpu.scan_deadline())
                .min(quiet);
            let cd = d.cd.next_event().unwrap_or(u32::MAX);
            if d.spu.irq_enabled() || cd <= window {
                window = window.min(d.spu.cycles_until_sample()).min(cd);
            }
            if window < self.timers.quiet_limit() {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::SystemQuietWindows, 1);
                return window;
            }
        }
        self.next_event()
    }

    // Generated code is slow to enter and leave, so only stop it for what a
    // program could notice. Drawing and transfers have run ahead already.
    fn loose_window(&self) -> u32 {
        let d = &self.devices;
        let decoding = self.decodes_loosely();
        let window = if !decoding {
            self.dma.quiet_clocks(self.dma_elapsed, false, d)
        } else if self.dma.cpu_halted(d) {
            // The CPU goes on as soon as the transfer lets it.
            0
        } else {
            self.dma
                .quiet_clocks(self.dma_elapsed, true, d)
                .min(DECODER_WINDOW)
        };
        let window = window
            .min(self.timers.irq_deadline())
            .min(self.timers.dot_deadline())
            // A counter must not wrap and reach its target in one step.
            .min(self.timers.loose_limit() - 1)
            .min(self.serial_deadline())
            .min(if self.timers.follows_lines() {
                d.gpu.scan_deadline()
            } else {
                d.gpu.picture_deadline()
            })
            .min(d.cd.next_event().unwrap_or(u32::MAX))
            .min(if d.spu.irq_enabled() {
                d.spu.cycles_until_sample()
            } else {
                u32::MAX
            });
        if window == 0 {
            self.next_event()
        } else {
            window
        }
    }

    fn next_event(&self) -> u32 {
        let d = &self.devices;
        (d.gpu.cycles_until_event() as u32)
            .min(self.dma.next_event_in() - self.dma_elapsed)
            .min(self.device_deadline())
    }

    fn serial_deadline(&self) -> u32 {
        self.link
            .next_event()
            .min(self.serial.next_event().unwrap_or(u32::MAX))
    }

    fn device_deadline(&self) -> u32 {
        let d = &self.devices;
        self.timers
            .next_event_in()
            .min(self.serial_deadline())
            .min(d.spu.cycles_until_sample())
            .min(d.cd.next_event().unwrap_or(u32::MAX))
    }

    fn advance(&mut self, mut elapsed: u32) -> io::Result<()> {
        while elapsed > 0 {
            let step = elapsed.min(self.next_event());
            debug_assert!(step > 0);
            elapsed -= step;
            self.advance_step(step)?;
        }
        Ok(())
    }

    fn advance_step(&mut self, step: u32) -> io::Result<()> {
        self.timers.advance(step);
        self.advance_peripherals(step)
    }

    /// Follow the order of the drive and DMA over a step. Returns whether both
    /// are due at its end, with DMA first.
    fn order_events(&mut self, step: u32) -> bool {
        const GRID: u32 = 128;
        let d = &self.devices;
        // Loose transfers have run ahead already.
        if d.gpu.loose() {
            return false;
        }
        let service = self.dma.next_event_in() - self.dma_elapsed;
        let sample = d.spu.cycles_until_sample();
        // Only idle DMA and mixing let a step pass their events.
        if service.min(sample) < step {
            let last = |first: u32, period: u32| {
                (first < step).then(|| first + (step - 1 - first) / period * period)
            };
            let served = last(service, GRID);
            let sampled = last(sample, CYCLES_PER_SAMPLE);
            self.drive_first = if served == sampled {
                // Any service in between came after the last sample.
                served != Some(service) || !self.drive_first
            } else {
                sampled > served
            };
        }
        let serves = step >= service && (step - service).is_multiple_of(GRID);
        let drives = d.cd.next_event() == Some(step)
            || (step >= sample && (step - sample).is_multiple_of(CYCLES_PER_SAMPLE));
        let dma_first = serves && drives && !self.drive_first;
        if serves || drives {
            // Whichever goes last is scheduled last.
            self.drive_first = drives && (!serves || dma_first);
        }
        dma_first
    }

    /// When the drive or the sound is due next.
    fn drive_deadline(&self) -> u32 {
        let d = &self.devices;
        d.spu
            .cycles_until_sample()
            .min(d.cd.next_event().unwrap_or(u32::MAX))
    }

    fn write_drive(&mut self, address: u32, value: u8) {
        let before = self.drive_deadline();
        self.devices.cd.write(address, value);
        // An event that moves goes behind those on its new clock if that is
        // sooner, and ahead of them if it is later.
        match self.drive_deadline().cmp(&before) {
            Ordering::Less => self.drive_first = false,
            Ordering::Equal => (),
            Ordering::Greater => self.drive_first = true,
        }
    }

    fn advance_peripherals(&mut self, step: u32) -> io::Result<()> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::SystemPeripheralSteps, 1);
        let dma_first = self.order_events(step);
        let dots = self.devices.gpu.dot_clocks();
        let blank = self.devices.gpu.hblank();
        let mut gpu_step = step;
        let decodes = self.decodes_loosely();
        if decodes {
            self.devices.gpu.advance(u64::from(step));
            gpu_step = 0;
            self.run_decoder(step);
        } else if self.dma_elapsed + step > self.dma.next_event_in() {
            // Even stalled DMA services GPU credits. Only the last service
            // matters while the FIFO cannot progress; retain its exact phase.
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::SystemIdleDmaSpans, 1);
            let service = self.dma.idle_service(self.dma_elapsed + step);
            let before = service - self.dma_elapsed;
            self.devices.gpu.advance(u64::from(before));
            self.dma_elapsed = service;
            self.service_dma();
            gpu_step -= before;
        }
        let d = &mut self.devices;
        d.gpu.advance(u64::from(gpu_step));
        self.timers
            .add_dot_clocks((d.gpu.dot_clocks() - dots) as u32);
        let retraces = d.gpu.take_retraces();
        // With loose timing, whole lines may have passed.
        if blank != d.gpu.hblank() || retraces != 0 {
            self.timers.set_hretrace(d.gpu.hblank());
            self.timers.clock_hretrace(retraces);
            self.timers.set_vblank(d.gpu.vblank());
            self.interrupts.set(1, d.gpu.vblank());
        }
        if dma_first {
            self.finish_transfers(step, gpu_step);
        }
        let d = &mut self.devices;
        // On the same clock the drive comes before the sound. But a new sector must find
        // that the last one has been played, and with loose timing many samples
        // can be due before it.
        let before = if d.gpu.loose() { step - 1 } else { 0 };
        d.spu.advance_with_cd(before, || d.cd.audio_sample());
        if let Some(disc) = self.discs.get_mut(usize::from(self.selected)) {
            d.cd.advance_step(step, disc)?;
        }
        d.spu.advance_with_cd(step - before, || d.cd.audio_sample());
        if decodes {
            // The decoder and its transfers have run already.
            self.dma_elapsed += gpu_step;
        } else if !dma_first {
            self.finish_transfers(step, gpu_step);
        }
        self.serial.advance(step);
        self.link.advance(step);
        self.sample_lines();
        Ok(())
    }

    fn finish_transfers(&mut self, step: u32, gpu_step: u32) {
        self.devices.mdec.advance(step);
        self.dma_elapsed += gpu_step;
        if self.dma_elapsed == self.dma.next_event_in() {
            self.service_dma();
        }
    }

    fn decodes_loosely(&self) -> bool {
        self.devices.gpu.loose() && !self.devices.mdec.is_blocked()
    }

    // The decoder and its transfers wait for each other every few words, but
    // nothing else has to stop for that.
    fn run_decoder(&mut self, mut clocks: u32) {
        self.service_dma();
        while clocks != 0 {
            let step = clocks.min(self.dma.next_event_in());
            clocks -= step;
            self.devices.mdec.advance(step);
            self.dma.advance(step, &mut self.devices);
        }
    }

    fn service_dma(&mut self) {
        self.devices.gpu.service_draw();
        self.dma
            .advance(std::mem::take(&mut self.dma_elapsed), &mut self.devices);
    }
}

// The CPU can retire an instruction after its device access. Keep the cursor
// local so a checkpoint never contains a second copy of the machine clock.
struct CpuPort<'a, const TRACKED: bool> {
    bus: &'a mut SystemBus,
    now: u64,
    accessed: bool,
    scheduled: u32,
    // Beside the word that the CPU is storing to GP0. DMA can send words of
    // its own before that arrives.
    vertex: Option<Tag>,
    result: io::Result<()>,
}

impl<const TRACKED: bool> CpuPort<'_, TRACKED> {
    fn poll_window(&self) -> crate::cpu::PollWindow {
        let devices = &self.bus.devices;
        crate::cpu::PollWindow {
            scanlines: self.bus.timers.counts_scanlines(),
            gpu_status: devices.gpu.status_stable_until_event(),
            cd_bank: devices.cd.peek(0) & 3,
            loose: devices.gpu.loose(),
        }
    }

    /// Whether loose timing allows to leave the devices where they are.
    fn is_passive(&self, cycle: u64) -> bool {
        self.bus.devices.gpu.loose()
            && !self.accessed
            && self.result.is_ok()
            && cycle - self.now < u64::from(self.scheduled)
    }
}

impl<const TRACKED: bool> crate::cpu::BatchBus for CpuPort<'_, TRACKED> {
    fn accessed(&self) -> bool {
        self.accessed
    }
}

impl<const TRACKED: bool> Compiled for CpuPort<'_, TRACKED> {
    #[inline(always)]
    fn parts(&mut self) -> ([&mut [u8]; 3], Option<&mut CodeMap>) {
        self.bus.devices.memory.parts()
    }

    fn now(&self) -> u64 {
        self.now
    }
}

impl<const TRACKED: bool> Bus for CpuPort<'_, TRACKED> {
    const TRACKS_VERTICES: bool = TRACKED;

    #[inline(always)]
    fn patch_run(&mut self) -> Option<&mut PatchRun> {
        let has_patches = self.bus.devices.memory.has_patches();
        has_patches.then_some(&mut self.bus.patch_run)
    }

    #[inline(always)]
    fn squeeze(&self) -> u32 {
        let memory = &self.bus.devices.memory;
        self.bus.squeeze.now(|word| memory.read(word, 4))
    }

    fn project_vertex(&mut self, tag: Tag) {
        if let Some(tracker) = &mut self.bus.devices.tracker {
            tracker.project(tag);
        }
    }

    #[inline(always)]
    fn follow_vertex(&mut self, step: Move) {
        if let Some(tracker) = &mut self.bus.devices.tracker {
            tracker.track(step, &mut self.vertex);
        }
    }

    #[cfg(feature = "diagnostics")]
    fn write_ram(&mut self, physical: u32, logical: u32, pc: u32, width: u32, value: u32) {
        if self.result.is_ok() {
            self.bus
                .devices
                .write_ram(physical, logical, Some(pc), width, value);
        }
    }

    #[inline(never)]
    fn read_device(&mut self, cycle: u64, address: u32, width: u32) -> u32 {
        // Beetle PSX dma.c, DMA_ReadFree. A patch has channels of its own for
        // the GPU and its lists, which none of ours use. So they are idle, and
        // what the game sends to the GPU does not show.
        if self.bus.patch_run.clock.is_some() && matches!(address & !15, 0x1f80_10a0 | 0x1f80_10e0)
        {
            return 0;
        }
        let cycle = self.bus.patch_run.clock.unwrap_or(cycle);
        // A scheduled window excludes DMA transfers, GPU command issue and
        // scan edges in its interior. Only defer clocks for passive reads
        // whose value is invariant throughout that interval.
        let elapsed = (cycle - self.now) as u32;
        if !self.accessed && elapsed < self.scheduled {
            match address {
                // Beetle 0e58788 FrontIO_Read only observes STATUS. The
                // transfer and both ACK edges bound the window; cycle here
                // already includes the serial wait. DATA still consumes.
                0x1f80_1044 => return self.bus.serial.read(address, width),
                // IRQ_Read observes the latch or mask. No source can rise
                // before this deadline. Sample any pending lines from a
                // restored state just as advancing to the read would.
                0x1f80_1070..=0x1f80_1077 => {
                    if address < 0x1f80_1074 && elapsed != 0 {
                        self.bus.sample_lines();
                    }
                    return self.bus.interrupts.read(address) & mask(width);
                }
                // The picture decoder keeps its transfers going in between.
                0x1f80_1080..=0x1f80_10ff if !self.bus.decodes_loosely() => {
                    return self.bus.dma.read(address) & mask(width);
                }
                0x1f80_1814..=0x1f80_1817
                    if self.bus.devices.gpu.status_stable_until_event()
                        && elapsed < self.bus.devices.gpu.scan_deadline() =>
                {
                    return self.bus.devices.gpu.read(address) & mask(width);
                }
                // Whether the drive has answered. Only its own events, which
                // end the window, change that.
                0x1f80_1800 | 0x1f80_1803 if self.is_passive(cycle) => {
                    return self.bus.read(address, width);
                }
                // Timer reads include an additional cycle before the sample.
                0x1f80_1110..=0x1f80_1113
                    if elapsed + 1 < self.scheduled
                        && elapsed + 1 < self.bus.devices.gpu.scan_deadline() =>
                {
                    if let Some(count) = self.bus.timers.scanline_count() {
                        return (count >> (8 * (address & 3))) & mask(width);
                    }
                }
                _ => {}
            }
        }
        self.synchronize(cycle);
        self.read(address, width)
    }

    // Which bank of the drive's registers to look at changes nothing else.
    // Programs select one before each look while they wait for an answer.
    // Neither does part of a command for the GPU, and some programs send all of
    // them this way. A transfer to the GPU would see that it waits.
    #[inline]
    fn write_quietly(&mut self, cycle: u64, address: u32, value: u32) -> bool {
        let cycle = self.bus.patch_run.clock.unwrap_or(cycle);
        if !self.is_passive(cycle) {
            return false;
        }
        match address {
            0x1f80_1800 => self.bus.devices.cd.write(address, value as u8),
            0x1f80_1810 if !self.bus.dma.gpu_busy() && self.bus.devices.gpu.would_queue(value) => {
                if TRACKED && let Some(tag) = self.vertex.take() {
                    self.bus.devices.gpu.tag(tag);
                }
                self.bus.devices.gpu.write(address, value);
            }
            _ => return false,
        }
        true
    }

    #[inline(never)]
    fn synchronize(&mut self, cycle: u64) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::SystemSynchronizations, 1);
        let cycle = self.bus.patch_run.clock.unwrap_or(cycle);
        self.accessed = true;
        if self.result.is_ok() {
            let elapsed = (cycle - self.now) as u32;
            // A dispatch strictly before the next edge is still inside the
            // proven CPU window. Keep the remainder until we know the register.
            self.result = if elapsed < self.scheduled {
                self.scheduled -= elapsed;
                if elapsed == 0 {
                    Ok(())
                } else {
                    self.bus.advance_step(elapsed)
                }
            } else {
                self.scheduled = 0;
                self.bus.advance(elapsed)
            };
            self.now = cycle;
        }
    }

    #[inline]
    fn ram_line(&mut self, address: u32) -> Option<[u32; 4]> {
        if address >= 0x80_0000 || self.result.is_err() {
            return None;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::BusRamReads,
            4 - u64::from(address >> 2 & 3),
        );
        Some(self.bus.devices.memory.ram_line(address))
    }

    #[inline(always)]
    fn read(&mut self, address: u32, width: u32) -> u32 {
        if self.result.is_err() {
            return 0;
        }
        // Fetches and normal data reads never need the device decoder.
        if !(0x1f80_1000..0x1fc0_0000).contains(&address) {
            return self.bus.devices.memory.read(address, width);
        }
        // Beetle 0e58788 DMA_ReadGame and the status arm of GPU_ReadGame
        // only observe state. Sample after synchronization (drawing credit
        // can change), but keep issuing up to the original event boundary.
        if self.accessed
            && self.scheduled != 0
            && matches!(address, 0x1f80_1080..=0x1f80_10ff | 0x1f80_1814..=0x1f80_1817)
        {
            self.accessed = false;
            return self.bus.read(address, width);
        }
        // Reading a counter changes no deadline. With loose timing the clock
        // that TIMER_Read adds is not worth stopping for.
        if self.accessed
            && self.scheduled != 0
            && (0x1f80_1100..=0x1f80_113f).contains(&address)
            && self.bus.devices.gpu.loose()
        {
            self.accessed = false;
            return self.bus.read(address, width);
        }
        // A fetch from a device need not have called synchronize().
        self.scheduled = 0;
        if (0x1f80_1100..=0x1f80_113f).contains(&address) && self.bus.patch_run.clock.is_none() {
            // TIMER_Read sees its own clock now, but not coincident GPU edges.
            self.bus.timers.advance(1);
            let value = self.bus.read(address, width);
            self.result = self.bus.advance_peripherals(1);
            self.now += 1;
            return value;
        }
        self.bus.read(address, width)
    }

    #[inline(always)]
    fn write(&mut self, address: u32, width: u32, value: u32) {
        if self.result.is_ok() {
            if address < 0x1f80_1000 {
                self.bus.devices.memory.write(address, width, value);
            } else {
                self.scheduled = 0;
                if TRACKED && let Some(tag) = self.vertex.take() {
                    self.bus.devices.gpu.tag(tag);
                }
                self.bus.write(address, width, value);
            }
        }
    }
}

impl SystemBus {
    fn read(&mut self, address: u32, width: u32) -> u32 {
        let value = match address {
            0x1f80_1040..=0x1f80_104f => self.serial.read(address, width),
            0x1f80_1050..=0x1f80_105f => self.link.read(address),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.read(address),
            0x1f80_1080..=0x1f80_10ff => self.dma.read(address),
            0x1f80_1100..=0x1f80_113f => self.timers.read(address),
            0x1f80_1800..=0x1f80_180f => u32::from(self.devices.cd.read(address)),
            0x1f80_1810..=0x1f80_1817 => self.devices.gpu.read(address),
            0x1f80_1820..=0x1f80_1827 => self.devices.mdec.read(address),
            0x1f80_1c00..=0x1f80_1fff => self.devices.read_spu(address, width),
            port::FREE | port::DISC | port::SPU | port::UNPACK => self.read_port(address),
            _ => return self.devices.memory.read(address, width),
        };
        self.sample_lines();
        value & mask(width)
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        let value = value & mask(width);
        match address {
            0x1f80_1040..=0x1f80_104f => self.serial.write(address, width, value),
            0x1f80_1050..=0x1f80_105f => self.link.write(address, value),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.write(address, value),
            0x1f80_1080..=0x1f80_10ff => {
                self.service_dma();
                self.dma.write(address, value);
                self.service_dma();
            }
            0x1f80_1100..=0x1f80_113f => self.timers.write(address, value),
            0x1f80_1800..=0x1f80_180f => self.write_drive(address, value as u8),
            0x1f80_1810..=0x1f80_1817 => self.devices.gpu.write(address, value),
            0x1f80_1820..=0x1f80_1827 => self.devices.mdec.write(address, value),
            0x1f80_1c00..=0x1f80_1fff => self.devices.write_spu(address, width, value),
            port::FREE | port::DISC | port::SPU | port::UNPACK => self.write_port(address, value),
            _ => return self.devices.memory.write(address, width, value),
        }
        self.sample_lines();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BIOS_NAME;
    use retroflux_state::{Reader, State, Writer};

    #[test]
    fn a_loose_window_spans_lines_that_a_timer_counts() {
        const LINES: u32 = 0x1f80_1110;
        let count = |loose: bool| {
            let mut machine = System::from_memory(Memory::with_program(&[]));
            let bus = &mut machine.bus;
            bus.devices.gpu.set_loose(loose);
            bus.write(LINES + 4, 4, 0x100);
            let window = bus.cpu_window();
            if loose {
                bus.advance_step(20_000).unwrap();
            } else {
                bus.advance(20_000).unwrap();
            }
            (window, bus.read(LINES, 4))
        };
        let (window, lines) = count(true);
        assert!(window > 20_000, "stopped after {window}");
        assert_eq!(lines, count(false).1);
        assert!(lines > 8);
    }

    #[test]
    fn a_loose_window_ends_with_a_line_whose_count_interrupts() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        let bus = &mut machine.bus;
        bus.devices.gpu.set_loose(true);
        bus.write(0x1f80_1118, 4, 5);
        bus.write(0x1f80_1114, 4, 0x110);
        assert!(bus.cpu_window() <= bus.devices.gpu.scan_deadline());
    }

    #[test]
    fn a_loose_window_does_not_shrink_before_a_slow_counter_wraps() {
        const MODE: u32 = 4;
        // By scan line, and every eighth clock.
        for (counter, mode, ticks) in [(0x1f80_1110, 0x100, 3), (0x1f80_1120, 0x200, 200)] {
            let mut machine = System::from_memory(Memory::with_program(&[]));
            let bus = &mut machine.bus;
            bus.devices.gpu.set_loose(true);
            bus.write(counter + MODE, 4, mode);
            bus.write(counter, 4, 0x1_0000 - ticks);
            let (mut windows, mut clocks) = (0, 0);
            while clocks < 10_000 {
                let window = bus.cpu_window();
                bus.advance_step(window).unwrap();
                clocks += window;
                windows += 1;
            }
            assert!(windows < 20, "{windows} windows for {counter:x}");
            assert!(bus.timers.read(counter) < 0x8000);
            assert_ne!(bus.timers.read(counter + MODE) & 0x1000, 0);
        }
    }

    #[test]
    fn loose_timing_decodes_a_picture_without_stopping_everything_else() {
        const OUTPUT: usize = 0x1_0000;
        let decode = |loose: bool| {
            let mut machine = System::from_memory(Memory::with_program(&[]));
            let bus = &mut machine.bus;
            bus.devices.gpu.set_loose(loose);
            bus.advance(1000).unwrap();
            for i in 0..128 {
                // One grey block in each word.
                bus.devices.memory.write(4 * i, 4, 0xfe00_0000 | i);
            }
            for (address, value) in [
                (0x1f80_1824, 0xe000_0000), // reset, with both transfers on
                (0x1f80_1820, 0x3000_0080), // decode 128 words to 8 bits each
                (0x1f80_10f0, 0x88),
                (0x1f80_10f4, 1 << 23 | 1 << 17),
                (0x1f80_1080, 0),
                (0x1f80_1084, 4 << 16 | 32),
                (0x1f80_1088, 0x0100_0201),
                (0x1f80_1090, OUTPUT as u32),
                (0x1f80_1094, 64 << 16 | 32),
                (0x1f80_1098, 0x0100_0200),
            ] {
                bus.write(address, 4, value);
            }
            let (mut clocks, mut windows) = (0, 0);
            while !bus.dma.irq() {
                let window = bus.cpu_window();
                bus.advance_step(window).unwrap();
                clocks += window;
                windows += 1;
                assert!(clocks < 1_000_000, "never decoded");
            }
            let picture = machine.ram()[OUTPUT..OUTPUT + 0x2000].to_vec();
            (picture, clocks, windows)
        };
        let (exact, loose) = (decode(false), decode(true));
        assert!(exact.0.contains(&0x80));
        assert!(loose.0 == exact.0);
        let late = loose.1.abs_diff(exact.1);
        assert!(late <= 256, "{late} clocks off, of {}", exact.1);
        assert!(
            loose.2 * 8 < exact.2,
            "{} windows, not {}",
            loose.2,
            exact.2
        );
    }

    // Decode a picture, and send some words to the sound unit meanwhile.
    fn decoding_beside_sound(loose: bool, words: u32) -> System {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        let bus = &mut machine.bus;
        bus.devices.gpu.set_loose(loose);
        bus.advance(1000).unwrap();
        for i in 0..128 {
            bus.devices.memory.write(4 * i, 4, 0xfe00_0000 | i);
        }
        for (address, value) in [
            (0x1f80_1824, 0xe000_0000), // reset, with both transfers on
            (0x1f80_1820, 0x3000_0080), // decode 128 words
            (0x1f80_10f0, 0x8_0088),
            (0x1f80_10f4, 1 << 23 | 1 << 20),
            (0x1f80_1080, 0),
            (0x1f80_1084, 4 << 16 | 32),
            (0x1f80_1088, 0x0100_0201),
            (0x1f80_1090, 0x1_0000),
            (0x1f80_1094, 64 << 16 | 32),
            (0x1f80_1098, 0x0100_0200),
            (0x1f80_10c0, 0x2_0000),
            (0x1f80_10c4, 4 << 16 | words),
            (0x1f80_10c8, 0x0100_0201),
        ] {
            bus.write(address, 4, value);
        }
        assert!(!bus.devices.mdec.is_blocked());
        machine
    }

    #[test]
    fn another_transfer_interrupts_in_time_while_a_picture_is_being_decoded() {
        for words in [1, 8, 16] {
            let end = |loose: bool| {
                let mut machine = decoding_beside_sound(loose, words);
                let bus = &mut machine.bus;
                let mut clocks = 0;
                while !bus.dma.irq() {
                    let window = bus.cpu_window();
                    bus.advance_step(window).unwrap();
                    clocks += window;
                    assert!(clocks < 1_000_000, "never finished");
                }
                clocks
            };
            let (exact, loose) = (end(false), end(true));
            assert!(loose.abs_diff(exact) <= 128, "{loose}, not {exact}");
        }
    }

    #[test]
    fn a_program_sees_transfers_go_on_while_a_picture_is_being_decoded() {
        let mut machine = decoding_beside_sound(true, 1);
        let bus = &mut machine.bus;
        let scheduled = bus.cpu_window();
        let mut port = CpuPort::<false> {
            bus,
            now: 0,
            accessed: false,
            scheduled: scheduled.max(2000),
            vertex: None,
            result: Ok(()),
        };
        let left = |port: &mut CpuPort<'_, false>, now| port.read_device(now, 0x1f80_1094, 4) >> 16;
        let before = left(&mut port, 10);
        assert!(left(&mut port, 1900) < before, "still {before} blocks");
    }

    #[test]
    fn a_transfer_stops_the_cpu_no_longer_because_a_picture_is_being_decoded() {
        let halted = |loose: bool| {
            let mut machine = System::from_memory(Memory::with_program(&[]));
            let bus = &mut machine.bus;
            bus.devices.gpu.set_loose(loose);
            bus.advance(1000).unwrap();
            for (address, value) in [
                (0x1f80_1824, 0xe000_0000), // reset, with both transfers on
                (0x1f80_1820, 0x3000_0080), // decode 128 words
                (0x1f80_1820, 0xfe00_0000),
                (0x1f80_10f0, 0x0800_0000),
                (0x1f80_10e0, 0x1_0ffc),
                (0x1f80_10e4, 1024), // clear a list of this many entries
                (0x1f80_10e8, 0x1100_0002),
            ] {
                bus.write(address, 4, value);
            }
            assert!(!bus.devices.mdec.is_blocked());
            let mut clocks = 0;
            while bus.dma.cpu_halted(&bus.devices) {
                let window = bus.cpu_window();
                bus.advance_step(window).unwrap();
                clocks += window;
                assert!(clocks < 100_000, "never finished");
            }
            clocks
        };
        let (exact, loose) = (halted(false), halted(true));
        assert!(exact > 900, "{exact}");
        assert!(loose.abs_diff(exact) <= 128, "{loose} clocks, not {exact}");
    }

    #[test]
    fn a_loose_program_can_wait_for_the_drive_without_stopping() {
        let program = [
            0x3c08_1f80, // lui  t0,0x1f80
            0x3409_0001, // ori  t1,zero,1
            0xa100_1800, // sb   zero,0x1800(t0)
            0xa109_1801, // sb   t1,0x1801(t0)     get status
            0xa109_1800, // wait: sb t1,0x1800(t0)
            0x910a_1803, // lbu  t2,0x1803(t0)
            0x0000_0000, // nop
            0x314a_0007, // andi t2,t2,7
            0x1140_fffb, // beq  t2,zero,wait
            0x0000_0000, // nop
            0xac0a_0100, // sw   t2,0x100(zero)
            0xad00_1074, // sw   zero,0x1074(t0)   stop here
            0x1000_ffff, // b    .
            0x0000_0000,
        ];
        let answer = |loose: bool| {
            let mut machine = System::from_memory(Memory::with_program(&program));
            machine.bus.discs = std::mem::take(&mut discs::make([1]).bus.discs);
            if loose && !machine.recompile(true) {
                return None;
            }
            let mut runs = 0;
            while machine.ram()[0x100] == 0 {
                machine.execute(true).unwrap();
                runs += 1;
                assert!(machine.cpu.cycles() < 40_000_000, "no answer");
            }
            Some((machine.ram()[0x100], machine.cpu.cycles(), runs))
        };
        let exact = answer(false).unwrap();
        let Some(loose) = answer(true) else { return };
        assert_eq!(loose.0, exact.0);
        assert!(loose.1.abs_diff(exact.1) < 1000, "{loose:?}, not {exact:?}");
        assert!(loose.2 < 40, "stopped {} times", loose.2);
    }

    #[test]
    fn a_loose_program_can_queue_a_command_without_stopping() {
        // Fill 16 by 1 pixels with a color that counts down, 64 times.
        let program = [
            0x3c08_1f80, // lui  t0,0x1f80
            0x3409_0040, // ori  t1,zero,64
            0x3c0b_0200, // lui  t3,0x200
            0x3c0c_0001, // lui  t4,1
            0x358c_0010, // ori  t4,t4,16
            0x0169_5025, // draw: or t2,t3,t1
            // A block ends with each word, as in a program that calls for it.
            0x1000_0001, // b    .+8
            0xad0a_1810, // sw   t2,0x1810(t0)
            0x1000_0001, // b    .+8
            0xad00_1810, // sw   zero,0x1810(t0)
            0x1000_0001, // b    .+8
            0xad0c_1810, // sw   t4,0x1810(t0)
            0x2529_ffff, // addiu t1,t1,-1
            0x1520_fff7, // bne  t1,zero,draw
            0x0000_0000,
            0xac0c_0100, // sw   t4,0x100(zero)
            0xad00_1074, // sw   zero,0x1074(t0)   stop here
            0x1000_ffff, // b    .
            0x0000_0000,
        ];
        let draw = |loose: bool| {
            let mut machine = System::from_memory(Memory::with_program(&program));
            if loose && !machine.recompile(true) {
                return None;
            }
            let mut runs = 0;
            while machine.ram()[0x100] == 0 {
                machine.execute(true).unwrap();
                runs += 1;
                assert!(machine.cpu.cycles() < 1_000_000, "never done");
            }
            let gpu = &mut machine.bus.devices.gpu;
            gpu.write(0x1f80_1810, 0xc000_0000);
            gpu.write(0x1f80_1810, 0);
            gpu.write(0x1f80_1810, 0x0001_0002);
            gpu.advance(10_000);
            Some((gpu.read(0x1f80_1810), machine.cpu.cycles(), runs))
        };
        let exact = draw(false).unwrap();
        let Some(loose) = draw(true) else { return };
        assert_eq!(loose.0, exact.0);
        assert!(loose.1.abs_diff(exact.1) < 1000, "{loose:?}, not {exact:?}");
        // Once for each command, not for each word.
        assert!(loose.2 < 64 * 2, "stopped {} times", loose.2);
    }

    // Counts at 0x100 how often it went around, from the instruction cache.
    fn cached_loop() -> System {
        let program = [
            0x3c01_fffe, // lui r1,0xfffe
            0x3402_0804, // li  r2,0x804
            0xac22_0130, // sw  r2,0x130(r1) (cache on)
            0x3c03_8000, // lui r3,0x8000
            0x3463_1000, // ori r3,r3,0x1000
            0x0060_0008, // jr  r3
            0,
        ];
        let mut machine = System::from_memory(Memory::with_program(&program));
        let body = [0x2508_0001, 0xac08_0100] // addiu r8,r8,1; sw r8,0x100(zero)
            .into_iter()
            .chain([0x2529_0001; 80])
            .chain([0x0800_0400, 0]); // j 0x1000
        for (at, word) in (0x1000..).step_by(4).zip(body) {
            machine.bus.devices.memory.write(at, 4, word);
        }
        machine
    }

    #[test]
    fn a_saved_state_keeps_what_the_instruction_cache_holds() {
        let count = |machine: &System| machine.bus.devices.memory.read(0x100, 4);
        let mut machine = cached_loop();
        if !machine.recompile(true) {
            return;
        }
        while count(&machine) < 5 {
            machine.execute(true).unwrap();
        }
        let mut state = vec![0; System::STATE_BYTES];
        machine.serialize(&mut state).unwrap();
        let loaded = |recompile| {
            let mut machine = cached_loop();
            machine.recompile(recompile);
            machine.unserialize(&state).unwrap();
            machine
        };

        // In the same mode, nothing at all may differ.
        let go_on = |machine: &mut System| {
            for _ in 0..20 {
                machine.execute(true).unwrap();
            }
            (machine.cpu.cycles(), machine.cpu.pc(), count(machine))
        };
        let mut other = loaded(true);
        assert_eq!(go_on(&mut machine), go_on(&mut other));

        // Once around takes the interpreter as long as when it had run all
        // along, whether the state or the mode changed.
        machine.recompile(false);
        let mut always = cached_loop();
        while count(&always) < 5 {
            always.step().unwrap();
        }
        let around = |machine: &mut System| {
            let at = |machine: &mut System| {
                let before = count(machine);
                while count(machine) == before {
                    machine.step().unwrap();
                }
                machine.cpu.cycles()
            };
            let start = machine.cpu.cycles();
            let (first, second) = (at(machine), at(machine));
            (first - start, second - first)
        };
        let (_, usual) = around(&mut always);
        for mut machine in [loaded(false), machine] {
            let (first, second) = around(&mut machine);
            assert!(first <= usual + 2, "{first} cycles, usually {usual}");
            assert_eq!(second, usual);
        }
    }

    #[test]
    fn disconnected_link_retains_control_and_shifts_without_a_peer() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        let bus = &mut machine.bus;
        let data = 0x1f80_1050;
        bus.write(data + 10, 2, 0x300);
        assert_eq!(bus.read(data + 10, 2), 0x300);
        assert_eq!(bus.read(data, 1), 0xff);
        assert_eq!(bus.read(data + 4, 2), 5);
        bus.write(data, 1, 0xab);
        assert_eq!(bus.read(data + 4, 2), 0);
        bus.write(data + 10, 2, 0x401);
        bus.write(data, 1, 0xcd);
        bus.advance(55).unwrap();
        let mut bytes = vec![0; System::STATE_BYTES];
        machine.serialize(&mut bytes).unwrap();
        for _ in 0..2 {
            let bus = &mut machine.bus;
            assert_eq!(bus.read(data + 4, 2), 0);
            bus.advance(1).unwrap();
            assert_eq!(bus.read(data + 4, 2), 0x201);
            assert_ne!(bus.read(0x1f80_1070, 2) & 0x100, 0);
            bus.write(data + 10, 2, 0x10);
            bus.advance(56).unwrap();
            assert_eq!(bus.read(data + 4, 2), 5);
            machine.unserialize(&bytes).unwrap();
        }
    }

    #[test]
    fn a_stream_from_the_disc_has_no_gaps() {
        // Sound in every fourth sector lasts just until the next.
        let bcd = |n: u8| (n / 10) << 4 | (n % 10);
        let sectors: Vec<_> = (0..200_u8)
            .map(|n| {
                let mut bytes = discs::sector();
                // The address, which the drive checks. The disc starts at 2 s.
                bytes[13..15].copy_from_slice(&[bcd(2 + n / 75), bcd(n % 75)]);
                bytes[16..20].copy_from_slice(&[1, u8::from(n % 4 == 0), 0x64, 1]);
                for group in bytes[24..2328].as_chunks_mut::<128>().0 {
                    group[16..].fill(0x11);
                }
                bytes
            })
            .collect();
        let play = |loose: bool| {
            let mut machine = discs::with_sectors([sectors.clone()]);
            if loose && !machine.recompile(true) {
                return None;
            }
            for (register, value) in [(0x80, 0x3fff), (0x82, 0x3fff), (0xb0, 0x7fff)] {
                machine.bus.write(0x1f80_1d00 + register, 2, value);
            }
            machine.bus.write(0x1f80_1db2, 2, 0x7fff);
            machine.bus.write(0x1f80_1daa, 2, 0xc001);
            // Choose sound from file 1, channel 1, then read.
            for (command, arguments) in [(13, &[1, 1][..]), (14, &[0x48]), (0x1b, &[])] {
                let drive = 0x1f80_1800;
                machine.bus.write(drive, 1, 0);
                for &argument in arguments {
                    machine.bus.write(drive + 2, 1, argument);
                }
                machine.bus.write(drive + 1, 1, command);
                machine.bus.write(drive, 1, 1);
                for _ in 0..200 {
                    if machine.bus.read(drive + 3, 1) & 7 != 0 {
                        break;
                    }
                    machine.run_frame(0).unwrap();
                }
                assert_eq!(machine.bus.read(drive + 3, 1) & 7, 3);
                machine.bus.write(drive + 3, 1, 0x1f);
            }
            // Listen from the start of the stream.
            let mut sound: Vec<i16> = Vec::new();
            for _ in 0..120 {
                machine.run_frame(0).unwrap();
                let left = machine.audio().iter().map(|pair| pair[0]);
                let quiet = sound.is_empty();
                sound.extend(left.skip_while(|&sample| quiet && sample == 0));
            }
            assert!(sound.len() > 40_000);
            Some(sound.iter().filter(|&&sample| sample == 0).count())
        };
        let exact = play(false).unwrap();
        assert!(exact < 100, "{exact} silent samples");
        if let Some(loose) = play(true) {
            assert!(loose < 100, "{loose} silent samples");
        }
    }

    #[test]
    fn a_dot_clock_interrupts_on_time_without_single_steps() {
        // Dots, back to 0, repeat: at a target, and at the overflow.
        for (target, mode) in [(1000, 0x158), (0xffff, 0x160)] {
            check_dot_clock(target, mode);
        }
    }

    fn check_dot_clock(target: u32, mode: u32) {
        // Returns when each interrupt came, and how often the CPU stopped.
        let run = |loose: bool| {
            let mut machine = cached_loop();
            if loose && !machine.recompile(true) {
                return None;
            }
            while machine.bus.devices.memory.read(0x100, 4) < 5 {
                machine.execute(true).unwrap();
            }
            let start = machine.cpu.cycles();
            machine.bus.write(0x1f80_1108, 2, target);
            machine.bus.write(0x1f80_1104, 2, mode);
            let mut stops: u64 = 0;
            let times = [0; 5].map(|_| {
                while machine.bus.read(0x1f80_1070, 2) & 0x10 == 0 {
                    machine.execute(true).unwrap();
                    stops += 1;
                }
                machine.bus.write(0x1f80_1070, 2, !0x10);
                machine.cpu.cycles() - start
            });
            Some((times, stops))
        };
        let (exact, _) = run(false).unwrap();
        let Some((loose, stops)) = run(true) else {
            return;
        };
        for (loose, exact) in loose.iter().zip(&exact) {
            assert!(loose.abs_diff(*exact) < 100, "{loose}, not {exact}");
        }
        let clocks = loose[4];
        assert!(stops * 100 < clocks, "stopped {stops} times in {clocks}");
    }

    #[test]
    fn correcting_geometry_turns_the_recompiler_off() {
        let mut machine = cached_loop();
        machine.recompile(true);
        machine.enhance(Settings {
            geometry: Geometry::Precise,
            ..Default::default()
        });
        assert!(machine.recompiler.is_none());
        assert!(!machine.gpu().loose());
        assert!(!machine.recompile(true));
    }

    #[test]
    fn a_dot_clock_leaves_no_stale_instructions_behind() {
        let run = |recompile| {
            let (dots, a, b) = (0xac45_1104, 0x0060_f809, 0x0080_f809);
            let program = [
                0x3c01_fffe, // lui r1,0xfffe
                0x3402_0804, // li r2,0x804
                0xac22_0130, // sw r2,0x130(r1) (cache on)
                0x3c03_8000, // lui r3,0x8000
                0x3464_2000, // ori r4,r3,0x2000
                0x3463_1000, // ori r3,r3,0x1000
                0x3c02_1f80, // lui r2,0x1f80
                0x3405_0100, // li r5,0x100
                0x3c06_2508, // lui r6,0x2508
                0x34c6_0100, // ori r6,r6,0x100 (addiu r8,r8,256)
                dots,        // the timer counts dots
                0,
                a, // jalr r3
                0,
                dots & !0x001f_0000, // and no longer
                0,
                b, // jalr r4, on the same cache line
                0,
                0xac66_0000, // sw r6,0(r3)
                dots,
                0,
                a,
                0,
                0x1000_ffff, // b .
                0,
            ];
            let mut machine = System::from_memory(Memory::with_program(&program));
            let memory = &mut machine.bus.devices.memory;
            for (at, word) in [
                (0x1000, 0x2508_0001), // addiu r8,r8,1
                (0x1004, 0x03e0_0008), // jr ra
                (0x2000, 0x03e0_0008),
            ] {
                memory.write(at, 4, word);
            }
            if machine.recompile(recompile) != recompile {
                return 0x101; // Not on this host.
            }
            for _ in 0..500 {
                machine.execute(true).unwrap();
            }
            machine.cpu.reg(8)
        };
        assert_eq!(run(false), 0x101);
        assert_eq!(run(true), 0x101);
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn watch_follows_mirrored_cpu_and_dma_store_lanes_without_affecting_state() {
        use crate::dma::DmaBus;
        use retroflux_trace::watch::Watch;
        // lui t0, 8020; ori t1, zero, abcd; sw t1, 0(t0)
        let program = [0x3c08_8020, 0x3409_abcd, 0xad09_0000];
        let mut machine = System::from_memory(Memory::with_program(&program));
        let mut watch = Watch::new(retroflux_sdk::Location {
            region: "system",
            offset: 1,
        });
        watch.begin_frame();
        *machine.watch() = Some(watch);
        for _ in program {
            machine.step().unwrap();
        }
        let store = machine.watch().unwrap().last_store().unwrap();
        assert_eq!(
            (store.address, store.pc, store.before, store.after),
            (0x8020_0001, Some(0xbfc0_0008), 0, 0xab)
        );
        machine.bus.devices.ram_write(0, 0x5500);
        let store = machine.watch().take().unwrap().last_store().unwrap();
        assert_eq!(
            (store.address, store.pc, store.before, store.after),
            (1, None, 0xab, 0x55)
        );
        assert_eq!(machine.ram()[1], 0x55);
    }

    #[cfg(feature = "profile")]
    #[test]
    fn profile_separates_single_issue_from_a_batch_ending_on_mmio() {
        use crate::profile::{Counter, take};
        let program = [0x3c08_1f80, 0x9509_1100]; // lui; lhu from timer zero
        let mut machine = System::from_memory(Memory::with_program(&program));
        let _ = take();
        machine.step().unwrap();
        let start = machine.cpu.cycles();
        machine.execute(true).unwrap();
        let counts = take();
        let count = |counter: Counter| counts[counter as usize].1;
        assert_eq!(count(Counter::SystemSingleSteps), 1);
        assert_eq!(count(Counter::SystemBatches), 1);
        assert_eq!(
            count(Counter::SystemBatchCycles),
            machine.cpu.cycles() - start
        );
        assert_eq!(count(Counter::SystemBatchAccessExits), 1);
        assert_eq!(count(Counter::SystemSynchronizations), 1);
        assert!(count(Counter::SystemPeripheralSteps) > 0);
    }

    #[test]
    fn deadline_batches_match_single_issue_through_timer_and_audio_edges() {
        // Read timer zero in an uncached loop with a branch delay slot.
        let program = [0x3c08_1f80, 0x9509_1100, 0x1000_fffe, 0];
        let mut machine = System::from_memory(Memory::with_program(&program));
        machine.bus.timers.write(0x1f80_1108, 59);
        machine.bus.timers.write(0x1f80_1104, 0x58);
        let mut start = vec![0; System::STATE_BYTES];
        machine.serialize(&mut start).unwrap();
        for _ in 0..400 {
            machine.execute(true).unwrap();
        }
        let end = machine.cpu.cycles();
        let mut expected = start.clone();
        machine.serialize(&mut expected).unwrap();
        machine.unserialize(&start).unwrap();
        while machine.cpu.cycles() < end {
            machine.step().unwrap();
        }
        machine.serialize(&mut start).unwrap();
        assert!(expected == start);
    }

    #[test]
    fn firmware_poll_proves_the_whole_turn_across_cached_calls() {
        // Enable the cache; repeatedly load RAM and call a RAM subroutine.
        let boot = [
            0x3c01_fffe,
            0x3402_0800,
            0xac22_0130,
            0x8c03_0100,
            0x0000_f809,
            0,
            0x1000_fffc,
            0,
        ];
        // ADD t0,v1,v1; JR ra; toggle t1 (two calls per repeated turn).
        for (slot, folds) in [(0x3929_0001, true), (0x2529_0001, false)] {
            let new = || {
                let mut machine = System::from_memory(Memory::with_program(&boot));
                for (addr, word) in [(0, 0x0063_4020), (4, 0x03e0_0008), (8, slot), (0x100, 7)] {
                    machine.bus.devices.memory.write(addr, 4, word);
                }
                machine
            };
            let mut batch = new();
            let mut single = new();
            for _ in 0..32 {
                batch.execute(true).unwrap();
            }
            assert_eq!(batch.cpu.poll_folded, folds);
            while single.cpu.cycles() < batch.cpu.cycles() {
                single.step().unwrap();
            }
            assert_eq!(batch.cpu.reg(8), 14);
            let mut actual = vec![0; System::STATE_BYTES];
            let mut expected = actual.clone();
            batch.serialize(&mut actual).unwrap();
            single.serialize(&mut expected).unwrap();
            assert!(actual == expected, "folds={folds}");
        }
    }

    #[test]
    fn cached_scanline_poll_matches_single_issue_across_retrace_edges() {
        // lhu t1,1110(t0); nop; b loop; delay slot
        for (mode, slot, folds) in [
            (0x100, 0, true),
            (0x100, 0xac00_0200, !cfg!(feature = "diagnostics")),
            (0x100, 0x2463_0001, false), // advancing register
            (0, 0, false),               // system clock rather than scanlines
        ] {
            check_device_poll(&[0x9509_1110, 0, 0x1000_fffd, slot], mode, folds);
        }
    }

    #[test]
    fn cached_status_polls_require_a_repeatable_turn() {
        for load in [0x8d09_1814, 0x8d09_10a8, 0x9509_1044, 0x8d09_1074] {
            check_device_poll(&[load, 0, 0x1000_fffd, 0], 0, true);
        }
        check_device_poll(&[0x8d09_1814, 0, 0x1000_fffd, 0x2463_0001], 0, false);
    }

    #[test]
    fn cached_cd_poll_only_folds_passive_reads_and_unchanged_banks() {
        // Select bank 1, read flags, branch back and reselect bank 1.
        let mut program = [0x240a_0001, 0xa10a_1800, 0x9109_1803, 0, 0x1000_fffc, 0];
        check_device_poll(&program, 0, true);
        // Reload the bank selector from a ROM constant (the boot ORI's low bits).
        check_device_poll(
            &[
                0x3c0b_bfc0,
                0x8d6a_0004,
                0,
                0xa10a_1800,
                0x9109_1803,
                0,
                0x1000_fffa,
                0,
            ],
            0,
            true,
        );
        program[2] = 0x9109_1801; // destructive result FIFO read
        check_device_poll(&program, 0, false);
        program[2] = 0x9109_1803;
        program[5] = 0xa100_1800; // switch back to bank zero
        check_device_poll(&program, 0, false);
    }

    #[test]
    fn cached_poll_can_cross_a_call_and_return_but_not_a_changing_delay_slot() {
        // jal read; nop; b loop; nop; read: lw t1,512(zero); jr ra; nop
        let mut program = [0x0c00_0004, 0, 0x1000_fffd, 0, 0x8c09_0200, 0x03e0_0008, 0];
        check_device_poll(&program, 0, true);
        program[6] = 0x2463_0001;
        check_device_poll(&program, 0, false);
    }

    #[test]
    fn a_recompiler_skips_waits_for_the_drive_that_repeat_exactly() {
        // As CdSync of Sony: select bank 1, read the interrupt flags, look
        // again if there are none.
        let wait = [0xa10a_1800, 0x9109_1803, 0, 0x3123_0007, 0x1060_fffb, 0];
        let with = |changes: &[(usize, u32)]| {
            let mut program = wait;
            for &(at, word) in changes {
                program[at] = word;
            }
            program
        };
        for (name, program, folds) in [
            ("the wait", wait, true),
            (
                "the state of the queues",
                with(&[(1, 0x9109_1800), (3, 0x3123_0000)]),
                true,
            ),
            (
                "a changing register",
                with(&[(5, 0x2463_0001), (3, 0x258c_0001)]),
                false,
            ),
            (
                "a read that takes an answer",
                with(&[(1, 0x9109_1801)]),
                false,
            ),
            ("another bank meanwhile", with(&[(5, 0xa100_1800)]), false),
            (
                "code that takes turns in the cache",
                with(&[(4, 0x0800_0400)]),
                false,
            ),
            (
                "a write to memory",
                with(&[(3, 0xad0a_0200), (4, 0x1000_fffb)]),
                false,
            ),
        ] {
            check_drive_wait(name, &program, folds, |_| ());
        }
    }

    #[test]
    fn a_wait_that_follows_another_bank_is_not_skipped() {
        // Select bank 0 with half a word, only once. Then loop: read the flags
        // and the bank, and go back to bank 2, which has the same flags.
        let program = [
            0xa500_1800,
            0x9103_1803,
            0,
            0x9109_1800,
            0,
            0xa10a_1800,
            0x0800_0001,
            0,
        ];
        check_drive_wait("half a word", &program, false, |machine| {
            while machine.cpu.pc() != 0x8000_0018 || machine.bus.cpu_window() < 1000 {
                machine.step().unwrap();
            }
            // Go back to the start, as if the last turn had seen bank 0.
            machine.bus.devices.cd.write(0x1f80_1800, 2);
            let mut cpu = machine.cpu.clone();
            cpu.recall_cache(|address| machine.bus.devices.memory.read(address, 4));
            let mut bytes = vec![0; Cpu::SIZE];
            cpu.encode(&mut Writer::new(&mut bytes)).unwrap();
            let queues = u32::from(machine.bus.devices.cd.peek(0) & !3);
            let flags = u32::from(machine.bus.devices.cd.peek(3));
            for (at, word) in [
                (0, 0x8000_0000),
                (4, 0x8000_0004),
                (9 + 3 * 4, flags),
                (9 + 9 * 4, queues),
                (9 + 10 * 4, 2),
            ] {
                bytes[at..at + 4].copy_from_slice(&u32::to_le_bytes(word));
            }
            machine.cpu = Cpu::decode(&mut Reader::new(&bytes)).unwrap();
            machine.cpu.note_cache();
        });
    }

    fn check_drive_wait(name: &str, program: &[u32], folds: bool, prepare: impl Fn(&mut System)) {
        // Enable the instruction cache, then jump to RAM.
        let boot = [
            0x3c01_fffe,
            0x3402_0800,
            0xac22_0130,
            0x240a_0001,
            0x3c1f_8000,
            0x03e0_0008,
            0x3c08_1f80,
        ];
        let mut machine = System::from_memory(Memory::with_program(&boot));
        for (i, &word) in program.iter().enumerate() {
            machine.bus.devices.memory.write(i as u32 * 4, 4, word);
        }
        // Back to the start, but in the same line of the cache.
        machine.bus.devices.memory.write(0x1000, 4, 0x0800_0000);
        if !machine.recompile(true) {
            return;
        }
        while machine.cpu.cycles() < 100_000 {
            machine.execute(true).unwrap();
        }
        prepare(&mut machine);
        // The CPU after a window, with what generated code knows of the cache.
        let mut run = |go: &mut dyn FnMut(&mut Cpu, &mut CpuPort<'_, false>)| {
            let mut cpu = machine.cpu.clone();
            let now = cpu.cycles();
            let scheduled = machine.bus.cpu_window();
            let mut port = CpuPort::<false> {
                bus: &mut machine.bus,
                accessed: false,
                scheduled,
                now,
                vertex: None,
                result: Ok(()),
            };
            go(&mut cpu, &mut port);
            cpu.recall_cache(|address| port.bus.devices.memory.read(address, 4));
            let mut bytes = vec![0; Cpu::SIZE];
            cpu.encode(&mut Writer::new(&mut bytes)).unwrap();
            (cpu.poll_folded, cpu.cycles(), bytes)
        };
        let (folded, end, skipped) = run(&mut |cpu, port| {
            cpu.poll_folded = false;
            let deadline = port.now + u64::from(port.scheduled);
            let window = port.poll_window();
            cpu.seek_drive_poll(port, deadline, window);
            assert!(cpu.cycles() < deadline);
        });
        let (_, _, stepped) = run(&mut |cpu, port| {
            while cpu.cycles() < end {
                cpu.step_by_lines(port);
            }
        });
        assert_eq!(folded, folds, "{name}");
        assert!(skipped == stepped, "{name}");
    }

    fn check_device_poll(program: &[u32], mode: u32, folds: bool) {
        check_configured_poll(program, mode, folds, |_| {});
    }

    pub(super) fn check_configured_poll(
        program: &[u32],
        mode: u32,
        folds: bool,
        configure: impl FnOnce(&mut System),
    ) {
        // Enable the instruction cache, then jump to RAM with t0 = MMIO base.
        let boot = [
            0x3c01_fffe,
            0x3402_0800,
            0xac22_0130,
            0x0000_0008,
            0x3c08_1f80,
        ];
        let mut machine = System::from_memory(Memory::with_program(&boot));
        configure(&mut machine);
        machine.bus.timers.write(0x1f80_1114, mode);
        for (i, &word) in program.iter().enumerate() {
            machine.bus.devices.memory.write(i as u32 * 4, 4, word);
        }
        let mut state = vec![0; System::STATE_BYTES];
        machine.serialize(&mut state).unwrap();
        for _ in 0..100 {
            machine.execute(true).unwrap();
        }
        assert_eq!(machine.cpu.poll_folded, folds);
        let end = machine.cpu.cycles();
        let mut expected = state.clone();
        machine.serialize(&mut expected).unwrap();
        machine.unserialize(&state).unwrap();
        while machine.cpu.cycles() < end {
            machine.step().unwrap();
        }
        machine.serialize(&mut state).unwrap();
        assert!(
            expected == state,
            "mode={mode:x} program={program:x?} folds={folds}"
        );
    }

    #[test]
    fn quiet_windows_cross_sample_edges_only_when_audio_cannot_interrupt() {
        let new = || System::from_memory(Memory::with_program(&[]));
        let mut batch = new();
        let mut single = new();
        let mut longest = 0;
        for _ in 0..100 {
            let span = batch.bus.cpu_window();
            longest = longest.max(span);
            batch.bus.advance_step(span).unwrap();
            single.bus.advance(span).unwrap();
        }
        assert!(longest > 2 * crate::spu::CYCLES_PER_SAMPLE);
        let mut actual = vec![0; System::STATE_BYTES];
        let mut expected = actual.clone();
        batch.serialize(&mut actual).unwrap();
        single.serialize(&mut expected).unwrap();
        assert!(actual == expected);

        batch.bus.devices.spu.write(0x1f80_1daa, 0x40);
        single.bus.devices.spu.write(0x1f80_1daa, 0x40);
        for _ in 0..20 {
            let span = batch.bus.cpu_window();
            assert!(span <= batch.bus.devices.spu.cycles_until_sample());
            batch.bus.advance_step(span).unwrap();
            single.bus.advance(span).unwrap();
        }
        batch.serialize(&mut actual).unwrap();
        single.serialize(&mut expected).unwrap();
        assert!(actual == expected);
    }

    #[test]
    #[ignore = "requires PSX_DISC"]
    fn quiet_windows_stop_at_cd_and_preceding_sample_edges() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        machine.bus.discs.push(
            ChdDisc::open(std::env::var_os("PSX_DISC").unwrap())
                .unwrap()
                .into(),
        );
        let mut start = vec![0; System::STATE_BYTES];
        let mut actual = start.clone();
        let mut expected = start.clone();
        let sample = machine.bus.devices.spu.cycles_until_sample();
        assert!(machine.bus.cpu_window() > sample + 1);
        machine.serialize(&mut start).unwrap();
        for edge in [sample - 1, sample, sample + 1] {
            for batched in [true, false] {
                machine.unserialize(&start).unwrap();
                let bus = &mut machine.bus;
                // Move the Getstat command to its first phase boundary without
                // shifting the mixer or scan phase.
                let cd = &mut bus.devices.cd;
                cd.write(1, 1);
                cd.advance(cd.next_event().unwrap() - edge, &mut bus.discs[0])
                    .unwrap();
                assert_eq!(cd.next_event(), Some(edge));
                if batched {
                    let span = bus.cpu_window();
                    assert_eq!(span, edge.min(sample));
                    bus.advance_step(span).unwrap();
                    if edge > span {
                        assert_eq!(bus.cpu_window(), edge - span);
                        bus.advance_step(edge - span).unwrap();
                    }
                    machine.serialize(&mut actual).unwrap();
                } else {
                    bus.advance(edge).unwrap();
                    machine.serialize(&mut expected).unwrap();
                }
            }
            assert!(actual == expected, "CD edge {edge}");
        }
    }

    #[test]
    fn gpu_debt_holds_irq_and_list_dma_until_the_first_paid_service() {
        let new = || System::from_memory(Memory::with_program(&[]));
        let mut batch = new();
        let mut single = new();
        for machine in [&mut batch, &mut single] {
            let bus = &mut machine.bus;
            // A 32x32 copy spends 2050 credits. Queue GP0 IRQ behind it
            // and a terminal list header behind the deasserted request.
            for word in [0x8000_0000, 0, 32, 0x0020_0020, 0x1f00_0000] {
                bus.write(0x1f80_1810, 4, word);
            }
            bus.write(0, 4, 0x00ff_ffff);
            bus.write(0x1f80_10f0, 4, 0x800);
            bus.write(0x1f80_10a8, 4, 0x0100_0401);
            bus.advance(37).unwrap();
            assert!(bus.dma.gpu_busy());
            assert!(!bus.devices.gpu.dma_ready());
        }
        let mut actual = vec![0; System::STATE_BYTES];
        let mut expected = actual.clone();
        for (span, ready) in [(1024 - 37, false), (128, true)] {
            assert_eq!(batch.bus.cpu_window(), span);
            batch.bus.advance_step(span).unwrap();
            single.bus.advance(span).unwrap();
            assert_eq!(batch.bus.devices.gpu.irq_pending(), ready);
            assert_eq!(batch.bus.dma.gpu_busy(), !ready);
            batch.serialize(&mut actual).unwrap();
            single.serialize(&mut expected).unwrap();
            assert!(actual == expected);
        }
    }

    #[test]
    fn idle_grids_match_each_service_tick_through_scan_and_timer_edges() {
        let new = || System::from_memory(Memory::with_program(&[]));
        let mut batch = new();
        let mut single = new();
        for machine in [&mut batch, &mut single] {
            machine.bus.advance(37).unwrap();
            machine.bus.service_dma();
            machine.bus.advance(19).unwrap();
            machine.bus.devices.gpu.rephase_draw();
            machine.bus.timers.write(0x1f80_1108, 0x400);
            machine.bus.timers.write(0x1f80_1104, 0x58);
        }
        let mut coalesced = 0;
        for _ in 0..120 {
            let span = batch.bus.cpu_window();
            if span > batch.bus.next_event() {
                coalesced += 1;
            }
            batch.bus.advance_step(span).unwrap();
            single.bus.advance(span).unwrap();
            assert_eq!(batch.bus.dma_elapsed, single.bus.dma_elapsed);
            assert_eq!(
                batch.bus.devices.gpu.cycles_until_event(),
                single.bus.devices.gpu.cycles_until_event()
            );
        }
        assert!(coalesced > 0);
        let mut a = vec![0; System::STATE_BYTES];
        let mut b = a.clone();
        batch.serialize(&mut a).unwrap();
        single.serialize(&mut b).unwrap();
        assert!(a == b);
    }

    // What is left at the start of sound RAM, where each sample also writes,
    // after a transfer reached it on the clock of a sample.
    fn sound_after_a_tie(drive_event: Option<u32>, restore_at: Option<u32>) -> u16 {
        const SPU: u32 = 0x1f80_1c00;
        let mut machine = discs::make([1, 2]);
        machine.bus.write(0x100, 4, 0xffff_ffff);
        if let Some(at) = drive_event {
            let bus = &mut machine.bus;
            let cd = &mut bus.devices.cd;
            cd.write(1, 1);
            cd.advance(cd.next_event().unwrap() - at, &mut bus.discs[0])
                .unwrap();
            assert_eq!(cd.next_event(), Some(at));
        }
        let bus = &mut machine.bus;
        assert_eq!(bus.devices.spu.cycles_until_sample(), 768);
        // Of 48 clocks each, words 15 to 17 go at clock 768.
        bus.write(SPU + 0x1a6, 2, 0xfff8);
        bus.write(0x1f80_10f0, 4, 0x8_0000);
        bus.write(0x1f80_10c0, 4, 0x100);
        bus.write(0x1f80_10c4, 4, 0x0001_0020);
        for at in 0..32 {
            bus.write(0x100 + at * 4, 4, 0xffff_ffff);
        }
        bus.write(0x1f80_10c8, 4, 0x0100_0201);
        let before = restore_at.unwrap_or(0);
        bus.advance(before).unwrap();
        if restore_at.is_some() {
            let mut state = vec![0; System::STATE_BYTES];
            machine.serialize(&mut state).unwrap();
            machine = discs::make([1, 2]);
            machine.unserialize(&state).unwrap();
        }
        machine.bus.advance(768 - before).unwrap();
        machine.bus.write(SPU + 0x1a6, 2, 0);
        machine.bus.read(SPU + 0x1a8, 2) as u16
    }

    #[test]
    fn a_transfer_due_with_a_sample_goes_first() {
        assert_eq!(sound_after_a_tie(None, None), 0);
    }

    #[test]
    fn a_sample_goes_first_if_the_drive_acted_since_the_last_transfer() {
        // Of events on one clock, the one scheduled last goes first.
        assert_eq!(sound_after_a_tie(Some(700), None), 0xffff);
        assert_eq!(sound_after_a_tie(Some(600), None), 0);
    }

    #[test]
    fn a_restored_machine_keeps_the_order_of_events() {
        assert_eq!(sound_after_a_tie(Some(700), Some(710)), 0xffff);
        assert_eq!(sound_after_a_tie(Some(600), Some(710)), 0);
    }

    #[test]
    fn presentation_restarts_gpu_service_grid_after_instruction_overrun() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        let presentation = ((3412_u64 * 519 + 259) << 16).div_ceil(103_896);
        // The five-clock BIOS fetch straddles the scan boundary by three clocks.
        machine.bus.devices.gpu.advance(presentation - 2);
        machine.run_frame(0).unwrap();
        assert_eq!(machine.cpu.cycles(), 5);
        assert_eq!(machine.bus.devices.gpu.cycles_until_event(), 128);
        assert_eq!(machine.bus.dma.next_event_in(), 123);
        // The passive draw update must have paid the three extra clocks
        // before the grid was restarted, including in the saved scan state.
        let mut bytes = vec![0; System::STATE_BYTES];
        machine.serialize(&mut bytes).unwrap();
        machine.unserialize(&bytes).unwrap();
        assert_eq!(machine.bus.devices.gpu.cycles_until_event(), 128);
    }

    #[test]
    fn presentation_services_partial_dma_without_resetting_its_phase() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        // The startup grant covers the first 64 of 65 ordering table links.
        machine.bus.write(0x1f80_10f0, 4, 0x0800_0000);
        machine.bus.write(0x1f80_10e0, 4, 256);
        machine.bus.write(0x1f80_10e4, 4, 65);
        machine.bus.write(0x1f80_10e8, 4, 0x1100_0002);
        let presentation = ((3412_u64 * 519 + 259) << 16).div_ceil(103_896);
        machine.bus.devices.gpu.advance(presentation - 10);
        machine.run_frame(0).unwrap();
        assert_eq!(&machine.ram()[..4], &[255, 255, 255, 0]);
        assert_eq!(machine.bus.dma.next_event_in(), 118);
    }

    #[test]
    fn cd_dma_repeats_uncached_fetches_without_retiring_the_instruction() {
        let mut machine = System::from_memory(Memory::with_program(&[0x2408_0001]));
        machine.bus.write(0x1f80_10f0, 4, 0x8000);
        machine.bus.write(0x1f80_10b4, 4, 512);
        machine.bus.write(0x1f80_10b8, 4, 0x1100_0000);
        assert!(machine.bus.dma.cpu_halted(&machine.bus.devices));
        machine.step().unwrap();
        assert_eq!(machine.cpu.cycles(), 5);
        assert_eq!(machine.bus.dma_elapsed, 5);
        assert_eq!(machine.cpu.pc(), 0xbfc0_0000);
        assert_eq!(machine.cpu.reg(8), 0);
    }

    #[test]
    fn reset_clears_vram_but_preserves_unwritten_weave_rows() {
        let mut machine = System::from_memory(Memory::with_program(&[]));
        let gpu = &mut machine.bus.devices.gpu;
        const GP1: u32 = 0x1f80_1814;
        for word in [0x0200_00ff, 0, 0x01ff_0300] {
            gpu.write(GP1 - 4, word);
        }
        gpu.write(GP1, 0x0800_0027);
        gpu.write(GP1, 0x0300_0000);
        while gpu.frame_count() < 2 {
            gpu.advance(gpu.cycles_until_event());
        }
        assert_eq!(gpu.frame().0[300 * 640], 0xf80000);
        machine.reset();
        let gpu = &mut machine.bus.devices.gpu;
        while gpu.frame_count() < 1 {
            gpu.advance(gpu.cycles_until_event());
        }
        gpu.write(GP1, 0x0800_0027);
        gpu.write(GP1, 0x0300_0000);
        while gpu.frame_count() < 2 {
            gpu.advance(gpu.cycles_until_event());
        }
        let (pixels, w, _) = gpu.frame();
        assert_eq!(pixels[300 * w] | pixels[301 * w], 0xf80000);
        assert_eq!(pixels[300 * w] & pixels[301 * w], 0);
    }

    #[test]
    fn gpu_status_read_precedes_scanline_at_the_end_of_its_wait() {
        let mut machine = System::from_memory(Memory::with_program(&[0x3c08_1f80, 0x8d09_1814, 0]));
        let line_17 = ((3412u64 * 17 + 8) << 16).div_ceil(103_896);
        machine.bus.advance(line_17 as u32 - 13).unwrap();
        for _ in 0..3 {
            machine.step().unwrap();
        }
        assert_eq!(machine.cpu.reg(9) >> 31, 0);
        assert_eq!(machine.bus.devices.gpu.status() >> 31, 1);
    }

    #[test]
    fn passive_status_batches_match_single_issue_across_irq_edges() {
        // Alternate GPUSTAT, DMA control, timer 1 and I_STAT.
        let program = [
            0x3c08_1f80,
            0x8d09_1814,
            0x8d0a_10a8,
            0x910b_1111,
            0x950c_1070,
            0x1000_fffb,
            0,
        ];
        let new = || System::from_memory(Memory::with_program(&program));
        let mut batch = new();
        let mut single = new();
        for machine in [&mut batch, &mut single] {
            machine.bus.timers.write(0x1f80_1114, 0x100);
            machine.bus.timers.write(0x1f80_1110, 0x12ff);
            machine.bus.timers.write(0x1f80_1108, 181);
            machine.bus.timers.write(0x1f80_1104, 0x58);
            machine.bus.write(0x1f80_1074, 4, 1 << 4);
        }
        let mut actual = vec![0; System::STATE_BYTES];
        let mut expected = actual.clone();
        for i in 0..20 {
            batch.execute(true).unwrap();
            if i == 0 {
                assert!(batch.cpu.cycles() >= 181);
            }
            while single.cpu.cycles() < batch.cpu.cycles() {
                single.step().unwrap();
            }
            batch.serialize(&mut actual).unwrap();
            single.serialize(&mut expected).unwrap();
            assert!(actual == expected);
        }
    }

    #[test]
    fn serial_status_batches_observe_transfer_completion_after_the_bus_wait() {
        // LHU JOY_STAT, LW I_MASK, loop. The final bit raises the receive IRQ.
        let program = [0x3c08_1f80, 0x9509_1044, 0x8d0a_1074, 0x1000_fffd, 0];
        let new = || {
            let mut m = System::from_memory(Memory::with_program(&program));
            m.bus.write(0x1f80_1074, 4, 0x80);
            m.bus.write(0x1f80_1048, 2, 0xfffe);
            m.bus.write(0x1f80_104e, 2, 3);
            m.bus.write(0x1f80_1040, 1, 1);
            m.bus.read(0x1f80_1040, 1);
            m.bus.write(0x1f80_104a, 2, 0x803);
            m
        };
        let mut batch = new();
        let mut single = new();
        let mut actual = vec![0; System::STATE_BYTES];
        let mut expected = actual.clone();
        while batch.cpu.cycles() < 512 {
            batch.execute(true).unwrap();
            while single.cpu.cycles() < batch.cpu.cycles() {
                single.step().unwrap();
            }
            batch.serialize(&mut actual).unwrap();
            single.serialize(&mut expected).unwrap();
            assert!(actual == expected);
        }
        assert_eq!(batch.cpu.reg(9), 0x203);
        assert_eq!(batch.cpu.reg(10), 0x1f80_0080);
    }

    #[test]
    fn timer_read_precedes_retrace_at_the_end_of_its_wait() {
        let mut machine = System::from_memory(Memory::with_program(&[0x3c08_1f80, 0x9509_1110, 0]));
        machine.bus.timers.write(0x1f80_1114, 0x100);
        let first_retrace = (3212u32 << 16).div_ceil(103_896);
        machine.bus.advance(first_retrace - 13).unwrap();
        for _ in 0..3 {
            machine.step().unwrap();
        }
        assert_eq!(machine.cpu.reg(9), 0);
        assert_eq!(machine.bus.timers.read(0x1f80_1110), 1);
    }

    #[test]
    fn spu_status_samples_the_mixer_edge_during_a_bus_wait() {
        let mut program = vec![0; 150];
        // lui t0, 1f80; lhu t1, 1dae(t0); nop
        program.extend([0x3c08_1f80, 0x9509_1dae, 0]);
        let mut system = System::from_memory(Memory::with_program(&program));
        system.bus.devices.spu.write(0x1f80_1daa, 0x10);
        for _ in program {
            system.step().unwrap();
        }
        assert_eq!(system.cpu().reg(9) & 0x10, 0x10);
    }

    #[test]
    fn timer_read_samples_after_fetch_and_port_wait_before_load_retirement() {
        // lui t0, 1f80; lhu t1, 1100(t0); nop
        let mut system = System::from_memory(Memory::with_program(&[0x3c08_1f80, 0x9509_1100, 0]));
        system.bus.timers.write(0x1f80_1104, 0);
        for _ in 0..3 {
            system.step().unwrap();
        }
        // Two uncached fetches with issue (10), read fudge (2), MMIO wait (1).
        assert_eq!(system.cpu().reg(9), 13);
    }

    /// Project a triangle, store it in RAM, and draw it from there.
    fn projected_triangle() -> Vec<u32> {
        let li = |r: u32, v: u32| {
            [
                0x3c00_0000 | r << 16 | v >> 16,
                0x3400_0000 | r << 21 | r << 16 | v & 0xffff,
            ]
        };
        let mut program = Vec::new();
        // mtc0 t0, SR: enable the GTE.
        program.extend(li(8, 0x4000_0000));
        program.extend([0x4088_6000, 0, 0]);
        // Identity rotation, depth 1000, H 500: halve every coordinate.
        for (control, value) in [(0, 4096), (2, 4096), (4, 4096), (7, 1000), (26, 500)] {
            program.extend(li(8, value));
            program.push(0x48c8_0000 | control << 11);
        }
        for (data, value) in [(0, 0x000b_0015), (2, 0x000b_0191), (4, 0x012d_0015)] {
            program.extend(li(8, value));
            program.push(0x4888_0000 | data << 11);
        }
        // RTPT. Take every way out of the GTE and back that games use.
        program.extend([0, 0, 0x4a28_0030]);
        program.extend([
            0xe80c_1014, // swc2 sxy0, 0x1014(zero)
            0x880d_1017, // lwl t5, 0x1017(zero)
            0x980d_1014, // lwr t5, 0x1014(zero)
            0,
            0xa80d_1003, // swl t5, 0x1003(zero)
            0xb80d_1000, // swr t5, 0x1000(zero)
            0x480a_6800, // mfc2 t2, sxy1
            0,
            0xac0a_1004, // sw t2, 0x1004(zero)
            0xe80e_1010, // swc2 sxy2, 0x1010(zero)
            0x8c0a_1018, // lw t2, 0x1018(zero): not seen by the next one
            0x488a_6000, // mtc2 t2, sxy0
            0xc80d_1010, // lwc2 sxy1, 0x1010(zero)
            0,
            0,
            0xe80c_1004, // swc2 sxy0, 0x1004(zero)
            0x480a_6800, // mfc2 t2, sxy1
            0,
            0x0140_5821, // addu t3, t2, zero
            0x000b_6025, // or t4, zero, t3
            0x3c0d_4000, // lui t5, 0x4000
            0x018d_7025, // or t6, t4, t5
            0x01a0_6827, // nor t5, t5, zero
            0x01cd_7824, // and t7, t6, t5
            0x000f_6140, // sll t4, t7, 5
            0x358c_0013, // ori t4, t4, 0x13
            0x000c_6143, // sra t4, t4, 5
            0xac0c_1010, // sw t4, 0x1010(zero)
            0x940a_1010, // lhu t2, 0x1010(zero)
            0x840b_1012, // lh t3, 0x1012(zero)
            0xa40a_1008, // sh t2, 0x1008(zero)
            0xa40b_100a, // sh t3, 0x100a(zero)
        ]);
        program.extend(li(9, 0x1f80_1810));
        for word in [0xe407_ffff, 0x20ff_ffff] {
            program.extend(li(8, word));
            program.push(0xad28_0000);
        }
        for offset in [0, 4, 8] {
            // lw t0, 0x1000+offset(zero); nop; sw t0, 0(t1)
            program.extend([0x8c08_1000 | offset, 0, 0xad28_0000]);
        }
        program
    }

    #[test]
    fn vertices_reach_the_enhanced_picture_unrounded_and_the_console_unchanged() {
        let program = projected_triangle();
        let run = |settings| {
            let mut system = System::from_memory(Memory::with_program(&program));
            system.enhance(settings);
            for _ in 0..program.len() + 20 {
                system.step().unwrap();
            }
            let mut state = vec![0; System::STATE_BYTES];
            system.serialize(&mut state).unwrap();
            (system, state)
        };
        let settings = |geometry| Settings {
            shift: 1,
            geometry,
            ..Settings::default()
        };
        let (_, stock) = run(Settings::default());
        // The corner is at (10.5, 5.5), which the console rounds down.
        for (geometry, corner) in [
            (Geometry::Console, [20, 10]),
            (Geometry::Precise, [21, 11]),
            (Geometry::Perspective, [21, 11]),
        ] {
            let (mut system, state) = run(settings(geometry));
            assert!(state == stock, "{geometry:?}");
            let gpu = &mut system.bus.devices.gpu;
            let [x, y] = corner;
            assert_eq!(gpu.scaled(x, y), 0x7fff, "{geometry:?}");
            assert_eq!(gpu.scaled(x - 1, y), 0, "{geometry:?}");
            assert_eq!(gpu.scaled(x, y - 1), 0, "{geometry:?}");
            // The other corners are at (200.5, 5.5) and (10.5, 150.5).
            let half = usize::from(geometry != Geometry::Console);
            let last = (0..1024).rev().find(|&x| gpu.scaled(x, y) != 0);
            assert_eq!(last, Some(399 + half), "{geometry:?}");
            let last = (0..1024).rev().find(|&y| gpu.scaled(x, y) != 0);
            assert_eq!(last, Some(299 + half), "{geometry:?}");
        }
    }

    #[test]
    fn every_way_of_copying_a_vertex_keeps_its_fraction() {
        let program = projected_triangle();
        let mut system = System::from_memory(Memory::with_program(&program));
        system.enhance(Settings {
            shift: 1,
            geometry: Geometry::Precise,
            ..Settings::default()
        });
        for _ in 0..program.len() + 20 {
            system.step().unwrap();
        }
        let tracker = system.bus.devices.tracker.as_ref().unwrap();
        for (address, x, y) in [
            (0x1000, 10.5, 5.5),
            (0x1004, 200.5, 5.5),
            (0x1008, 10.5, 150.5),
        ] {
            let word = x as u32 | (y as u32) << 16;
            let vertex = tracker.memory(address).vertex(word).unwrap();
            assert_eq!((vertex.x, vertex.y), (x, y), "{address:#x}");
        }
    }

    #[test]
    fn dma_carries_vertices_from_ram() {
        use crate::dma::DmaBus;
        use crate::precision::Precise;
        let mut system = System::from_memory(Memory::with_program(&[]));
        system.enhance(Settings {
            shift: 1,
            geometry: Geometry::Precise,
            ..Settings::default()
        });
        let devices = &mut system.bus.devices;
        for word in [0xe407_ffff, 0x20ff_ffff] {
            devices.gpu_write(0, word);
        }
        for (i, (x, y)) in [(10.5, 5.5), (200.5, 5.5), (10.5, 150.5)]
            .into_iter()
            .enumerate()
        {
            let word = x as u32 | (y as u32) << 16;
            let address = 0x1000 + 4 * i as u32;
            let tracker = devices.tracker.as_mut().unwrap();
            tracker.project(Tag::new(word, Precise { x, y, z: 100. }));
            tracker.follow(Move::StoreGte(14, address));
            // DMA addresses mirror RAM.
            devices.gpu_write(address | 0x20_0000, word);
        }
        assert_eq!(devices.gpu.scaled(21, 11), 0x7fff);
        assert_eq!(devices.gpu.scaled(20, 11), 0);
        // What DMA writes is no copy of a vertex, whatever it replaces.
        devices.ram_write(0x20_1000, 0);
        let tracker = devices.tracker.as_ref().unwrap();
        assert_eq!(tracker.memory(0x1000), Tag::default());
        assert_ne!(tracker.memory(0x1004), Tag::default());
    }

    #[test]
    fn loads_that_do_not_copy_a_vertex_leave_the_right_one_behind() {
        use crate::precision::Precise;
        // Both vertices round to this word, so only their tags differ.
        const WORD: u32 = 0x0005_000a;
        let load = |offset: u32| 0x8c08_1000 | offset; // lw t0, 0x1000+offset(zero)
        let store = |offset: u32| 0xac08_1000 | offset; // sw t0, 0x1000+offset(zero)
        let program = [
            0x3c09_4000, // lui t1, 0x4000
            0x4089_6000, // mtc0 t1, SR: enable the GTE
            load(0),
            0,
            0x48c8_2800, // ctc2 t0, TRX
            0x4088_1800, // mtc0 t0, BPC
            load(4),     // canceled by the next one
            load(8),
            store(0x10),
            load(0),
            0,
            load(4),     // canceled
            0x4848_2800, // cfc2 t0, TRX
            store(0x14),
            store(0x18),
            load(0),
            0,
            load(4),     // canceled
            0x4008_1800, // mfc0 t0, BPC
            store(0x1c),
            store(0x20),
        ];
        let mut system = System::from_memory(Memory::with_program(&program));
        system.enhance(Settings {
            shift: 1,
            geometry: Geometry::Precise,
            ..Settings::default()
        });
        let [first, second] =
            [10.25, 10.75].map(|x| Tag::new(WORD, Precise { x, y: 5.5, z: 100. }));
        let devices = &mut system.bus.devices;
        for (address, tag) in [(0x1000, first), (0x1004, second)] {
            devices.memory.write(address, 4, WORD);
            let tracker = devices.tracker.as_mut().unwrap();
            tracker.project(tag);
            tracker.follow(Move::StoreGte(14, address));
        }
        for _ in 0..program.len() + 4 {
            system.step().unwrap();
        }
        let devices = &system.bus.devices;
        let tracker = devices.tracker.as_ref().unwrap();
        for (address, tag) in [
            (0x1010, first),
            (0x1014, first),
            (0x1018, Tag::default()),
            (0x101c, first),
            (0x1020, Tag::default()),
        ] {
            assert_eq!(devices.memory.read(address, 4), WORD, "{address:#x}");
            assert_eq!(tracker.memory(address), tag, "{address:#x}");
        }
    }

    #[test]
    fn dma_does_not_take_the_vertex_of_a_word_that_the_cpu_stores() {
        use crate::cpu::Bus;
        use crate::dma::DmaBus;
        use crate::precision::Precise;
        let mut system = System::from_memory(Memory::with_program(&[]));
        system.enhance(Settings {
            shift: 1,
            geometry: Geometry::Precise,
            ..Settings::default()
        });
        let mut port = CpuPort::<true> {
            bus: &mut system.bus,
            accessed: false,
            scheduled: 0,
            now: 0,
            vertex: None,
            result: Ok(()),
        };
        port.bus.devices.gpu_write(0, 0xe407_ffff);
        let corners = [(10.5, 5.5), (200.5, 5.5), (10.5, 150.5)];
        let words = corners.map(|(x, y)| x as u32 | (y as u32) << 16);
        // DMA sends the color and the first corner while the CPU waits to
        // store the second.
        let tag = |i: usize| {
            let (x, y) = corners[i];
            Tag::new(words[i], Precise { x, y, z: 100. })
        };
        port.project_vertex(tag(0));
        port.follow_vertex(Move::StoreGte(14, 0x1000));
        port.project_vertex(tag(1));
        port.follow_vertex(Move::StoreGte(14, 0x1f80_1810));
        port.bus.devices.gpu_write(0, 0x20ff_ffff);
        port.bus.devices.gpu_write(0x1000, words[0]);
        port.write(0x1f80_1810, 4, words[1]);
        port.project_vertex(tag(2));
        port.follow_vertex(Move::StoreGte(14, 0x1f80_1810));
        port.write(0x1f80_1810, 4, words[2]);
        let gpu = &mut system.bus.devices.gpu;
        let last = (0..1024).rev().find(|&x| gpu.scaled(x, 11) != 0);
        assert_eq!(last, Some(400));
    }

    #[test]
    #[ignore = "requires the pinned local US BIOS and PSX_DISC"]
    fn boot_disc() {
        let bios = std::fs::read(format!("firmware/{BIOS_NAME}")).unwrap();
        let disc = ChdDisc::open(std::env::var_os("PSX_DISC").unwrap()).unwrap();
        let mut machine = System::load(BIOS_NAME, &bios, disc).unwrap();
        let mut checkpoint = vec![0; System::STATE_BYTES];
        let mut expected = checkpoint.clone();
        let mut actual = checkpoint.clone();
        for i in 1..=std::env::var("PSX_FRAMES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2)
        {
            let branch = i <= 2 || i % 30 == 0 || (100..=110).contains(&i);
            if branch {
                machine.serialize(&mut checkpoint).unwrap();
            }
            machine.run_frame(0).unwrap();
            if branch {
                machine.serialize(&mut expected).unwrap();
                let audio = machine.audio().to_vec();
                machine
                    .unserialize(&checkpoint)
                    .unwrap_or_else(|e| panic!("frame {i}: {e}"));
                machine.run_frame(0).unwrap();
                machine.serialize(&mut actual).unwrap();
                assert!(expected == actual, "continuation diverged at {i}");
                assert!(audio == machine.audio());
            }
            let (pixels, w, h) = machine.frame();
            if i < 8 || i % 30 == 0 {
                eprintln!(
                    "{i}: cycle={} pc={:08x} status={:08x} cause={:08x} {w}x{h} nonzero={} audio={} ram={}",
                    machine.cpu.cycles(),
                    machine.cpu.pc(),
                    machine.cpu.cop0(12),
                    machine.cpu.cop0(13),
                    pixels.iter().filter(|&&p| p & 0xffffff != 0).count(),
                    machine.audio.len(),
                    blake3::hash(machine.ram())
                );
            }
            assert_eq!(pixels.len(), w * h);
            assert!(!pixels.is_empty());
            assert!(!machine.audio.is_empty());
        }
    }

    #[test]
    #[ignore = "requires the pinned local US BIOS"]
    fn boot_rom_initializes_ram() {
        let bytes = std::fs::read(format!("firmware/{BIOS_NAME}")).unwrap();
        let mut machine = System::power(BIOS_NAME, &bytes).unwrap();
        assert_eq!(machine.cpu().pc(), 0xbfc0_0000);
        assert!(machine.ram().iter().all(|&b| b == 0));
        while machine.cpu().cycles() < 500_000 {
            machine.step().unwrap();
        }
        assert_ne!(&machine.ram()[..8], &[0; 8]);
        assert!(machine.cpu().pc() < machine.ram().len() as u32);
        assert_eq!(machine.cpu().cop0(13) & 0x7c, 0);
    }
}
