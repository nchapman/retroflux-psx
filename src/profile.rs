//! Thread-local work counts, never console state or host timings.
//! Dispatch counts exclude folded instructions; a probe's real steps count
//! normally. See docs/quality.md for the capture and counter conventions.

use std::cell::Cell;

macro_rules! counters {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Counter { $($variant,)+ }
        const NAMES: &[&str] = &[$($name,)+];
    };
}

counters! {
    VideoFrames => "video.frames",
    CpuCycles => "cpu.cycles",
    AudioSamples => "audio.samples",
    BusBiosReads => "bus.bios_reads",
    BusRamReads => "bus.ram_reads",
    BusRamWrites => "bus.ram_writes",
    BusScratchReads => "bus.scratch_reads",
    BusScratchWrites => "bus.scratch_writes",
    CdAudioSamples => "cd.audio_samples",
    CdCddaSectors => "cd.cdda_sectors",
    CdCommands => "cd.commands",
    CdDataSectors => "cd.data_sectors",
    CdSectorTicks => "cd.sector_ticks",
    CdXaSectors => "cd.xa_sectors",
    CpuCacheFillWords => "cpu.cache_fill_words",
    CpuCacheHits => "cpu.cache_hits",
    CpuCacheMisses => "cpu.cache_misses",
    CpuDataReads => "cpu.data_reads",
    CpuDataWrites => "cpu.data_writes",
    CpuExceptions => "cpu.exceptions",
    CpuFoldedCycles => "cpu.folded_cycles",
    CpuFoldedInstructions => "cpu.folded_instructions",
    CpuFoldedTurns => "cpu.folded_turns",
    CpuHaltFetches => "cpu.halt_fetches",
    CpuInstructions => "cpu.instructions",
    CpuInterrupts => "cpu.interrupts",
    CpuMmioReads => "cpu.mmio_reads",
    CpuMmioWrites => "cpu.mmio_writes",
    CpuPollProbes => "cpu.poll_probes",
    CpuPollTurns => "cpu.poll_turns",
    CpuSteps => "cpu.steps",
    CpuUncachedFetches => "cpu.uncached_fetches",
    DmaCdWords => "dist.dma.words.cd",
    DmaGpuWords => "dist.dma.words.gpu",
    DmaListHeaders => "dma.list_headers",
    DmaMdecInWords => "dist.dma.words.mdec_in",
    DmaMdecOutWords => "dist.dma.words.mdec_out",
    DmaOtcWords => "dist.dma.words.otc",
    DmaSpuWords => "dist.dma.words.spu",
    DmaUpdates => "dma.updates",
    GpuBlendedPixels => "gpu.blended_pixels",
    GpuCopyPixels => "gpu.copy_pixels",
    GpuDownloadPixels => "gpu.download_pixels",
    GpuDrawWrites => "gpu.draw_writes",
    GpuFillPixels => "gpu.fill_pixels",
    GpuGp0Commands => "gpu.gp0_commands",
    GpuLineSegments => "dist.gpu.primitive.line_segments",
    GpuModulatedPixels => "gpu.modulated_pixels",
    GpuPaletteEntries => "gpu.palette_entries",
    GpuPublishedPixels => "gpu.published_pixels",
    GpuRasterPixels => "gpu.raster_pixels",
    GpuRectangles => "dist.gpu.primitive.rectangles",
    GpuScanout15Pixels => "gpu.scanout15_pixels",
    GpuScanout24Pixels => "gpu.scanout24_pixels",
    GpuScanoutPixels => "gpu.scanout_pixels",
    GpuTextureSpans => "gpu.texture_spans",
    GpuShortTextureSpans => "gpu.short_texture_spans",
    GpuRawSamples => "gpu.raw_samples",
    GpuShortSamples => "dist.gpu.texture.short",
    GpuFeedbackSamples => "dist.gpu.texture.feedback_guard",
    GpuTailSamples => "dist.gpu.texture.tail",
    GpuHorizontalSamples => "dist.gpu.texture.horizontal",
    GpuGatherSamples => "dist.gpu.texture.gather",
    GpuTextureMisses => "gpu.texture_misses",
    GpuTextureSamples => "gpu.texture_samples",
    GpuTriangles => "dist.gpu.primitive.triangles",
    GpuUploadPixels => "gpu.upload_pixels",
    GteCommands => "gte.commands",
    GteProjectedVertices => "gte.projected_vertices",
    MdecCommands => "mdec.commands",
    MdecDecodeWords => "mdec.decode_words",
    MdecIdctBlocks => "mdec.idct_blocks",
    MediaHunksDecoded => "media.hunks_decoded",
    MediaSectorsRead => "media.sectors_read",
    SpuAdpcmWords => "spu.adpcm_words",
    SpuMixes => "spu.mixes",
    SpuReleasedSteps => "spu.released_steps",
    SpuInterpolations => "spu.interpolations",
    SpuVoiceSteps => "spu.voice_steps",
    SystemBatchAccessExits => "system.batch_access_exits",
    SystemBatchCycles => "system.batch_cycles",
    SystemBatches => "system.batches",
    SystemBatchWindowCycles => "system.batch_window_cycles",
    SystemDmaHaltCycles => "system.dma_halt_cycles",
    SystemIdleDmaSpans => "system.idle_dma_spans",
    SystemPeripheralSteps => "system.peripheral_steps",
    SystemQuietWindows => "system.quiet_windows",
    SystemSingleSteps => "system.single_steps",
    SystemSynchronizations => "system.synchronizations",
}

