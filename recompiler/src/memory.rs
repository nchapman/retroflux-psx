//! Executable memory.

#![allow(unsafe_code, reason = "maps, fills and enters executable memory")]

use crate::compiler::Runtime;
use crate::emit::{self, Assembler, Buffers, Site};
use crate::host::{self, Asm};
use crate::ir::Block;
use crate::{FloatMode, Layout};
use std::ptr::NonNull;

/// Generated code. Positions are in bytes.
pub(crate) struct Code {
    base: NonNull<u8>,
    capacity: usize,
    used: usize,
    prologue: usize,
    leave: u32,
    buffers: Buffers,
}

// SAFETY: this owns its mapping, like a `Vec`.
unsafe impl Send for Code {}

/// Why there is no code for a block.
pub(crate) enum Refused {
    /// It fits once the others are gone.
    Full,
    /// It is too large for any of our hosts.
    TooLarge,
}

impl Code {
    pub(crate) fn new(bytes: usize) -> Option<Self> {
        let mut code = Self {
            base: map(bytes)?,
            capacity: bytes,
            used: 0,
            prologue: 0,
            leave: 0,
            buffers: Buffers::default(),
        };
        let mut asm = Asm::new(0, Vec::new());
        code.leave = asm.trampoline();
        code.append(&asm.finish())?;
        code.prologue = code.used;
        Some(code)
    }

    pub(crate) fn clear(&mut self) {
        self.used = self.prologue;
    }

    /// Returns where the block starts.
    pub(crate) fn emit(
        &mut self,
        block: &Block,
        layout: &Layout,
        first: u32,
    ) -> Result<u32, Refused> {
        let entry = self.used as u32;
        let mut buffers = std::mem::take(&mut self.buffers);
        let done = emit::block(block, layout, first, entry, self.leave, &mut buffers)
            .ok_or(Refused::TooLarge)
            .and_then(|()| self.append(&buffers.code).ok_or(Refused::Full));
        self.buffers = buffers;
        done.map(|()| entry)
    }

    /// The branches of the last block that can go straight to another, and its
    /// guest address.
    pub(crate) fn sites(&self) -> &[Site] {
        &self.buffers.sites
    }

    fn append(&mut self, bytes: &[u8]) -> Option<()> {
        // Some processors prefer an aligned target, and the rest don't mind.
        let len = bytes.len().next_multiple_of(16);
        if self.capacity - self.used < len {
            return None;
        }
        self.write(self.used, bytes);
        self.used += len;
        Some(())
    }

    fn write(&mut self, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= self.capacity);
        // SAFETY: the range is inside our mapping. Nothing executes during
        // the write, because entering generated code borrows `self`.
        unsafe {
            let to = self.base.as_ptr().add(at);
            writable(true);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
            writable(false);
            host::synchronize(to, bytes.len());
        }
    }

    pub(crate) fn link(&mut self, site: u32, target: u32) {
        let (at, bytes) = Asm::link(site, target);
        self.write(at as usize, &bytes);
    }

    /// Go on after the site, which handles having nowhere to go.
    pub(crate) fn unlink(&mut self, site: u32) {
        self.link(site, site + Asm::SITE);
    }

    pub(crate) fn address(&self, at: u32) -> usize {
        self.base.as_ptr() as usize + at as usize
    }

    pub(crate) fn run(&self, runtime: &mut Runtime, address: usize) {
        // SAFETY: the trampoline at the start of the memory follows this
        // calling convention, and `address` is a block that `emit` generated.
        unsafe {
            let enter: host::Enter = std::mem::transmute(self.base.as_ptr());
            enter(runtime, address);
        }
    }
}

/// What the control register for floating point should hold for each mode, by
/// [`FloatMode::number`]. The first is what it holds now.
pub(crate) fn controls() -> [u32; FloatMode::COUNT] {
    let mut controls = [host::control(); FloatMode::COUNT];
    for toward_zero in [false, true] {
        for flush in [false, true] {
            let mode = FloatMode { toward_zero, flush };
            controls[mode.number() as usize] = host::control_for(mode);
        }
    }
    controls
}

/// Change that register. Compute only with what this returns, so that
/// nothing moves to before the change.
#[cold]
#[inline(always)]
pub(crate) fn set_control<const N: usize>(control: u32, values: [u32; N]) -> [u32; N] {
    // SAFETY: this comes from `controls`, so it is what was there before
    // generated code ran.
    unsafe { host::set_control(control) };
    values.map(std::hint::black_box)
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and no code in it is running.
        unsafe { unmap(self.base, self.capacity) };
    }
}

#[cfg(unix)]
fn map(bytes: usize) -> Option<NonNull<u8>> {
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
    NonNull::new(base.cast())
}

#[cfg(unix)]
unsafe fn unmap(base: NonNull<u8>, bytes: usize) {
    // SAFETY: the caller owns the mapping.
    unsafe { libc::munmap(base.as_ptr().cast(), bytes) };
}

#[cfg(windows)]
mod windows {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(super) fn VirtualAlloc(at: *mut u8, bytes: usize, kind: u32, access: u32) -> *mut u8;
        pub(super) fn VirtualFree(at: *mut u8, bytes: usize, kind: u32) -> i32;
    }
    pub(super) const COMMIT_AND_RESERVE: u32 = 0x3000;
    pub(super) const RELEASE: u32 = 0x8000;
    pub(super) const EXECUTE_READ_WRITE: u32 = 0x40;
}

#[cfg(windows)]
fn map(bytes: usize) -> Option<NonNull<u8>> {
    use windows::{COMMIT_AND_RESERVE, EXECUTE_READ_WRITE, VirtualAlloc};
    // SAFETY: a new allocation cannot disturb anything.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null_mut(),
            bytes,
            COMMIT_AND_RESERVE,
            EXECUTE_READ_WRITE,
        )
    };
    NonNull::new(base)
}

#[cfg(windows)]
unsafe fn unmap(base: NonNull<u8>, _: usize) {
    // SAFETY: the caller owns the allocation.
    unsafe { windows::VirtualFree(base.as_ptr(), 0, windows::RELEASE) };
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn writable(on: bool) {
    // SAFETY: affects only this thread's view of our MAP_JIT memory.
    unsafe { libc::pthread_jit_write_protect_np(i32::from(!on)) };
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn writable(_: bool) {}
