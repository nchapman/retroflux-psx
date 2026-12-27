//! Finds, links, runs and discards blocks. Knows nothing about host code.

#![allow(
    unsafe_code,
    reason = "generated code calls back with pointers that `run` made"
)]

use crate::CodeMap;
use crate::float::{FloatMode, FloatOp};
use crate::ir::{Block, Builder, Op};
use crate::memory::{Code, Refused};
use std::collections::HashMap;
use std::ffi::c_void;

/// A range of guest addresses backed by plain host memory.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    /// Addresses belong to it if `address & mask == value`.
    pub mask: u32,
    /// See `mask`.
    pub value: u32,
    /// Bytes in the region, a power of two of at least 16, or 256 if it holds
    /// code. Its addresses repeat every `size`.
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
    /// Guest registers, of 32 bits each. At most 128. Put the busiest
    /// first: ARM64 stores the first 64 in pairs.
    pub slots: usize,
    /// Lines of the instruction cache, if blocks should time it with
    /// [`Builder::fetch`]. At most 512.
    pub lines: usize,
    /// At most two. Put the busiest first. Only the first can hold code.
    pub regions: Vec<Region>,
}

/// A core, as generated code sees it.
///
/// Generated code keeps pointers into the first three. They must return the
/// same memory for as long as one [`Compiler::run`] lasts, whatever the others
/// do, so replacing it during a call panics. A panic in any of them ends the
/// process, because it cannot pass through generated code.
pub trait Machine {
    /// Every register that a block can name, by slot. Then one word for each
    /// line of the instruction cache.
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
        // An earlier refund can put the start of the block before cycle zero.
        self.runtime.now().wrapping_add(self.offset.into())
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
            self.runtime.deadline = self
                .runtime
                .deadline
                .wrapping_sub(left.unsigned_abs().into());
        }
    }
}

// Windows has its own convention for x86-64. Use one for every system there.
#[cfg(target_arch = "x86_64")]
macro_rules! callable {
    ($(fn $name:ident $(<$machine:ident>)? ($($arg:ident: $kind:ty),*) $(-> $result:ty)? $body:block)*) => {
        $(extern "sysv64" fn $name$(<$machine: Machine>)?($($arg: $kind),*) $(-> $result)? $body)*
    };
    (type $name:ident = fn($($kind:ty),*) $(-> $result:ty)?) => {
        type $name = extern "sysv64" fn($($kind),*) $(-> $result)?;
    };
}
#[cfg(not(target_arch = "x86_64"))]
macro_rules! callable {
    ($(fn $name:ident $(<$machine:ident>)? ($($arg:ident: $kind:ty),*) $(-> $result:ty)? $body:block)*) => {
        $(extern "C" fn $name$(<$machine: Machine>)?($($arg: $kind),*) $(-> $result)? $body)*
    };
    (type $name:ident = fn($($kind:ty),*) $(-> $result:ty)?) => {
        type $name = extern "C" fn($($kind),*) $(-> $result)?;
    };
}

callable!(type LoadFn = fn(*mut Runtime, u32, u32) -> u32);
callable!(type StoreFn = fn(*mut Runtime, u32, u32, u32) -> u32);
callable!(type CallFn = fn(*mut Runtime, u32, u32, u32) -> u32);
callable!(type DivideFn = fn(*mut Runtime, u32, u32) -> u32);
callable!(type MulAddFn = fn(*mut Runtime, u32, u32, u32) -> u32);

/// Shared with generated code, which knows these offsets.
#[repr(C)]
pub(crate) struct Runtime {
    pub budget: i32,
    // Where generated code left, and why.
    pub pc: u32,
    pub site: u32,
    pub deadline: u64,
    pub load: LoadFn,
    pub store: StoreFn,
    pub call: CallFn,
    divide: [DivideFn; 2],
    mul_add: [MulAddFn; 2],
    // How the host computes now, by `FloatMode::number`, and the register
    // that says so for each. The first is what Rust expects.
    pub mode: u32,
    pub controls: [u32; FloatMode::COUNT],
    pub targets: *const Target,
    machine: *mut c_void,
    pub registers: *mut u32,
    pub regions: [*mut u8; 2],
    pub pages: *const u8,
}

