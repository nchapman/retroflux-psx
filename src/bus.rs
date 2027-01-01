//! CPU-visible memory and interrupt lines. See NOTICE-Beetle for provenance.

/// Canonical firmware name used by the NTSC-U profile.
pub const BIOS_NAME: &str = "scph5501.bin";

mod state;
use retroflux_recompiler::CodeMap;
pub(crate) use state::MemoryState;
use std::ops::Range;
pub(crate) const BIOS_LEN: usize = 512 * 1024;
pub(crate) const BIOS_DIGEST: [u8; 32] = [
    0x94, 0xa8, 0x0b, 0x1c, 0xd8, 0x5a, 0xee, 0x38, 0xcf, 0xbe, 0xa0, 0x69, 0xf5, 0x59, 0x1c, 0xbf,
    0x65, 0xb0, 0x93, 0x74, 0xc0, 0x07, 0x5d, 0x35, 0xdb, 0xc4, 0x95, 0x80, 0xc0, 0x1a, 0x18, 0x05,
];
const RAM_LEN: usize = 2 * 1024 * 1024;
/// Where a game's patches have memory of their own, just past the RAM. A
/// console has nothing there.
pub(crate) const PATCH_BASE: u32 = 0x0080_0000;
pub(crate) const PATCH_BYTES: usize = 1 << 20;
const PATCH_END: u32 = PATCH_BASE + PATCH_BYTES as u32 - 1;

/// Physical memories and address configuration registers.
pub struct Memory {
    bios: Box<[u8]>,
    ram: Box<[u8; RAM_LEN]>,
    scratch: [u8; 1024],
    control: [u32; 8],
    // Present while the CPU recompiles, so that it learns of new code.
    code: Option<Box<CodeMap>>,
    // Present while a game runs with patches.
    patches: Option<Box<[u8]>>,
}

impl Memory {
    /// # Errors
    /// Rejects firmware other than the pinned US boot ROM.
    pub fn new(name: &str, bios: &[u8]) -> Result<Self, &'static str> {
        if name != BIOS_NAME {
            return Err("use the exact US BIOS filename scph5501.bin");
        }
        if bios.len() != BIOS_LEN {
            return Err("scph5501.bin: expected a 512 KiB (524288 byte) US BIOS");
        }
        if *blake3::hash(bios).as_bytes() != BIOS_DIGEST {
            return Err("scph5501.bin: BLAKE3 mismatch; supply an unmodified US SCPH-5501 dump");
        }
        Ok(Self::power(bios.into()))
    }

    #[cfg(test)]
    pub(crate) fn with_program(program: &[u32]) -> Self {
        let mut bios = vec![0; BIOS_LEN];
        for (slot, word) in bios.as_chunks_mut::<4>().0.iter_mut().zip(program) {
            slot.copy_from_slice(&word.to_le_bytes());
        }
        Self::power(bios.into())
    }

    fn power(bios: Box<[u8]>) -> Self {
        Self {
            bios,
            ram: vec![0; RAM_LEN].into_boxed_slice().try_into().unwrap(),
            scratch: [0; 1024],
            control: [0; 8],
            code: None,
            patches: None,
        }
    }

    /// Give patches empty memory, or take it away.
    pub(crate) fn mount_patches(&mut self, on: bool) {
        self.patches = on.then(|| vec![0; PATCH_BYTES].into());
    }

    #[inline(always)]
    pub(crate) fn has_patches(&self) -> bool {
        self.patches.is_some()
    }

    /// Part of the memory that a game's patches have, by physical address.
    pub(crate) fn patch_bytes(&self, at: Range<u32>) -> &[u8] {
        let bytes = self.patches.as_deref().expect("mounted patches");
        &bytes[patch_offsets(at)]
    }

    pub(crate) fn patch_memory(&mut self, at: Range<u32>) -> &mut [u8] {
        let bytes = self.patches.as_deref_mut().expect("mounted patches");
        &mut bytes[patch_offsets(at)]
    }

    /// Start or stop following writes to compiled code.
    pub(crate) fn follow_code(&mut self, on: bool) {
        self.code = on.then(|| Box::new(CodeMap::new(RAM_LEN)));
    }

    pub(crate) fn code_map(&mut self) -> Option<&mut CodeMap> {
        self.code.as_deref_mut()
    }

    /// RAM, the scratchpad and the memory of patches, which is empty without
    /// any. Then what is compiled.
    #[inline(always)]
    pub(crate) fn parts(&mut self) -> ([&mut [u8]; 3], Option<&mut CodeMap>) {
        (
            [
                self.ram.as_mut_slice(),
                &mut self.scratch,
                self.patches.as_deref_mut().unwrap_or_default(),
            ],
            self.code.as_deref_mut(),
        )
    }

    /// Exposed system RAM, without its bus mirrors.
    pub fn ram(&self) -> &[u8] {
        self.ram.as_slice()
    }

    /// Read the aligned instruction line containing a physical RAM address.
    pub(crate) fn ram_line(&self, address: u32) -> [u32; 4] {
        let index = (address as usize & (RAM_LEN - 1)) >> 4;
        let line = self.ram.as_chunks::<16>().0[index];
        line.as_chunks::<4>()
            .0
            .first_chunk::<4>()
            .unwrap()
            .map(u32::from_le_bytes)
    }

    /// The same RAM that the CPU and DMA access. Compiled code does not notice.
    #[cfg(test)]
    pub fn ram_mut(&mut self) -> &mut [u8] {
        self.ram.as_mut_slice()
    }

    /// Clear volatile storage without moving host-visible mappings.
    pub fn reset(&mut self) {
        self.ram.fill(0);
        self.scratch.fill(0);
        self.control.fill(0);
    }

    /// Physical accesses only. Device ports are decoded by the machine.
    #[inline(always)]
    pub fn read(&self, address: u32, width: u32) -> u32 {
        if width == 0 || width > 4 - (address & 3) {
            return 0;
        }
        let value = match address {
            0..=0x007f_ffff => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::BusRamReads, 1);
                load(self.ram.as_slice(), address)
            }
            0x1f00_0000..=0x1f7f_ffff => u32::MAX,
            0x1f80_0000..=0x1f80_03ff => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::BusScratchReads, 1);
                load(&self.scratch, address)
            }
            0x1f80_1000..=0x1f80_1023 => {
                // Beetle decodes five offset bits: common delay aliases EXP1.
                let index = (address as usize & 31) >> 2;
                let fixed = if index < 2 { 0x1f00_0000 } else { 0 };
                (self.control[index] | fixed) >> lane(address)
            }
            0x1fc0_0000..=0x1fc7_ffff => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::BusBiosReads, 1);
                load(&self.bios, address)
            }
            PATCH_BASE..=PATCH_END => self
                .patches
                .as_ref()
                .map_or(0, |bytes| load(bytes, address)),
            _ => 0,
        };
        value & mask(width)
    }

    /// Store one to four bytes within a naturally aligned word.
    #[inline(always)]
    pub fn write(&mut self, address: u32, width: u32, value: u32) {
        if width == 0 || width > 4 - (address & 3) {
            return;
        }
        match address {
            0..=0x007f_ffff => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::BusRamWrites, 1);
                store(self.ram.as_mut_slice(), address, width, value);
                if let Some(map) = &mut self.code {
                    map.wrote(address & (RAM_LEN as u32 - 1));
                }
            }
            0x1f80_0000..=0x1f80_03ff => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::BusScratchWrites, 1);
                store(&mut self.scratch, address, width, value)
            }
            0x1f80_1000..=0x1f80_1023 => {
                let index = (address as usize & 31) >> 2;
                let writable = control_mask(index);
                self.control[index] = ((value & mask(width)) << lane(address)) & writable;
            }
            PATCH_BASE..=PATCH_END => {
                if let Some(bytes) = &mut self.patches {
                    store(bytes, address, width, value);
                }
            }
            _ => {}
        }
    }
}

