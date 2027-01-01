use super::*;
use std::collections::BTreeMap;

const DPCR: u32 = BASE + 0x70;
const DICR: u32 = BASE + 0x74;
const GPU_BASE: u32 = BASE + 0x20;
const GPU_IRQ: u32 = 1 << 18;
const GPU_FLAG: u32 = 1 << 26;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Bus {
    ram: BTreeMap<u32, u32>,
    gpu: Vec<(u32, u32)>,
    /// What patches have, and what the GPU got of it.
    patch: BTreeMap<u32, u32>,
    free: Vec<u32>,
    gpu_capacity: usize,
    mdec: Vec<u32>,
    spu: Vec<u32>,
    cd: u32,
    loose: bool,
    gpu_busy: u32,
    /// Longest run of words that the GPU takes at once.
    gpu_run: u32,
    /// The same for the decoder's words.
    mdec_run: u32,
}

impl DmaBus for Bus {
    fn ram_read(&mut self, address: u32) -> u32 {
        self.ram[&address]
    }
    fn ram_write(&mut self, address: u32, value: u32) {
        self.ram.insert(address, value);
    }
    fn mdec_can_write(&self) -> bool {
        true
    }
    fn mdec_can_read(&self) -> bool {
        !self.mdec.is_empty()
    }
    fn mdec_write(&mut self, value: u32) {
        self.mdec.push(value);
    }
    fn mdec_read(&mut self) -> (u32, u32) {
        (self.mdec.pop().unwrap(), u32::MAX)
    }
    fn mdec_read_run(&mut self, address: u32, count: u32) -> u32 {
        let count = count.min(self.mdec_run).min(self.mdec.len() as u32);
        for i in 0..count {
            let (word, offset) = self.mdec_read();
            let at = (address + 4 * i).wrapping_add(offset << 2);
            self.ram_write(at & RAM_MASK & !3, word);
        }
        count
    }
    fn gpu_can_write(&self) -> bool {
        self.gpu.len() < self.gpu_capacity
    }
    fn loose(&self) -> bool {
        self.loose
    }
    fn gpu_busy_clocks(&self) -> u32 {
        self.gpu_busy
    }
    fn gpu_write(&mut self, address: u32, value: u32) {
        self.gpu.push((address, value));
    }
    fn gpu_write_run(&mut self, address: u32, count: u32) -> u32 {
        let count = count.min(self.gpu_run);
        for i in 0..count {
            let address = address + 4 * i;
            self.gpu_write(address, self.ram[&address]);
        }
        count
    }
    fn patch_read(&mut self, address: u32) -> Option<u32> {
        self.patch.get(&address).copied()
    }
    fn gpu_write_free(&mut self, value: u32) {
        self.free.push(value);
    }
    fn gpu_read(&mut self) -> u32 {
        0xfeed
    }
    fn cd_read(&mut self) -> u32 {
        self.cd += 1;
        self.cd
    }
    fn spu_write(&mut self, value: u32) {
        self.spu.push(value);
    }
    fn spu_read(&mut self) -> u32 {
        self.spu.pop().unwrap()
    }
}

fn start(dma: &mut Dma, bus: &mut Bus, index: usize, addr: u32, block: u32, mode: u32) {
    let base = BASE + 16 * index as u32;
    dma.write(base, addr);
    dma.write(base + 4, block);
    dma.write(base + 8, mode | START);
    dma.advance(0, bus);
}

#[test]
fn mmio_lanes_aliases_and_reserved_bits() {
    let mut dma = Dma::default();
    assert_eq!(dma.read(DPCR), 0);
    dma.write(BASE, 0xaabb_ccdd);
    assert_eq!(dma.read(BASE + 1), 0xbbcc);
    dma.write(BASE + 5, 0x1234);
    assert_eq!(dma.read(BASE + 4), 0x123400);
    dma.write(BASE + 12, u32::MAX);
    assert_eq!(dma.read(BASE + 8), 0x7177_0703);
    dma.write(BASE + 0x68, u32::MAX);
    assert_eq!(dma.read(BASE + 0x6c), 0x5100_0002);
    dma.write(DICR, u32::MAX);
    assert_eq!(dma.read(DICR), 0x80ff_803f);
    dma.write(DPCR + 8, 123);
    assert_eq!(dma.read(DPCR + 8), 0);
}

