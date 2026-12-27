//! Shared machinery for turning blocks of guest instructions into host code.
//!
//! A core describes each instruction once, over [`Int`] values. On `u32` that
//! *is* the interpreter. On a [`Sym`] the same function records what to
//! generate. The core also decides where a block starts and ends, what it
//! costs, and which instructions to leave to its interpreter.
//!
//! This crate knows no guest. It supplies:
//!
//! - [`Builder`]: records a block, folds constants, forwards registers and
//!   drops writes that nothing can see.
//! - A code generator with register allocation for ARM64, x86-64 and 32-bit ARM.
//! - [`Compiler`]: finds, links and runs blocks, and discards them when the
//!   memory they came from changes.
//! - [`CodeMap`]: tells a write to code from a write to data cheaply.
//!
//! All unsafe code lives here. A core implements [`Machine`] in safe Rust.
//! On other hosts [`Compiler::new`] returns `None` and the core interprets.
//!
#![doc = include_str!("../README.md")]
#![cfg_attr(
    not(generates),
    allow(dead_code, reason = "most of it serves the generator")
)]

mod code_map;
mod compiler;
mod float;
mod int;
mod ir;

// One host each. Everything else is shared.
#[cfg(generates)]
#[cfg(target_arch = "aarch64")]
#[path = "a64/mod.rs"]
mod host;
#[cfg(generates)]
#[cfg(target_arch = "x86_64")]
#[path = "x64/mod.rs"]
mod host;
#[cfg(generates)]
#[cfg(target_arch = "arm")]
#[path = "a32/mod.rs"]
mod host;

#[cfg(generates)]
mod emit;
#[cfg(generates)]
mod memory;
#[cfg(not(generates))]
#[path = "unsupported.rs"]
mod memory;
#[cfg(test)]
mod tests;

pub use code_map::CodeMap;
pub use compiler::{Clock, Compiler, Layout, Left, Machine, Region, Stats};
pub use float::{FloatMode, FloatOp};
pub use int::Int;
pub use ir::{Access, Builder, Fetch, Flag, Mark, Retry, Sym, Width};
/// What [`Int`] builds on, so that a core needs no matching version of it.
pub use retroflux_cpu::Word;