impl Runtime {
    #[cfg(generates)]
    pub(crate) fn offset(function: crate::emit::Function) -> u32 {
        use crate::emit::Function;
        use std::mem::{offset_of, size_of};
        let offset = match function {
            Function::Load => offset_of!(Self, load),
            Function::Store => offset_of!(Self, store),
            Function::Call => offset_of!(Self, call),
            Function::Divide { signed } => {
                offset_of!(Self, divide) + usize::from(signed) * size_of::<DivideFn>()
            }
            Function::MulAdd { flush } => {
                offset_of!(Self, mul_add) + usize::from(flush) * size_of::<MulAddFn>()
            }
        };
        offset as u32
    }

    /// Have the host compute as Rust expects, if generated code changed that.
    /// Takes the values that computations will use, so that none can move to
    /// before this.
    #[inline(always)]
    fn compute_as_usual<const N: usize>(&mut self, values: [u32; N]) -> [u32; N] {
        if self.mode == 0 {
            return values;
        }
        self.mode = 0;
        crate::memory::set_control(self.controls[0], values)
    }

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
// Many times what a game has in use.
const MOST_BLOCKS: usize = 1 << 16;

/// Fill an entry that is not in use. The guest can go to any address at all,
/// so this has to be one that belongs in another entry.
fn vacate(targets: &mut [Target], index: usize) {
    let pc = u32::from(index == 0) << 2;
    targets[index] = Target { pc, code: 0 };
}

fn no_targets() -> Box<[Target]> {
    let mut targets = vec![Target { pc: 0, code: 0 }; TARGETS];
    vacate(&mut targets, 0);
    targets.into()
}

/// The last cycle of a block that an access can happen at.
pub(crate) const LAST_CLOCK: u32 = 0xffff;

/// Packs what a call needs to know about an access into one argument.
pub(crate) fn describe(access: &crate::Access) -> u32 {
    access.width.bytes() | u32::from(access.note) << 8 | access.clock << 16
}

/// What has to hold before generated code goes on after a call.
#[inline(always)]
fn return_to_code<M: Machine>(machine: &mut M, mut clock: Clock<'_>) {
    let runtime = &*clock.runtime;
    // Generated code has these addresses in registers.
    let mut same = std::ptr::eq(machine.registers().as_ptr(), runtime.registers);
    for (index, &region) in runtime.regions.iter().enumerate() {
        same &= region.is_null() || std::ptr::eq(machine.region(index).as_ptr(), region);
    }
    let map = machine.code_map();
    same &= runtime.pages.is_null() || std::ptr::eq(map.pages().as_ptr(), runtime.pages);
    assert!(same, "a machine replaced its memory while it ran");
    if map.is_stale() {
        clock.stop();
    }
}

callable! {
fn load<M>(runtime: *mut Runtime, address: u32, about: u32) -> u32 {
    // SAFETY: `run` made the runtime and its machine pointer from exclusive
    // borrows of these types, which last until generated code returns.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    let [address] = runtime.compute_as_usual([address]);
    let mut clock = Clock {
        runtime,
        offset: about >> 16,
    };
    let value = machine.load(&mut clock, address, about & 0xff, (about >> 8) as u8);
    return_to_code(machine, clock);
    value
}

fn store<M>(runtime: *mut Runtime, address: u32, about: u32, value: u32) -> u32 {
    // SAFETY: as for `load`.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    let [address, value] = runtime.compute_as_usual([address, value]);
    let mut clock = Clock {
        runtime,
        offset: about >> 16,
    };
    let before = machine.code_map().hits();
    machine.store(&mut clock, address, about & 0xff, value);
    let changed = machine.code_map().changed(before);
    return_to_code(machine, clock);
    changed
}

fn call<M>(runtime: *mut Runtime, id: u32, offset: u32, arg: u32) -> u32 {
    // SAFETY: as for `load`.
    let (machine, runtime) = unsafe { (&mut *(*runtime).machine.cast::<M>(), &mut *runtime) };
    let [arg] = runtime.compute_as_usual([arg]);
    let mut clock = Clock { runtime, offset };
    let value = machine.call(&mut clock, id, arg);
    return_to_code(machine, clock);
    value
}

// For hosts that round the product too.
fn mul_add_flushed(runtime: *mut Runtime, a: u32, b: u32, c: u32) -> u32 {
    // SAFETY: `run` made the runtime.
    let args = unsafe { &mut *runtime }.compute_as_usual([a, b, c]);
    FloatMode { toward_zero: false, flush: true }.apply(FloatOp::MulAdd, args)
}

fn mul_add(runtime: *mut Runtime, a: u32, b: u32, c: u32) -> u32 {
    // SAFETY: `run` made the runtime.
    let args = unsafe { &mut *runtime }.compute_as_usual([a, b, c]);
    FloatMode::default().apply(FloatOp::MulAdd, args)
}

// For hosts that cannot divide. `Int::divide` defines the odd cases.
fn divide_unsigned(_runtime: *mut Runtime, a: u32, b: u32) -> u32 {
    a.checked_div(b).unwrap_or(0)
}

fn divide_signed(_runtime: *mut Runtime, a: u32, b: u32) -> u32 {
    if b == 0 { 0 } else { (a as i32).wrapping_div(b as i32) as u32 }
}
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
    // Whether any block computes with floating point.
    has_floats: bool,
    stats: Stats,
    // Kept for the memory it has.
    builder: Builder,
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
        assert!(layout.slots <= 128, "too many registers");
        assert!(layout.lines <= 512, "too many lines");
        assert!(layout.regions.len() <= 2, "too many regions");
        for (i, region) in layout.regions.iter().enumerate() {
            let least = if region.holds_code { 256 } else { 16 };
            assert!(region.size.is_power_of_two() && region.size >= least);
            assert!(!region.holds_code || i == 0, "code outside region 0");
        }
        Code::new(16 << 20).map(|code| Self::within(code, layout))
    }

