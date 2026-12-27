//! Finds, links, runs and discards blocks. Knows nothing about host code.

#![allow(
    unsafe_code,
    reason = "generated code calls back with pointers that `run` made"
)]

use crate::CodeMap;
use crate::host::Code;
use crate::ir::{Block, Builder};
use std::collections::HashMap;
use std::ffi::c_void;

/// A range of guest addresses backed by plain host memory.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    /// Addresses belong to it if `address & mask == value`.
    pub mask: u32,
    /// See `mask`.
    pub value: u32,
    /// Bytes in the region, a power of two. Its addresses repeat every `size`.
    pub size: u32,
    /// Whether code can run from it. Its writes go through a [`CodeMap`].
    pub holds_code: bool,
}

impl Region {
    pub(crate) fn contains(&self, address: u32) -> bool {
        address & self.mask == self.value
    }
}

/// What generated code can reach directly.
#[derive(Clone, Debug)]
pub struct Layout {
    /// Guest registers, of 32 bits each. At most 64.
    pub slots: usize,
    /// At most two. Put the busiest first. Only the first can hold code.
    pub regions: Vec<Region>,
}

/// A core, as generated code sees it. The methods return the same memory for
/// as long as one [`Compiler::run`] lasts.
pub trait Machine {
    /// Every register that a block can name, by slot.
    fn registers(&mut self) -> &mut [u32];
    /// The memory behind `layout.regions[index]`.
    fn region(&mut self, index: usize) -> &mut [u8];
    /// Compiled words of the region that holds code.
    fn code_map(&mut self) -> &mut CodeMap;
    /// A read that missed its region. Return the low bytes of the result.
    fn load(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, note: u8) -> u32;
    /// A write that missed its region or touches compiled code.
    fn store(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, value: u32);
    /// Whatever the core chose to leave to Rust with [`Builder::call`].
    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32;
}

/// Guest time during a call from generated code.
pub struct Clock<'a> {
    runtime: &'a mut Runtime,
    offset: u32,
}

impl Clock<'_> {
    /// The current cycle.
    #[inline]
    #[must_use]
    pub fn now(&self) -> u64 {
        self.runtime.now() + u64::from(self.offset)
    }

    /// Spend more cycles than the block accounts for, or fewer.
    #[inline]
    pub fn charge(&mut self, cycles: i32) {
        self.runtime.budget = self.runtime.budget.saturating_sub(cycles);
    }

    /// Leave generated code at the end of this block, whatever time remains.
    #[inline]
    pub fn stop(&mut self) {
        let left = self.runtime.budget;
        if left > 0 {
            self.runtime.budget = 0;
            self.runtime.deadline -= u64::from(left.unsigned_abs());
        }
    }
}

type LoadFn = extern "C" fn(*mut Runtime, u32, u32) -> u32;
type StoreFn = extern "C" fn(*mut Runtime, u32, u32, u32);
type CallFn = extern "C" fn(*mut Runtime, u32, u32, u32) -> u32;

/// Shared with generated code, which knows these offsets.
#[repr(C)]
pub(crate) struct Runtime {
    pub budget: i32,
    unused: u32,
    pub deadline: u64,
    pub load: LoadFn,
    pub store: StoreFn,
    pub call: CallFn,
    pub targets: *const Target,
    machine: *mut c_void,
    pub registers: *mut u32,
    pub regions: [*mut u8; 2],
    pub pages: *const u8,
}

impl Runtime {
    fn now(&self) -> u64 {
        self.deadline.wrapping_sub_signed(i64::from(self.budget))
    }
}

/// Where to find the block for an address that was computed.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub pc: u32,
    pub code: usize,
}

/// In place of a site, when the core has to interpret.
pub(crate) const INTERPRET: u32 = u32::MAX;

pub(crate) const TARGETS: usize = 4096;
// No guest instruction starts at an odd address.
const NO_TARGET: Target = Target { pc: 1, code: 0 };

/// Packs what a call needs to know about an access into one argument.
pub(crate) fn describe(access: &crate::Access) -> u32 {
    access.width.bytes() | u32::from(access.note) << 8 | access.clock.min(0xffff) << 16
}

extern "C" fn load<M: Machine>(runtime: *mut Runtime, address: u32, about: u32) -> u32 {
    // SAFETY: `run` made the runtime and its machine pointer from exclusive
    // borrows of these types, which last until generated code returns.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    let mut clock = Clock {
        runtime,
        offset: about >> 16,
    };
    machine.load(&mut clock, address, about & 0xff, (about >> 8) as u8)
}

extern "C" fn store<M: Machine>(runtime: *mut Runtime, address: u32, about: u32, value: u32) {
    // SAFETY: as for `load`.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    let mut clock = Clock {
        runtime,
        offset: about >> 16,
    };
    machine.store(&mut clock, address, about & 0xff, value);
    if machine.code_map().is_stale() {
        clock.stop();
    }
}

