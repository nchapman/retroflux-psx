//! Executable memory.

#![allow(unsafe_code, reason = "maps, fills and enters executable memory")]

use super::asm::{Asm, SP, W};
use super::{Emitted, emit};
use crate::Layout;
use crate::compiler::Runtime;
use crate::ir::Block;
use std::mem::offset_of;
use std::ptr::NonNull;

/// Generated code. Offsets are in instructions.
pub(crate) struct Code {
    base: NonNull<u32>,
    capacity: usize,
    used: usize,
    prologue: usize,
    leave: u32,
}

// SAFETY: this owns its mapping, like a `Vec`.
unsafe impl Send for Code {}

/// `x0` holds the guest address and `x1` the site on the way out.
#[repr(C)]
struct Outcome {
    pc: u64,
    site: u64,
}

type Enter = unsafe extern "C" fn(*mut Runtime, usize) -> Outcome;

impl Code {
    pub(crate) fn new(bytes: usize) -> Option<Self> {
        #[cfg(target_os = "macos")]
        let extra = libc::MAP_JIT;
        #[cfg(not(target_os = "macos"))]
        let extra = 0;
        // SAFETY: a new private mapping cannot disturb anything.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | extra,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return None;
        }
        let mut code = Self {
            base: NonNull::new(base.cast())?,
            capacity: bytes / 4,
            used: 0,
            prologue: 0,
            leave: 0,
        };
        let (enter, leave) = trampoline();
        code.leave = leave;
        code.append(&enter.finish())?;
        code.prologue = code.used;
        Some(code)
    }

    pub(crate) fn clear(&mut self) {
        self.used = self.prologue;
    }

    /// `None` if it does not fit.
    pub(crate) fn emit(&mut self, block: &Block, layout: &Layout, first: u32) -> Option<Emitted> {
        let entry = self.used as u32;
        let (words, sites) = emit::block(block, layout, first, entry, self.leave)?;
        self.append(&words)?;
        Some(Emitted { entry, sites })
    }

    fn append(&mut self, words: &[u32]) -> Option<()> {
        if self.capacity - self.used < words.len() {
            return None;
        }
        self.write(self.used, words);
        self.used += words.len();
        Some(())
    }

    fn write(&mut self, at: usize, words: &[u32]) {
        assert!(at + words.len() <= self.capacity);
        // SAFETY: the range is inside our mapping. Nothing executes during
        // the write, because entering generated code borrows `self`.
        unsafe {
            let to = self.base.as_ptr().add(at);
            writable(true);
            std::ptr::copy_nonoverlapping(words.as_ptr(), to, words.len());
            writable(false);
            synchronize(to.cast(), words.len() * 4);
        }
    }

    pub(crate) fn link(&mut self, branch: u32, target: u32) {
        self.write(branch as usize, &[Asm::branch(branch, target)]);
    }

    pub(crate) fn address(&self, at: u32) -> usize {
        self.base.as_ptr() as usize + at as usize * 4
    }

    pub(crate) fn run(&self, runtime: &mut Runtime, address: usize) -> (u32, u32) {
        // SAFETY: the trampoline at the start of the memory follows the C
        // calling convention, and `address` is a block that `emit` generated.
        let outcome = unsafe {
            let enter: Enter = std::mem::transmute(self.base.as_ptr());
            enter(runtime, address)
        };
        (outcome.pc as u32, outcome.site as u32)
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and no code in it is running.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.capacity * 4) };
    }
}

/// Bytes of stack for saved and spilled values.
pub(super) const FRAME: u32 = 512;

fn trampoline() -> (Asm, u32) {
    let mut a = Asm::default();
    let saved = [(29, 30), (19, 20), (21, 22), (23, 24), (25, 26), (27, 28)];
    a.sub_x(SP, SP, 96);
    for (i, &(x, y)) in saved.iter().enumerate() {
        a.stp_x(x, y, SP, 16 * i as u32);
    }
    a.sub_x(SP, SP, FRAME);
    a.mov_x(emit::RUNTIME, 0);
    a.ldr_x(emit::REGISTERS, 0, offset_of!(Runtime, registers) as u32);
    a.ldr_x(emit::REGIONS[0], 0, offset_of!(Runtime, regions) as u32);
    a.ldr_x(emit::REGIONS[1], 0, offset_of!(Runtime, regions) as u32 + 8);
    a.ldr_x(emit::PAGES, 0, offset_of!(Runtime, pages) as u32);
    a.ldr(W(emit::BUDGET), 0, offset_of!(Runtime, budget) as u32);
    a.br(1);
    let leave = a.len();
    a.str(
        W(emit::BUDGET),
        emit::RUNTIME,
        offset_of!(Runtime, budget) as u32,
    );
    a.add_x(SP, SP, FRAME);
    for (i, &(x, y)) in saved.iter().enumerate() {
        a.ldp_x(x, y, SP, 16 * i as u32);
    }
    a.add_x(SP, SP, 96);
    a.ret();
    (a, leave)
}

#[cfg(target_os = "macos")]
unsafe fn writable(on: bool) {
    // SAFETY: affects only this thread's view of our MAP_JIT memory.
    unsafe { libc::pthread_jit_write_protect_np(i32::from(!on)) };
}

#[cfg(not(target_os = "macos"))]
unsafe fn writable(_: bool) {}

#[cfg(target_os = "macos")]
unsafe fn synchronize(start: *mut u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut std::ffi::c_void, len: usize);
    }
    // SAFETY: the caller passes mapped memory.
    unsafe { sys_icache_invalidate(start.cast(), len) };
}

/// Make the instruction side see what the data side wrote.
#[cfg(not(target_os = "macos"))]
unsafe fn synchronize(start: *mut u8, len: usize) {
    use std::arch::asm;
    let (start, end) = (start as usize, start as usize + len);
    let types: usize;
    // SAFETY: reads the cache line sizes, which user code may always do.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) types, options(nomem, nostack)) };
    let data = 4 << (types >> 16 & 15);
    let instruction = 4 << (types & 15);
    // SAFETY: cache maintenance of memory that the caller owns.
    unsafe {
        for line in (start & !(data - 1)..end).step_by(data) {
            asm!("dc cvau, {}", in(reg) line, options(nostack));
        }
        asm!("dsb ish", options(nostack));
        for line in (start & !(instruction - 1)..end).step_by(instruction) {
            asm!("ic ivau, {}", in(reg) line, options(nostack));
        }
        asm!("dsb ish", "isb", options(nostack));
    }
}