#[test]
fn otc_requires_trigger_and_enable_and_links_backwards() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    start(&mut dma, &mut bus, OTC, 0x20_0008, 3, 0);
    dma.write(DPCR, 0x0800_0000);
    dma.advance(128, &mut bus);
    assert!(bus.ram.is_empty());
    dma.write(DPCR, 0);
    dma.write(BASE + 0x68, START | TRIGGER);
    dma.advance(0, &mut bus);
    assert!(bus.ram.is_empty());
    dma.write(DPCR, 0x0800_0000);
    dma.advance(128, &mut bus);
    assert_eq!(bus.ram, BTreeMap::from([(8, 4), (4, 0), (0, ADDRESS)]));
    assert_eq!(dma.read(BASE + 0x68), 2);
    assert!(!dma.may_write_ram());
}

#[test]
fn gpu_backpressure_checkpoint_and_same_tick_ack() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram.extend([(0, 1), (4, 2), (8, 3), (12, 4)]);
    dma.write(DPCR, 0x800);
    dma.write(DICR, MASTER_IRQ | GPU_IRQ);
    start(&mut dma, &mut bus, GPU, 0, 0x20002, BLOCK | FROM_RAM);
    assert!(!dma.cpu_halted(&bus));
    bus.gpu_capacity = 1;
    assert!(dma.cpu_halted(&bus));
    dma.advance(128, &mut bus);
    assert_eq!(bus.gpu, [(0, 1), (4, 2)]);
    assert_eq!(dma.read(GPU_BASE), 8);
    assert_eq!(dma.read(GPU_BASE + 4), 0x10002);
    assert!(!dma.irq());
    let mut branch = (dma.clone(), bus.clone());
    dma.advance(128, &mut bus);
    assert!(dma.gpu_busy());
    for (d, b) in [(&mut dma, &mut bus), (&mut branch.0, &mut branch.1)] {
        b.gpu_capacity = 4;
        d.advance(128, b);
        assert!(d.irq());
        assert!(!d.gpu_busy());
        assert_eq!(d.read(DICR), 0x8000_0000 | GPU_FLAG | GPU_IRQ | MASTER_IRQ);
        d.write(DICR, GPU_FLAG | GPU_IRQ | MASTER_IRQ);
        assert!(!d.irq());
    }
    assert_eq!((dma, bus), branch);
}

#[test]
fn list_headers_charge_time_but_empty_nodes_do_not_transfer_words() {
    let mut dma = Dma::default();
    let mut bus = Bus {
        gpu_capacity: 1,
        ..Bus::default()
    };
    for a in (0..20).step_by(4) {
        bus.ram.insert(a, a + 4);
    }
    bus.ram.extend([(20, 0x02ff_ffff), (24, 111), (28, 222)]);
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
    assert_eq!(dma.read(GPU_BASE), ADDRESS);
    assert!(bus.gpu.is_empty());
    dma.advance(1, &mut bus);
    assert!(bus.gpu.is_empty());
    dma.advance(2, &mut bus);
    assert_eq!(bus.gpu, [(24, 111), (28, 222)]);
    assert!(!dma.gpu_busy());
    assert_eq!(dma.next_event_in(), 125);
}

#[test]
fn empty_list_completes_but_invalid_header_forces_irq() {
    let mut dma = Dma::default();
    let mut bus = Bus {
        gpu_capacity: 1,
        ..Bus::default()
    };
    dma.write(DPCR, 0x800);
    dma.write(DICR, GPU_IRQ);
    start(&mut dma, &mut bus, GPU, ADDRESS, 0, LIST | FROM_RAM);
    assert_eq!(dma.read(DICR), GPU_IRQ | GPU_FLAG);
    assert!(!dma.irq());
    dma.write(DICR, MASTER_IRQ);
    assert!(dma.irq());
    dma.write(DICR, GPU_FLAG);
    start(&mut dma, &mut bus, GPU, 0x80_0000, 0, LIST | FROM_RAM);
    assert_eq!(dma.read(DICR), 0x8000_8000);
    dma.write(DICR, 0);
    assert!(!dma.irq());
}

