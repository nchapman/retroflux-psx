// SPDX-License-Identifier: GPL-2.0-or-later
use super::Gte;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

impl State for Gte {
    const SIZE: usize = <[i32; 32]>::SIZE + <[u32; 32]>::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.data)?;
        w.write(&self.control)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let data: [i32; 32] = r.read()?;
        let control: [u32; 32] = r.read()?;
        // Reuse register width and FLAG rules. Mirrors have no backing
        // value; replaying their writes would disturb the FIFO and IRs.
        let mut gte = Self::default();
        // Power-on LZCR is zero, unlike a write of zero to LZCS.
        let reset_count = data[30] == 0 && data[31] == 0;
        for reg in 0..32 {
            if !matches!(reg, 15 | 28 | 29) && !(reg == 30 && reset_count) {
                gte.write_data(reg, data[reg] as u32);
            }
            gte.write_control(reg, control[reg]);
        }
        if data != gte.data || control != gte.control {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GTE register or latch"),
            ));
        }
        Ok(gte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use retroflux_state::{decode, encode};

    #[test]
    fn raw_fifos_flags_and_leading_count_survive_restore() {
        let mut gte = Gte::default();
        let mut bytes = [0; Gte::SIZE];
        for i in 0..32 {
            gte.write_control(i, 0x89ab_cdef + i as u32);
            gte.write_data(i, 0xfedc_ba98 + i as u32);
        }
        for source in [0x8000_0000, 0, u32::MAX] {
            gte.write_data(30, source);
            encode(&gte, &mut bytes).unwrap();
            let mut restored: Gte = decode(&bytes).unwrap();
            assert_eq!(gte.data, restored.data);
            assert_eq!(gte.control, restored.control);
            assert_eq!(gte.execute(0x30), restored.execute(0x30));
            assert_eq!(gte.data, restored.data);
            assert_eq!(gte.control, restored.control);
        }
    }

    #[test]
    fn rejects_noncanonical_registers() {
        for (reg, value) in [
            (1, 0xffffu32),
            (15, 1),
            (19, 65536),
            (31, 31),
            (63, 1 << 31),
        ] {
            let mut bytes = [0; Gte::SIZE];
            bytes[reg * 4..reg * 4 + 4].copy_from_slice(&value.to_le_bytes());
            assert!(decode::<Gte>(&bytes).is_err());
        }
    }
}