extern "C" fn call<M: Machine>(runtime: *mut Runtime, id: u32, offset: u32, arg: u32) -> u32 {
    // SAFETY: as for `load`.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    machine.call(&mut Clock { runtime, offset }, id, arg)
}

/// Where a block stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Left {
    /// The guest address to go on from.
    pub pc: u32,
    /// The cycle at that point. It can be past the deadline.
    pub now: u64,
    /// The core has to interpret the instruction there.
    pub interpret: bool,
}

/// Counts for tuning. They never influence execution.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Blocks generated.
    pub blocks: u64,
    /// Addresses that the core chose to interpret.
    pub declined: u64,
    /// Blocks discarded because their source changed.
    pub discarded: u64,
    /// Times that the whole cache was emptied.
    pub emptied: u64,
    /// Entries from Rust into generated code.
    pub runs: u64,
}

struct Compiled {
    pc: u32,
    // None: the core will interpret from here.
    code: Option<u32>,
    sources: Vec<(u32, u32)>,
    // Sites that jump straight here.
    incoming: Vec<u32>,
}

struct Site {
    branch: u32,
    pc: u32,
    linked: bool,
}

/// Generated code for one machine.
pub struct Compiler {
    code: Code,
    layout: Layout,
    blocks: Vec<Compiled>,
    by_pc: HashMap<u32, u32, Spread>,
    by_page: HashMap<u32, Vec<u32>, Spread>,
    sites: Vec<Site>,
    targets: Box<[Target]>,
    stats: Stats,
}

/// Addresses are already distinct. Spread them without the cost of `SipHash`.
#[derive(Clone, Copy, Default)]
struct Spread;

#[derive(Default)]
struct Spreader(u64);

impl std::hash::BuildHasher for Spread {
    type Hasher = Spreader;
    fn build_hasher(&self) -> Spreader {
        Spreader(0)
    }
}

impl std::hash::Hasher for Spreader {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u32(self.0 as u32 ^ u32::from(byte));
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(20);
    }
}

impl Compiler {
    /// `None` if we cannot generate code for this host, or it does not let us.
    ///
    /// # Panics
    /// If the layout breaks a limit documented on [`Layout`].
    #[must_use]
    pub fn new(layout: Layout) -> Option<Self> {
        assert!(layout.slots <= 64, "too many registers");
        assert!(layout.regions.len() <= 2, "too many regions");
        for (i, region) in layout.regions.iter().enumerate() {
            assert!(region.size.is_power_of_two() && region.size >= 256);
            assert!(!region.holds_code || i == 0, "code outside region 0");
        }
        Some(Self {
            code: Code::new(16 << 20)?,
            layout,
            blocks: Vec::new(),
            by_pc: HashMap::default(),
            by_page: HashMap::default(),
            sites: Vec::new(),
            targets: vec![NO_TARGET; TARGETS].into(),
            stats: Stats::default(),
        })
    }

    /// Counts since the start.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Discard everything, for example when guest memory was replaced.
    pub fn clear(&mut self, map: &mut CodeMap) {
        map.clear();
        self.code.clear();
        self.blocks.clear();
        self.by_pc.clear();
        self.by_page.clear();
        self.sites.clear();
        self.targets.fill(NO_TARGET);
        self.stats.emptied += 1;
    }

    /// Run guest code from `pc` until about `deadline`.
    ///
    /// `translate` is called for an address seen for the first time. If it
    /// records nothing then the answer is `None`, now and later: interpret at
    /// least one instruction instead.
    ///
    /// # Panics
    /// If the machine does not match the layout.
    pub fn run<M: Machine>(
        &mut self,
        machine: &mut M,
        pc: u32,
        now: u64,
        deadline: u64,
        translate: impl FnOnce(&mut M, &Builder),
    ) -> Option<Left> {
        if machine.code_map().is_stale() {
            self.discard(machine.code_map());
        }
        let block = match self.by_pc.get(&pc) {
            Some(&block) => block,
            None => {
                let builder = Builder::new(self.layout.slots);
                translate(machine, &builder);
                self.add(pc, &builder.finish(), machine.code_map())
            }
        };
        let entry = self.blocks[block as usize].code?;
        self.targets[target_index(pc)] = Target {
            pc,
            code: self.code.address(entry),
        };
        self.stats.runs += 1;

        let budget = deadline.saturating_sub(now).min(1 << 30) as i32;
        let mut runtime = Runtime {
            budget,
            unused: 0,
            deadline: now + u64::from(budget.unsigned_abs()),
            load: load::<M>,
            store: store::<M>,
            call: call::<M>,
            targets: self.targets.as_ptr(),
            machine: std::ptr::from_mut(machine).cast(),
            registers: std::ptr::null_mut(),
            regions: [std::ptr::null_mut(); 2],
            pages: std::ptr::null(),
        };
        // Generated code checks no bounds, so these checks are what makes it
        // stay inside.
        let registers = machine.registers();
        assert!(registers.len() >= self.layout.slots);
        runtime.registers = registers.as_mut_ptr();
        for (i, region) in self.layout.regions.iter().enumerate() {
            let memory = machine.region(i);
            assert_eq!(memory.len(), region.size as usize);
            runtime.regions[i] = memory.as_mut_ptr();
            if region.holds_code {
                let map = machine.code_map();
                assert_eq!(map.size(), region.size as usize);
                runtime.pages = map.pages().as_ptr();
            }
        }
        let (pc, site) = self.code.run(&mut runtime, self.code.address(entry));
        if site != 0 && site != INTERPRET {
            self.link(site - 1);
        }
        Some(Left {
            pc,
            now: runtime.now(),
            interpret: site == INTERPRET,
        })
    }