/// Whether a physical address is in the memory that patches have.
pub(crate) fn is_patch(address: u32) -> bool {
    (PATCH_BASE..=PATCH_END).contains(&address)
}

fn patch_offsets(at: Range<u32>) -> Range<usize> {
    (at.start - PATCH_BASE) as usize..(at.end - PATCH_BASE) as usize
}

fn control_mask(index: usize) -> u32 {
    match index {
        0 | 1 => 0x00ff_ffff,
        3 | 5 | 6 => 0x2f1f_ffff,
        _ => u32::MAX,
    }
}

fn lane(address: u32) -> u32 {
    (address & 3) * 8
}

pub(crate) fn mask(width: u32) -> u32 {
    u32::MAX >> (32 - width * 8)
}

// All three memories are power-of-two arrays of complete words. Read the
// containing word once; the caller masks the requested lanes after shifting.
#[inline(always)]
fn load(bytes: &[u8], address: u32) -> u32 {
    let words = bytes.as_chunks::<4>().0;
    let index = (address as usize >> 2) & (words.len() - 1);
    u32::from_le_bytes(words[index]) >> lane(address)
}

#[inline(always)]
fn store(bytes: &mut [u8], address: u32, width: u32, value: u32) {
    let offset = address as usize & (bytes.len() - 1);
    match width {
        4 => bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes()),
        2 => bytes[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes()),
        1 => bytes[offset] = value as u8,
        _ => bytes[offset..offset + 3].copy_from_slice(&value.to_le_bytes()[..3]),
    }
}

/// Edge-latched I_STAT and level-sensitive CPU interrupt output.
#[derive(Default)]
pub struct Interrupts {
    asserted: u16,
    status: u16,
    enabled: u16,
}

impl Interrupts {
    /// Drive one or more source lines to the given level.
    pub fn set(&mut self, bits: u16, high: bool) {
        if high {
            self.status |= bits & !self.asserted;
            self.asserted |= bits;
        } else {
            self.asserted &= !bits;
        }
    }

    /// Level presented to the CPU's first external interrupt input.
    pub fn pending(&self) -> bool {
        self.status & self.enabled != 0
    }

