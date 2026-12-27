//! AArch64 code generation and the memory it lives in.

mod asm;
mod emit;
mod memory;

pub(crate) use memory::Code;

pub(crate) struct Emitted {
    /// Where the block starts, in instructions from the start of the memory.
    pub entry: u32,
    /// Branches that can go straight to another block, and its guest address.
    pub sites: Vec<(u32, u32)>,
}