const N: usize = NAMES.len();
// Primary opcode, SPECIAL function, REGIMM rt, and a separate literal NOP.
const OPCODES: usize = 64 + 64 + 32 + 1;
thread_local! {
    static COUNTS: [Cell<u64>; N] = const { [const { Cell::new(0) }; N] };
    static OPS: [Cell<u64>; OPCODES] = const { [const { Cell::new(0) }; OPCODES] };
}

#[inline]
pub(crate) fn add(counter: Counter, amount: u64) {
    COUNTS.with(|counts| {
        let slot = &counts[counter as usize];
        slot.set(slot.get().wrapping_add(amount));
    });
}

#[inline]
pub(crate) fn opcode(word: u32) {
    let index = match word >> 26 {
        0 if word == 0 => 160,
        0 => 64 + (word & 63),
        1 => 128 + (word >> 16 & 31),
        op => op,
    };
    OPS.with(|ops| {
        let slot = &ops[index as usize];
        slot.set(slot.get().wrapping_add(1));
    });
}

pub(crate) fn record(cycles: u64, samples: usize) {
    add(Counter::VideoFrames, 1);
    add(Counter::CpuCycles, cycles);
    add(Counter::AudioSamples, samples as u64);
}

/// Drain all work on this thread, discarding opcode detail.
pub fn take() -> [(&'static str, u64); N] {
    OPS.with(|ops| ops.iter().for_each(|op| op.set(0)));
    COUNTS.with(|counts| std::array::from_fn(|i| (NAMES[i], counts[i].replace(0))))
}

/// Drain all work, including a distribution of actual instruction dispatches.
pub fn take_detailed() -> Vec<(String, u64)> {
    let ops = OPS.with(|ops| ops.each_ref().map(|op| op.get()));
    let mut counts: Vec<_> = take().map(|(k, v)| (k.to_owned(), v)).into();
    for (i, n) in ops.into_iter().enumerate().skip(2) {
        let name = match i {
            160 => "nop".to_owned(),
            128.. => format!("regimm_{:02x}", i - 128),
            64.. => format!("special_{:02x}", i - 64),
            _ => format!("{i:02x}"),
        };
        counts.push((format!("dist.cpu.opcode.{name}"), n));
    }
    counts
}

#[test]
fn opcode_buckets_are_disjoint_and_drained_with_summary() {
    take();
    for word in [0, 0x40, 0x0401_0000, 0x8c02_0000] {
        opcode(word);
    }
    let rows = take_detailed();
    let map: std::collections::BTreeMap<_, _> = rows.iter().cloned().collect();
    assert_eq!(rows.len(), map.len());
    for op in ["nop", "special_00", "regimm_01", "23"] {
        assert_eq!(map[&format!("dist.cpu.opcode.{op}")], 1);
    }
    opcode(0);
    take();
    assert!(take_detailed().iter().all(|(_, n)| *n == 0));
}