#[test]
fn cd_zero_count_wraps_and_chopping_exposes_progress_without_halt() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    dma.write(DPCR, 0x8000);
    start(&mut dma, &mut bus, CD, 0, 0, CHOP);
    assert_eq!(bus.cd, 8);
    assert_eq!(dma.read(BASE + 0x30), 32);
    assert_eq!(dma.read(BASE + 0x34), 0xfff8);
    assert!(!dma.cpu_halted(&bus));
    assert!(dma.may_write_ram());
    dma.advance(8, &mut bus);
    assert_eq!(bus.cd, 8);
    dma.advance(1, &mut bus);
    assert_eq!(bus.ram[&32], 9);
}

#[test]
fn spu_restart_drains_old_direction_then_uses_new_registers() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram.extend([(0, 11), (4, 22), (8, 33)]);
    dma.write(DPCR, 0x80000);
    start(&mut dma, &mut bus, SPU, 0, 3, FROM_RAM);
    assert_eq!(bus.spu, [11, 22]);
    assert!(dma.cpu_halted(&bus));
    start(&mut dma, &mut bus, SPU, 16, 1, 0);
    assert_eq!(bus.spu, [11, 22]);
    assert_eq!(bus.ram[&16], 33);
    assert!(!dma.cpu_halted(&bus));
}

#[test]
fn simultaneous_mdec_channels_run_in_order_and_scatter_output() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram.insert(0, 42);
    start(&mut dma, &mut bus, MDEC_OUT, 12, 1, 0);
    start(&mut dma, &mut bus, MDEC_IN, 0, 1, FROM_RAM);
    dma.write(DPCR, 0x8f);
    dma.advance(128, &mut bus);
    assert_eq!(bus.ram[&8], 42);
    assert!(!dma.may_write_ram());
}

#[test]
fn gpu_read_steals_cycles_and_completes_on_last_word() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0x10040, BLOCK);
    assert_eq!(bus.ram.len(), 57);
    assert_eq!(dma.cycle_steal(&bus), 63);
    dma.advance(7, &mut bus);
    assert_eq!(bus.ram[&252], 0xfeed);
    assert_eq!(dma.cycle_steal(&bus), 0);
    assert!(!dma.gpu_busy());
}

#[test]
fn forced_stop_finishes_only_in_flight_block_without_completion_irq() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    dma.write(DPCR, 0x8000);
    dma.write(DICR, MASTER_IRQ | (1 << 19));
    start(&mut dma, &mut bus, CD, 0, 0x2000a, BLOCK);
    assert_eq!(bus.cd, 8);
    dma.write(BASE + 0x38, FROM_RAM);
    dma.advance(0, &mut bus);
    dma.advance(128, &mut bus);
    assert_eq!(bus.cd, 10);
    assert_eq!(dma.read(BASE + 0x34), 0x1000a);
    assert!(!dma.irq());
}

#[test]
fn unsupported_expansion_channel_stays_pending() {
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    dma.write(DPCR, 0x0080_0000);
    start(&mut dma, &mut bus, 5, 0, 1, TRIGGER);
    dma.advance(128, &mut bus);
    assert_eq!(dma.read(BASE + 0x58), START | TRIGGER);
    assert!(bus.ram.is_empty());
}

#[test]
fn completed_channel_pays_final_word_debt_even_after_restore() {
    use retroflux_state::{State, decode, encode};
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram.extend([(0, 11), (4, 22)]);
    dma.write(DPCR, 0x80000);
    // Two 48-cycle words complete on the initial 64-cycle kick.
    start(&mut dma, &mut bus, SPU, 0, 2, FROM_RAM);
    assert!(dma.idle());
    assert_eq!(bus.spu, [11, 22]);
    let mut bytes = [0; Dma::SIZE];
    encode(&dma, &mut bytes).unwrap();
    let mut restored = decode::<Dma>(&bytes).unwrap();
    for d in [&mut dma, &mut restored] {
        d.advance(31, &mut bus);
        assert_eq!(d.channels[SPU].transfer.clocks, -1);
        d.advance(1, &mut bus);
        assert_eq!(d.channels[SPU].transfer.clocks, 0);
        d.advance(96, &mut bus);
        assert_eq!(d.next_event_in(), EVENT_CLOCKS);
    }
    assert_eq!(dma, restored);
    assert_eq!(bus.spu, [11, 22]);
}