    /// Read I_STAT or I_MASK at the requested byte lane.
    pub fn read(&self, address: u32) -> u32 {
        let bits = if address & 4 == 0 {
            self.status
        } else {
            self.enabled
        };
        (0x1f80_0000 | u32::from(bits)) >> lane(address)
    }

    /// Acknowledge zero bits in I_STAT or replace I_MASK.
    pub fn write(&mut self, address: u32, value: u32) {
        let bits = (value << lane(address)) as u16;
        if address & 4 == 0 {
            self.status &= bits;
        } else {
            self.enabled = bits;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "profile")]
    #[test]
    fn profile_counts_physical_transactions_not_bytes_or_rejected_accesses() {
        use crate::profile::{Counter, take};
        let mut memory = Memory::with_program(&[1]);
        let _ = take();
        memory.write(0x20_0001, 3, 7);
        memory.write(3, 2, 0);
        assert_eq!(memory.read(1, 3), 7);
        assert_eq!(memory.read(3, 2), 0);
        memory.write(0x1f80_0000, 1, 8);
        assert_eq!(memory.read(0x1f80_0000, 4), 8);
        assert_eq!(memory.read(0x1fc0_0000, 4), 1);
        let counts = take();
        for counter in [
            Counter::BusRamReads,
            Counter::BusRamWrites,
            Counter::BusScratchReads,
            Counter::BusScratchWrites,
            Counter::BusBiosReads,
        ] {
            assert_eq!(counts[counter as usize].1, 1);
        }
    }

    #[test]
    fn reject_wrong_name_size_and_contents() {
        let bad = vec![0; BIOS_LEN];
        assert!(Memory::new("scph5500.bin", &bad).is_err());
        assert!(Memory::new(BIOS_NAME, &bad[1..]).is_err());
        assert!(Memory::new(BIOS_NAME, &bad).is_err());
    }

    #[test]
    fn ram_mirrors_share_lanes_but_not_scratch_or_rom() {
        let mut memory = Memory::power(vec![0xa5; BIOS_LEN].into());
        memory.write(0, 4, 0x4433_2211);
        memory.write(0x20_0001, 3, 0x00ab_cdef);
        memory.write(0x40_0002, 2, 0x9988);
        memory.write(0x1f80_0000, 1, 0xff);
        memory.write(0x1fc0_0000, 4, 0);
        assert_eq!(memory.read(0x60_0000, 4), 0x9988_ef11);
        assert_eq!(memory.read(0x1f80_0000, 4), 0xff);
        assert_eq!(memory.read(0x1fc0_0000, 4), 0xa5a5_a5a5);
        let ptr = memory.ram().as_ptr();
        memory.reset();
        assert_eq!(ptr, memory.ram().as_ptr());
        assert_eq!(memory.read(0, 4), 0);
    }

    #[test]
    fn partial_reads_select_only_requested_lanes_at_mirror_boundaries() {
        let mut memory = Memory::power(vec![0; BIOS_LEN].into());
        for base in [0x1f_fffc, 0x7f_fffc, 0x1f80_03fc] {
            memory.write(base, 4, 0xfeab_1280);
            for start in 0..4 {
                for width in 1..=4 - start {
                    let mut expected = [0; 4];
                    expected[..width]
                        .copy_from_slice(&[0x80, 0x12, 0xab, 0xfe][start..start + width]);
                    assert_eq!(
                        memory.read(base + start as u32, width as u32),
                        u32::from_le_bytes(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_bus_cycles_do_not_cross_words() {
        let mut memory = Memory::power(vec![0xff; BIOS_LEN].into());
        for address in [0x1f_ffff, 0x1f80_03ff, 0x1fc7_ffff] {
            for width in [2, 3, 4, 0, 5, u32::MAX] {
                memory.write(address, width, 1);
                assert_eq!(memory.read(address, width), 0);
            }
        }
        assert_eq!(memory.read(0x1f_ffff, 1), 0);
    }

    #[test]
    fn expansion_control_readback_matches_reference_decode() {
        let mut memory = Memory::power(vec![0; BIOS_LEN].into());
        memory.write(0x1f80_1020, 4, 0xff12_3456);
        assert_eq!(memory.read(0x1f80_1000, 4), 0x1f12_3456);
        memory.write(0x1f80_1014, 4, u32::MAX);
        assert_eq!(memory.read(0x1f80_1016, 2), 0x2f1f);
        // PSX_MemWrite8 replaces the register, not just the selected lane.
        memory.write(0x1f80_1015, 1, 0xaa);
        assert_eq!(memory.read(0x1f80_1014, 4), 0xaa00);
    }

    #[test]
    fn acknowledge_requires_a_new_rising_edge_to_retrigger() {
        let mut irq = Interrupts::default();
        irq.set(9, true);
        assert!(!irq.pending());
        irq.write(0x1f80_1074, 8);
        assert!(irq.pending());
        irq.write(0x1f80_1070, !8);
        irq.set(8, true);
        assert!(!irq.pending());
        assert_eq!(irq.read(0x1f80_1070), 0x1f80_0001);
        irq.set(8, false);
        irq.set(8, true);
        assert!(irq.pending());
    }
}
