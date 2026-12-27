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
    mapping: Mapping,
    used: usize,
    prologue: usize,
    leave: u32,
    buffers: Buffers,
}

// SAFETY: this owns its memory, like a `Vec`.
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
        Self::within(Mapping::new(bytes)?)
    }

    fn within(mapping: Mapping) -> Option<Self> {
        let mut code = Self {
            mapping,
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
        if self.mapping.bytes - self.used < len {
            return None;
        }
        self.write(self.used, bytes);
        self.used += len;
        Some(())
    }

    fn write(&mut self, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= self.mapping.bytes);
        // SAFETY: the range is inside our mapping. Nothing executes during
        // the write, because entering generated code borrows `self`.
        unsafe {
            let to = self.mapping.write.as_ptr().add(at);
            let run = self.mapping.run.as_ptr().add(at);
            writable(true);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
            writable(false);
            host::synchronize(to, run, bytes.len());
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
        self.mapping.run.as_ptr() as usize + at as usize
    }

    pub(crate) fn run(&self, runtime: &mut Runtime, address: usize) {
        // SAFETY: the trampoline at the start of the memory follows this
        // calling convention, and `address` is a block that `emit` generated.
        unsafe {
            let enter: host::Enter = std::mem::transmute(self.mapping.run.as_ptr());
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

/// Memory to write code to and to run it from. Those are the same bytes, but
/// some systems want them at two addresses.
struct Mapping {
    run: NonNull<u8>,
    write: NonNull<u8>,
    bytes: usize,
}

impl Mapping {
    fn new(bytes: usize) -> Option<Self> {
        Self::at_one_address(bytes).or_else(|| Self::at_two_addresses(bytes))
    }
}

#[cfg(unix)]
impl Mapping {
    fn at_one_address(bytes: usize) -> Option<Self> {
        #[cfg(target_os = "macos")]
        let extra = libc::MAP_JIT;
        #[cfg(not(target_os = "macos"))]
        let extra = 0;
        let access = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANON | extra;
        let run = map(bytes, access, kind, -1)?;
        Some(Self {
            run,
            write: run,
            bytes,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn at_two_addresses(bytes: usize) -> Option<Self> {
        // SAFETY: makes a nameless file in memory. Old systems have no
        // function for this call, or refuse it.
        let file = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                c"code".as_ptr(),
                libc::MFD_CLOEXEC as libc::c_uint,
            )
        } as libc::c_int;
        if file < 0 {
            return None;
        }
        let both = || {
            // SAFETY: the file is ours.
            if unsafe { libc::ftruncate(file, bytes.try_into().ok()?) } != 0 {
                return None;
            }
            let (read, shared) = (libc::PROT_READ, libc::MAP_SHARED);
            let run = map(bytes, read | libc::PROT_EXEC, shared, file)?;
            let Some(write) = map(bytes, read | libc::PROT_WRITE, shared, file) else {
                // SAFETY: just mapped, and not in use.
                unsafe { libc::munmap(run.as_ptr().cast(), bytes) };
                return None;
            };
            Some(Self { run, write, bytes })
        };
        let mapping = both();
        // SAFETY: the file is ours. The mappings keep its memory.
        unsafe { libc::close(file) };
        mapping
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn at_two_addresses(_: usize) -> Option<Self> {
        None
    }
}

#[cfg(unix)]
fn map(bytes: usize, access: i32, kind: i32, file: i32) -> Option<NonNull<u8>> {
    // SAFETY: a new mapping cannot disturb anything.
    let base = unsafe { libc::mmap(std::ptr::null_mut(), bytes, access, kind, file, 0) };
    if base == libc::MAP_FAILED {
        return None;
    }
    NonNull::new(base.cast())
}

#[cfg(unix)]
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mappings are ours, and no code in them is running.
        unsafe {
            libc::munmap(self.run.as_ptr().cast(), self.bytes);
            if self.write != self.run {
                libc::munmap(self.write.as_ptr().cast(), self.bytes);
            }
        }
    }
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
impl Mapping {
    fn at_one_address(bytes: usize) -> Option<Self> {
        use windows::{COMMIT_AND_RESERVE, EXECUTE_READ_WRITE, VirtualAlloc};
        // SAFETY: a new allocation cannot disturb anything.
        let run = NonNull::new(unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                bytes,
                COMMIT_AND_RESERVE,
                EXECUTE_READ_WRITE,
            )
        })?;
        Some(Self {
            run,
            write: run,
            bytes,
        })
    }

    fn at_two_addresses(_: usize) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the allocation is ours, and no code in it is running.
        unsafe { windows::VirtualFree(self.run.as_ptr(), 0, windows::RELEASE) };
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn writable(on: bool) {
    // SAFETY: affects only this thread's view of our MAP_JIT memory.
    unsafe { libc::pthread_jit_write_protect_np(i32::from(!on)) };
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn writable(_: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_that_refuses_memory_gets_no_code() {
        assert!(Code::new(0).is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn code_runs_from_another_address_than_it_was_written_to() {
        let mapping = Mapping::at_two_addresses(1 << 16).expect("since Linux 3.17");
        assert_ne!(mapping.run, mapping.write);
        crate::tests::exercise(Code::within(mapping).expect("enough for the start"));
    }
}