#[test]
fn snapshot_resumes_word_debt_and_same_tick_restart() {
    use retroflux_state::{State, decode, encode};
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram.extend([(0, 11), (4, 22), (8, 33)]);
    dma.write(DPCR, 0x80000);
    start(&mut dma, &mut bus, SPU, 0, 3, FROM_RAM);
    dma.advance(7, &mut bus);
    dma.write(BASE + 0x40, 16);
    dma.write(BASE + 0x44, 1);
    dma.write(BASE + 0x48, START);
    let mut bytes = [0; Dma::SIZE];
    encode(&dma, &mut bytes).unwrap();
    let mut branch = (decode::<Dma>(&bytes).unwrap(), bus.clone());
    assert_eq!(dma, branch.0);
    for (d, b) in [(&mut dma, &mut bus), (&mut branch.0, &mut branch.1)] {
        assert_eq!(d.next_event_in(), 121);
        d.advance(0, b);
        assert_eq!(b.ram[&16], 33);
        d.advance(121, b);
    }
    assert_eq!((dma, bus), branch);
}

#[test]
fn snapshot_rejects_bad_phase_registers_debt_kick_and_drain_padding() {
    use retroflux_state::{State, decode, encode};
    let mut bytes = [0; Dma::SIZE];
    encode(&Dma::default(), &mut bytes).unwrap();
    for (offset, value) in [
        (8, 128),
        (9, 128),
        (16, 1),
        (21, 4),
        (31, 1),
        (39, 1),
        (40, 2),
        (41, 1),
    ] {
        let mut bad = bytes;
        bad[offset] = value;
        assert!(decode::<Dma>(&bad).is_err(), "offset {offset}");
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_separates_stalled_updates_headers_and_payloads() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut dma = Dma::default();
    let mut bus = Bus::default();
    bus.ram
        .extend([(0, 4), (4, 0x02ff_ffff), (8, 11), (12, 22)]);
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
    bus.gpu_capacity = 2;
    dma.advance(128, &mut bus);
    let counts = take();
    assert_eq!(counts[Counter::DmaUpdates as usize].1, 2);
    assert_eq!(counts[Counter::DmaListHeaders as usize].1, 2);
    assert_eq!(counts[Counter::DmaGpuWords as usize].1, 2);
}

fn loose_bus() -> Bus {
    Bus {
        gpu_capacity: usize::MAX,
        loose: true,
        ..Bus::default()
    }
}

#[test]
fn a_loose_list_is_sent_at_once_but_ends_when_its_time_has_passed() {
    let mut dma = Dma::default();
    let mut bus = loose_bus();
    for node in 0..20 {
        let next = if node == 19 { ADDRESS } else { node * 8 + 8 };
        bus.ram
            .extend([(node * 8, 1 << 24 | next), (node * 8 + 4, node)]);
    }
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
    assert_eq!(bus.gpu.len(), 20);
    assert!(!dma.cpu_halted(&bus));
    // Twenty headers and words take 320 clocks, 64 of them up front.
    assert_eq!(dma.quiet_clocks(0, false, &bus), 384);
    dma.advance(256, &mut bus);
    assert!(dma.gpu_busy());
    dma.advance(128, &mut bus);
    assert!(!dma.gpu_busy());
    assert_eq!(dma.quiet_clocks(0, false, &bus), u32::MAX);
}

#[test]
fn runs_of_words_leave_a_loose_transfer_where_single_words_do() {
    let send = |gpu_run, mode, block| {
        let mut dma = Dma::default();
        let mut bus = Bus {
            gpu_run,
            ..loose_bus()
        };
        bus.ram.extend((0..64).map(|i| (4 * i, i)));
        bus.ram
            .extend([(0, 9 << 24 | 0x80), (0x80, 20 << 24 | ADDRESS)]);
        dma.write(DPCR, 0x800);
        start(&mut dma, &mut bus, GPU, 0, block, mode | FROM_RAM);
        let quiet = dma.quiet_clocks(0, false, &bus);
        dma.advance(quiet, &mut bus);
        (dma, bus.gpu, quiet)
    };
    for (mode, block) in [(LIST, 0), (BLOCK, 0x2_0010), (0, 40)] {
        let words = send(0, mode, block);
        for run in [1, 7, 64] {
            assert_eq!(send(run, mode, block), words, "{mode:x} by {run}");
        }
    }
}

#[test]
fn runs_of_decoded_words_leave_a_transfer_where_single_words_do() {
    // The last one goes past the end of RAM, into its mirror.
    for (loose, base) in [(false, 0x100), (true, 0x100), (false, 0x1f_ffe0)] {
        let receive = |mdec_run| {
            let mut dma = Dma::default();
            let mut bus = Bus {
                mdec_run,
                loose,
                mdec: (0..96).collect(),
                ..Bus::default()
            };
            dma.write(DPCR, 0x80);
            dma.write(DICR, MASTER_IRQ | 1 << 17);
            start(&mut dma, &mut bus, MDEC_OUT, base, 0x3_0020, BLOCK);
            let mut steps = Vec::new();
            for _ in 0..12 {
                dma.advance(7, &mut bus);
                steps.push((dma.clone(), bus.ram.clone(), dma.irq()));
            }
            assert!(dma.irq());
            steps
        };
        let words = receive(0);
        for run in [1, 7, 32] {
            assert!(receive(run) == words, "loose {loose} at {base:x} by {run}");
        }
    }
}

#[test]
fn a_loose_list_waits_for_the_drawing_that_it_asked_for() {
    let mut dma = Dma::default();
    let mut bus = loose_bus();
    bus.ram.extend([(0, 1 << 24 | ADDRESS), (4, 7)]);
    bus.gpu_busy = AHEAD;
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
    assert!(bus.gpu.is_empty());
    assert_eq!(dma.quiet_clocks(0, false, &bus), AHEAD);
    bus.gpu_busy = 0;
    dma.advance(AHEAD, &mut bus);
    assert_eq!(bus.gpu, [(4, 7)]);
}

#[test]
fn a_loose_list_passes_empty_nodes_while_the_gpu_draws() {
    const NODES: u32 = 1000;
    let mut dma = Dma::default();
    let mut bus = loose_bus();
    bus.ram.extend((0..NODES).map(|i| (4 * i, 4 * (i + 1))));
    bus.ram
        .extend([(4 * NODES, 1 << 24 | ADDRESS), (4 * NODES + 4, 7)]);
    bus.gpu_busy = 10 * AHEAD;
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
    let mut clocks = 0;
    while dma.channels[GPU].transfer.base != 4 * NODES {
        let quiet = dma.quiet_clocks(0, false, &bus);
        assert!(quiet < 2 * AHEAD, "waits {quiet} for the GPU");
        dma.advance(quiet, &mut bus);
        clocks += quiet;
    }
    assert!(clocks <= 10 * NODES);
    // What the last node has for the GPU must wait.
    dma.advance(AHEAD, &mut bus);
    assert!(bus.gpu.is_empty());
    assert!(dma.quiet_clocks(0, false, &bus) >= bus.gpu_busy);
    bus.gpu_busy = 0;
    dma.advance(2 * AHEAD, &mut bus);
    assert_eq!(bus.gpu, [(4 * NODES + 4, 7)]);
}

#[test]
fn only_loose_transfers_that_hold_the_bus_halt_the_cpu() {
    for (index, mode, halts) in [
        (GPU, BLOCK | FROM_RAM, true),
        (OTC, TRIGGER, true),
        (SPU, BLOCK | FROM_RAM, false),
    ] {
        let mut dma = Dma::default();
        let mut bus = loose_bus();
        bus.ram.extend((0..256).map(|i| (4 * i, i)));
        dma.write(DPCR, 0x0888_8888);
        start(&mut dma, &mut bus, index, 0x100, 0x1_0080, mode);
        assert_eq!(dma.cpu_halted(&bus), halts, "channel {index}");
        dma.advance(0x80 * 48, &mut bus);
        assert!(!dma.cpu_halted(&bus), "channel {index}");
    }
}

#[test]
fn a_loose_sound_transfer_goes_on_after_each_block() {
    let mut dma = Dma::default();
    let mut bus = loose_bus();
    bus.ram.extend((0..32).map(|i| (4 * i, i)));
    dma.write(DPCR, 0x8_0000);
    start(&mut dma, &mut bus, SPU, 0, 0x2_0010, BLOCK | FROM_RAM);
    assert_eq!(bus.spu.len(), 16);
    let quiet = dma.quiet_clocks(0, false, &bus);
    assert!(quiet >= 16 * 48 - 64);
    dma.advance(quiet, &mut bus);
    // The last word, which ends the transfer, keeps to its time.
    assert_eq!(bus.spu.len(), 31);
    let quiet = dma.quiet_clocks(0, false, &bus);
    assert!(quiet >= 15 * 48 - EVENT_CLOCKS);
    dma.advance(quiet, &mut bus);
    assert_eq!(bus.spu.len(), 32);
    assert_eq!(dma.channels[SPU].transfer.control & START, 0);
}

#[test]
fn loose_sound_and_disc_transfers_end_when_exact_ones_do() {
    let end = |loose, index, mode, block| {
        let mut dma = Dma::default();
        let mut bus = Bus {
            loose,
            ..Bus::default()
        };
        bus.ram.extend((0..256).map(|i| (4 * i, i)));
        dma.write(DPCR, 0x0888_8888);
        dma.write(DICR, MASTER_IRQ | 1u32 << (16 + index));
        start(&mut dma, &mut bus, index, 0, block, mode);
        let mut clocks = 0;
        while !dma.irq() {
            dma.advance(EVENT_CLOCKS, &mut bus);
            clocks += EVENT_CLOCKS;
            assert!(clocks < 1 << 20, "never ends");
        }
        (clocks, bus.spu, bus.cd)
    };
    for (index, mode, block) in [
        (SPU, BLOCK | FROM_RAM, 0x1_0010),
        (SPU, BLOCK | FROM_RAM, 0x8_0010),
        (SPU, BLOCK | FROM_RAM, 0x4_0001),
        (CD, BLOCK, 0x1_0080),
        (CD, CHOP, 0x80),
    ] {
        assert_eq!(
            end(true, index, mode, block),
            end(false, index, mode, block),
            "channel {index}, mode {mode:x}, block {block:x}"
        );
    }
}

#[test]
fn a_loose_transfer_that_waits_for_drawing_leaves_the_cpu_running() {
    let mut dma = Dma::default();
    let mut bus = loose_bus();
    bus.ram.extend((0..256).map(|i| (4 * i, i)));
    bus.gpu_busy = AHEAD;
    dma.write(DPCR, 0x800);
    start(&mut dma, &mut bus, GPU, 0, 0x1_0010, BLOCK | FROM_RAM);
    assert!(bus.gpu.is_empty());
    assert!(!dma.cpu_halted(&bus));
    assert_eq!(dma.cycle_steal(&bus), 0);
    bus.gpu_busy = 0;
    dma.advance(AHEAD, &mut bus);
    assert_eq!(bus.gpu.len(), 16);
}

#[test]
fn a_list_may_lead_through_patch_memory_and_that_takes_no_time() {
    for loose in [false, true] {
        let run = |patch: &[(u32, u32)], first| {
            let mut dma = Dma::default();
            let mut bus = Bus {
                gpu_capacity: 9,
                loose,
                patch: patch.iter().copied().collect(),
                ..Bus::default()
            };
            bus.ram.extend([(0, first), (16, 0x01ff_ffff), (20, 7)]);
            dma.write(DPCR, 0x800);
            dma.write(DICR, GPU_IRQ);
            start(&mut dma, &mut bus, GPU, 0, 0, LIST | FROM_RAM);
            let clocks = dma.channels[GPU].transfer.clocks;
            (bus.gpu, bus.free, clocks, dma.read(DICR))
        };
        let through = [(0x80_0000, 0x0200_0010), (0x80_0004, 5), (0x80_0008, 6)];
        let (game, free, clocks, flags) = run(&through, 0x0080_0000);
        assert_eq!((game, free), (vec![(20, 7)], vec![5, 6]));
        assert_eq!((clocks, flags), {
            let (_, _, clocks, flags) = run(&[], 16);
            (clocks, flags)
        });
        // Around in a circle, and to where there is nothing.
        for lost in [&[(0x80_0000, 0x0080_0000)][..], &[]] {
            assert_eq!(run(lost, 0x0080_0000).3 & 1 << 15, 1 << 15);
        }
    }
}
