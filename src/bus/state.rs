//! Stage RAM as a borrowed slice; copy it once, only after all devices validate.
use super::{Interrupts, Memory, RAM_LEN, control_mask};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

pub(crate) struct MemoryState<'a> {
    ram: &'a [u8],
    scratch: &'a [u8],
    control: [u32; 8],
}

impl Memory {
    pub(crate) fn firmware_id(&self) -> blake3::Hash {
        blake3::hash(&self.bios)
    }
    pub(crate) fn snapshot(&self) -> MemoryState<'_> {
        MemoryState {
            ram: self.ram(),
            scratch: &self.scratch,
            control: self.control,
        }
    }
}

impl<'a> MemoryState<'a> {
    pub(crate) const SIZE: usize = RAM_LEN + 1024 + 32;
    pub(crate) fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.bytes(self.ram)?;
        w.bytes(self.scratch)?;
        w.write(&self.control)
    }
    pub(crate) fn decode(r: &mut Reader<'a>) -> Result<Self> {
        let ram = r.bytes(RAM_LEN)?;
        let scratch = r.bytes(1024)?;
        let control = r.read::<[u32; 8]>()?;
        if control
            .iter()
            .enumerate()
            .any(|(i, v)| v & !control_mask(i) != 0)
        {
            return Err(Error::new(
                r.position(),
                Kind::Invariant("invalid memory control bits"),
            ));
        }
        Ok(Self {
            ram,
            scratch,
            control,
        })
    }
    pub(crate) fn apply(self, memory: &mut Memory) {
        memory.ram.copy_from_slice(self.ram);
        memory.scratch.copy_from_slice(self.scratch);
        memory.control = self.control;
    }
}

impl Interrupts {
    pub(crate) fn levels(&self) -> u16 {
        self.asserted
    }
}

impl State for Interrupts {
    const SIZE: usize = 6;
    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&[self.asserted, self.status, self.enabled])
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let [asserted, status, enabled] = r.read()?;
        if (asserted | status) & !0x7ffu16 != 0 {
            return Err(Error::new(
                r.position(),
                Kind::Invariant("invalid IRQ source"),
            ));
        }
        Ok(Self {
            asserted,
            status,
            enabled,
        })
    }
}
