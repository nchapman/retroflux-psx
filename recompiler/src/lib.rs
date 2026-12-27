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
//! - A code generator with register allocation (AArch64 so far).
//! - [`Compiler`]: finds, links and runs blocks, and discards them when the
//!   memory they came from changes.
//! - [`CodeMap`]: tells a write to code from a write to data cheaply.
//!
//! All unsafe code lives here. A core implements [`Machine`] in safe Rust.
//! On other hosts [`Compiler::new`] returns `None` and the core interprets.

mod code_map;
mod compiler;
mod int;
mod ir;

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]
#[path = "a64/mod.rs"]
mod host;
#[cfg(not(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android", target_os = "macos")
)))]
#[path = "unsupported.rs"]
mod host;

pub use code_map::CodeMap;
pub use compiler::{Clock, Compiler, Layout, Left, Machine, Region, Stats};
pub use int::Int;
pub use ir::{Access, Builder, Flag, Mark, Sym, Width};