    fn add(&mut self, pc: u32, block: &Block, map: &mut CodeMap) -> u32 {
        let mut code = None;
        if block.ops.is_empty() {
            self.stats.declined += 1;
        } else {
            let mut emitted = self.code.emit(block, &self.layout, self.sites.len() as u32);
            if emitted.is_none() {
                // Most likely full. An empty cache fits any block we accept.
                self.clear(map);
                emitted = self.code.emit(block, &self.layout, 0);
            }
            if let Some(emitted) = emitted {
                self.stats.blocks += 1;
                code = Some(emitted.entry);
                self.sites
                    .extend(emitted.sites.into_iter().map(|(branch, pc)| Site {
                        branch,
                        pc,
                        linked: false,
                    }));
            }
        }
        let id = self.blocks.len() as u32;
        for &(start, end) in &block.sources {
            map.mark(start, end);
            for page in CodeMap::page(start)..=CodeMap::page(end - 4) {
                let blocks = self.by_page.entry(page).or_default();
                if blocks.last() != Some(&id) {
                    blocks.push(id);
                }
            }
        }
        self.blocks.push(Compiled {
            pc,
            code,
            sources: block.sources.clone(),
            incoming: Vec::new(),
        });
        self.by_pc.insert(pc, id);
        id
    }

    fn link(&mut self, id: u32) {
        let site = &mut self.sites[id as usize];
        if site.linked {
            return;
        }
        let Some(&target) = self.by_pc.get(&site.pc) else {
            return;
        };
        let block = &mut self.blocks[target as usize];
        if let Some(entry) = block.code {
            site.linked = true;
            self.code.link(site.branch, entry);
            block.incoming.push(id);
        }
    }

    #[cold]
    fn discard(&mut self, map: &mut CodeMap) {
        for offset in map.take_hits() {
            let page = CodeMap::page(offset);
            let Some(ids) = self.by_page.get_mut(&page) else {
                continue;
            };
            let blocks = &self.blocks;
            let hit = |id: &u32| {
                blocks[*id as usize]
                    .sources
                    .iter()
                    .any(|&(start, end)| (start..end).contains(&offset))
            };
            let dead: Vec<u32> = ids.iter().copied().filter(hit).collect();
            for id in dead {
                self.remove(id, map);
            }
        }
    }

    fn remove(&mut self, id: u32, map: &mut CodeMap) {
        self.stats.discarded += 1;
        let block = &mut self.blocks[id as usize];
        let (pc, sources) = (block.pc, std::mem::take(&mut block.sources));
        block.code = None;
        for site in std::mem::take(&mut block.incoming) {
            let site = &mut self.sites[site as usize];
            site.linked = false;
            // The code after a site handles having nowhere to go.
            self.code.link(site.branch, site.branch + 1);
        }
        self.by_pc.remove(&pc);
        let target = &mut self.targets[target_index(pc)];
        if target.pc == pc {
            *target = NO_TARGET;
        }
        for (start, end) in sources {
            for page in CodeMap::page(start)..=CodeMap::page(end - 4) {
                let Some(ids) = self.by_page.get_mut(&page) else {
                    continue;
                };
                ids.retain(|&other| other != id);
                map.clear_page(page);
                let (first, last) = (
                    page << CodeMap::PAGE_SHIFT,
                    (page + 1) << CodeMap::PAGE_SHIFT,
                );
                for &other in ids.iter() {
                    for &(start, end) in &self.blocks[other as usize].sources {
                        map.mark(start.max(first), end.min(last));
                    }
                }
            }
        }
    }
}

pub(crate) fn target_index(pc: u32) -> usize {
    (pc >> 2) as usize & (TARGETS - 1)
}
