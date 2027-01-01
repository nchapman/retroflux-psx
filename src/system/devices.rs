//! DMA shares the CPU's physical memory, transfer ports and flow control.

use crate::bus::{Memory, is_patch};
use crate::cd::{Disc, Drive, Track};
use crate::dma::DmaBus;
use crate::gpu::Gpu;
use crate::mdec::Mdec;
use crate::media::{ChdDisc, DiscImage, SectorType};
use crate::precision::Tracker;
use crate::spu::Spu;

pub(super) struct Devices {
    pub memory: Memory,
    pub gpu: Gpu,
    /// Present only while geometry correction is on.
    pub tracker: Option<Tracker>,
    pub mdec: Mdec,
    pub spu: Spu,
    pub cd: Drive,
    #[cfg(feature = "diagnostics")]
    pub watch: Option<retroflux_trace::watch::Watch>,
}

impl Devices {
    pub fn new(memory: Memory) -> Self {
        Self {
            memory,
            gpu: Gpu::default(),
            tracker: None,
            mdec: Mdec::default(),
            spu: Spu::default(),
            cd: Drive::default(),
            #[cfg(feature = "diagnostics")]
            watch: None,
        }
    }

    #[cfg(feature = "diagnostics")]
    pub fn write_ram(
        &mut self,
        physical: u32,
        logical: u32,
        pc: Option<u32>,
        width: u32,
        value: u32,
    ) {
        let Some(watch) = self.watch.as_mut() else {
            return self.memory.write(physical, width, value);
        };
        let target = watch.target();
        let base = u64::from(physical & 0x1f_ffff);
        let lane = target.offset.wrapping_sub(base);
        if lane >= u64::from(width) {
            return self.memory.write(physical, width, value);
        }
        let before = self.memory.ram()[target.offset as usize];
        self.memory.write(physical, width, value);
        let after = self.memory.ram()[target.offset as usize];
        watch.store(
            target,
            u64::from(logical) + lane,
            pc.map(u64::from),
            before,
            after,
        );
    }

    pub fn read_spu(&mut self, address: u32, width: u32) -> u32 {
        let low = u32::from(self.spu.read(address & !1));
        if width == 4 {
            low | (u32::from(self.spu.read(address | 2)) << 16)
        } else {
            low
        }
    }

    pub fn write_spu(&mut self, address: u32, width: u32, value: u32) {
        self.spu.write(address & !1, value as u16);
        if width == 4 {
            self.spu.write(address | 2, (value >> 16) as u16);
        }
    }
}

impl DmaBus for Devices {
    fn ram_read(&mut self, address: u32) -> u32 {
        self.memory.read(address, 4)
    }
    fn ram_write(&mut self, address: u32, value: u32) {
        if let Some(tracker) = &mut self.tracker {
            tracker.overwrite(address & 0x7f_ffff);
        }
        #[cfg(feature = "diagnostics")]
        self.write_ram(address, address, None, 4, value);
        #[cfg(not(feature = "diagnostics"))]
        self.memory.write(address, 4, value);
    }
    fn mdec_can_write(&self) -> bool {
        self.mdec.dma_can_write()
    }
    fn mdec_can_read(&self) -> bool {
        self.mdec.dma_can_read()
    }
    fn mdec_write(&mut self, value: u32) {
        self.mdec.dma_write(value)
    }
    fn mdec_read(&mut self) -> (u32, u32) {
        self.mdec.dma_read()
    }
    fn mdec_read_run(&mut self, address: u32, count: u32) -> u32 {
        let mut words = [(0, 0); 32];
        let count = words.len().min(count as usize);
        let moved = self.mdec.dma_read_run(&mut words[..count]);
        for (at, &(word, offset)) in (address..).step_by(4).zip(&words[..moved]) {
            self.ram_write(at.wrapping_add(offset << 2) & 0x1f_fffc, word);
        }
        moved as u32
    }
    fn gpu_can_write(&self) -> bool {
        self.gpu.dma_ready()
    }
    fn loose(&self) -> bool {
        self.gpu.loose()
    }
    fn gpu_busy_clocks(&self) -> u32 {
        self.gpu.busy_clocks()
    }
    fn gpu_write(&mut self, address: u32, value: u32) {
        if let Some(tracker) = &self.tracker {
            self.gpu.tag(tracker.memory(address & 0x7f_ffff));
        }
        self.gpu.write(0x1f80_1810, value)
    }
    fn gpu_write_run(&mut self, address: u32, count: u32) -> u32 {
        if self.tracker.is_some() {
            return 0;
        }
        let mut words = [0; 64];
        // Up to where RAM repeats.
        let from = address as usize % self.memory.ram().len();
        let (ram, _) = self.memory.ram()[from..].as_chunks::<4>();
        let sent = ram.len().min(words.len()).min(count as usize);
        for (word, bytes) in words.iter_mut().zip(&ram[..sent]) {
            *word = u32::from_le_bytes(*bytes);
        }
        self.gpu.write_loosely(&words[..sent]);
        sent as u32
    }
    fn patch_read(&mut self, address: u32) -> Option<u32> {
        let has = self.memory.has_patches() && is_patch(address);
        has.then(|| self.memory.read(address, 4))
    }
    fn gpu_write_free(&mut self, value: u32) {
        self.gpu.write_free(value);
    }
    fn gpu_read(&mut self) -> u32 {
        self.gpu.read(0x1f80_1810)
    }
    fn cd_read(&mut self) -> u32 {
        self.cd.dma_read()
    }
    fn spu_write(&mut self, value: u32) {
        self.spu.dma_write(value)
    }
    fn spu_read(&mut self) -> u32 {
        self.spu.dma_read()
    }
}

// Keep standalone CHD readers usable by Drive as well as the mounted machine.
macro_rules! drive_media {
    ($image:ty) => {
        impl Disc for $image {
            fn track_count(&self) -> u8 {
                self.tracks().len() as u8
            }
            fn track(&self, number: u8) -> Track {
                let track = self.tracks()[usize::from(number) - 1];
                Track {
                    start_lba: track.start_lba,
                    pregap: track.pregap,
                    stored_pregap: track.stored_pregap,
                    audio: track.kind == SectorType::Audio,
                }
            }
            fn lead_out_lba(&self) -> u32 {
                self.lead_out_lba()
            }
            fn disc_id(&self) -> Option<[u8; 4]> {
                // The only supported region is NTSC-U. Audio-only media has no SCEx.
                (self.tracks()[0].kind == SectorType::Mode2Raw).then_some(*b"SCEA")
            }
            fn read_sector(&mut self, lba: u32) -> std::io::Result<[u8; 2352]> {
                Ok(self.read_sector(lba)?.bytes)
            }
        }
    };
}

drive_media!(ChdDisc);
drive_media!(DiscImage);
