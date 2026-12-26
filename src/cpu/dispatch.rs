//! Bounded instruction dispatch. As in Beetle PSX 0e58788 cpu_run.h
//! (PSX_DISPATCH_REPLICATE), give each opcode its own successor branch.
//! All paths issue through the same decoder, execute and retirement logic.
use super::{Bus, Cpu};

pub(crate) trait BatchBus: Bus {
    fn accessed(&self) -> bool;
}

// Correctness and stack use must not depend on tail-call elimination.
const CHUNK: u32 = 32;
type Handler<B> = fn(&mut Cpu, &mut B, u64, u32, u32, u32, u64);

// One row of specializations for each high nibble of the dispatch key.
macro_rules! row {
    ($base:expr, $bus:ty) => {
        [
            Cpu::issue_opcode::<{ $base + 0 }, $bus>,
            Cpu::issue_opcode::<{ $base + 1 }, $bus>,
            Cpu::issue_opcode::<{ $base + 2 }, $bus>,
            Cpu::issue_opcode::<{ $base + 3 }, $bus>,
            Cpu::issue_opcode::<{ $base + 4 }, $bus>,
            Cpu::issue_opcode::<{ $base + 5 }, $bus>,
            Cpu::issue_opcode::<{ $base + 6 }, $bus>,
            Cpu::issue_opcode::<{ $base + 7 }, $bus>,
            Cpu::issue_opcode::<{ $base + 8 }, $bus>,
            Cpu::issue_opcode::<{ $base + 9 }, $bus>,
            Cpu::issue_opcode::<{ $base + 10 }, $bus>,
            Cpu::issue_opcode::<{ $base + 11 }, $bus>,
            Cpu::issue_opcode::<{ $base + 12 }, $bus>,
            Cpu::issue_opcode::<{ $base + 13 }, $bus>,
            Cpu::issue_opcode::<{ $base + 14 }, $bus>,
            Cpu::issue_opcode::<{ $base + 15 }, $bus>,
        ]
    };
}

impl Cpu {
    pub(crate) fn run_chunk(&mut self, bus: &mut impl BatchBus, deadline: u64) {
        // Handlers rely on these to go on to a successor. Only the few that can
        // change them check again.
        let chains = self.cache_enabled() && self.next & 3 == 0;
        if let Some(word) = self.begin_step(bus) {
            self.dispatch(bus, deadline, if chains { CHUNK } else { 1 }, word);
        }
    }

    #[inline(always)]
    fn dispatch<B: BatchBus>(&mut self, bus: &mut B, deadline: u64, left: u32, word: u32) {
        let handlers: &[[Handler<B>; 16]; 8] = &const {
            [
                row!(0x00, B),
                row!(0x10, B),
                row!(0x20, B),
                row!(0x30, B),
                row!(0x40, B),
                row!(0x50, B),
                row!(0x60, B),
                row!(0x70, B),
            ]
        };
        let primary = word >> 26;
        let key = if primary == 0 {
            word & 63
        } else {
            64 | primary
        };
        handlers.as_flattened()[key as usize](
            self,
            bus,
            deadline,
            left,
            word,
            self.next,
            self.cycles,
        );
    }

    fn issue_opcode<const KEY: u32, B: BatchBus>(
        &mut self,
        bus: &mut B,
        deadline: u64,
        left: u32,
        word: u32,
        next: u32,
        cycles: u64,
    ) {
        // Carry the two pipeline values in argument registers between issues.
        self.next = next;
        self.cycles = cycles;
        // Expose the known opcode to the decoder without changing any operands.
        let instruction = if KEY < 64 {
            (word & 0x03ff_ffc0) | KEY
        } else {
            (word & 0x03ff_ffff) | (KEY << 26)
        };
        debug_assert_eq!(instruction, word);
        let result = self.execute(bus, instruction);
        self.retire(word, result);

        // Stop before fetching on any boundary. The next begin_step handles
        // misalignment, fills and IRQ arbitration (including COP2 deferral).
        // Only memory operations can synchronize the bus or turn off the
        // instruction cache. Only COP0 can enable an interrupt here, and only
        // COP2 may have deferred one. Only JR and JALR can queue a misaligned
        // PC, and stop before their delay slot.
        let primary = instruction >> 26;
        if self.cycles >= deadline
            || left == 1
            || (primary >= 0x20 && (bus.accessed() || !self.cache_enabled()))
            || (matches!(KEY, 0x08 | 0x09) && self.next & 3 != 0)
            || (matches!(primary, 0x10 | 0x12) && self.irq_pending())
        {
            return;
        }
        let Some(word) = self.valid_word(self.pc) else {
            return;
        };
        self.tick();
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter, add};
            add(Counter::CpuSteps, 1);
            add(Counter::CpuCacheHits, 1);
            add(Counter::CpuInstructions, 1);
            crate::profile::opcode(word);
        }
        self.dispatch(bus, deadline, left - 1, word);
    }
}