    pub(crate) fn within(code: Code, layout: Layout) -> Self {
        Self {
            code,
            layout,
            blocks: Vec::new(),
            by_pc: HashMap::default(),
            by_page: HashMap::default(),
            sites: Vec::new(),
            targets: no_targets(),
            has_floats: false,
            stats: Stats::default(),
            builder: Builder::default(),
        }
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
        self.targets = no_targets();
        self.stats.emptied += 1;
    }

    /// Run guest code from `pc` until about `deadline`.
    ///
    /// `translate` is called for an address that has not come up before. If it
    /// records nothing then the answer is `None`, now and later: interpret at
    /// least one instruction instead.
    ///
    /// # Panics
    /// If the machine does not match the layout, or `translate` records a block
    /// that does not end in [`Builder::exit`] or [`Builder::interpret`].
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
                let mut builder = std::mem::take(&mut self.builder);
                builder.reset(self.layout.slots, self.layout.lines);
                translate(machine, &builder);
                let block = self.add(pc, builder.block(), machine.code_map());
                self.builder = builder;
                block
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
            pc: 0,
            site: 0,
            deadline: now + u64::from(budget.unsigned_abs()),
            load: load::<M>,
            store: store::<M>,
            call: call::<M>,
            divide: [divide_unsigned, divide_signed],
            mul_add: [mul_add, mul_add_flushed],
            mode: 0,
            controls: if self.has_floats {
                crate::memory::controls()
            } else {
                [0; FloatMode::COUNT]
            },
            targets: self.targets.as_ptr(),
            machine: std::ptr::from_mut(machine).cast(),
            registers: std::ptr::null_mut(),
            regions: [std::ptr::null_mut(); 2],
            pages: std::ptr::null(),
        };
        // Generated code checks no bounds, so these checks are what makes it
        // stay inside.
        let registers = machine.registers();
        assert!(registers.len() >= self.layout.slots + self.layout.lines);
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
        self.code.run(&mut runtime, self.code.address(entry));
        runtime.compute_as_usual([]);
        let Runtime { pc, site, .. } = runtime;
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
        assert!(
            matches!(block.ops.last(), None | Some(Op::Exit(_))),
            "the block at {pc:#x} was recorded without an exit"
        );
        // Discarded and declined addresses use entries too, but no code memory.
        if self.blocks.len() >= MOST_BLOCKS {
            self.clear(map);
        }
        let mut code = None;
        if block.ops.is_empty() {
            self.stats.declined += 1;
        } else {
            let mut emitted = self.code.emit(block, &self.layout, self.sites.len() as u32);
            if matches!(emitted, Err(Refused::Full)) {
                self.clear(map);
                emitted = self.code.emit(block, &self.layout, 0);
            }
            if let Ok(entry) = emitted {
                self.stats.blocks += 1;
                self.has_floats |= block
                    .ops
                    .iter()
                    .any(|op| matches!(op, Op::Float(..) | Op::Dot(..)));
                code = Some(entry);
                self.sites
                    .extend(self.code.sites().iter().map(|&(branch, pc)| Site {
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
            self.code.unlink(site.branch);
        }
        self.by_pc.remove(&pc);
        if self.targets[target_index(pc)].pc == pc {
            vacate(&mut self.targets, target_index(pc));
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
