//! A host that we cannot generate code for. Nothing here can be reached,
//! because no [`Code`] can be made.

use crate::FloatMode;
use crate::compiler::Runtime;
use crate::ir::Block;

pub(crate) enum Code {}

pub(crate) struct Emitted {
    pub entry: u32,
    pub sites: Vec<(u32, u32)>,
}

pub(crate) enum Refused {
    Full,
}

pub(crate) fn controls() -> [u32; FloatMode::COUNT] {
    [0; FloatMode::COUNT]
}

pub(crate) fn set_control<const N: usize>(_: u32, values: [u32; N]) -> [u32; N] {
    values
}

impl Code {
    pub(crate) fn new(_: usize) -> Option<Self> {
        None
    }
    pub(crate) fn emit(
        &mut self,
        _: &Block,
        _: &crate::Layout,
        _: u32,
    ) -> Result<Emitted, Refused> {
        match *self {}
    }
    pub(crate) fn clear(&mut self) {
        match *self {}
    }
    pub(crate) fn link(&mut self, _: u32, _: u32) {
        match *self {}
    }
    pub(crate) fn unlink(&mut self, _: u32) {
        match *self {}
    }
    pub(crate) fn address(&self, _: u32) -> usize {
        match *self {}
    }
    pub(crate) fn run(&self, _: &mut Runtime, _: usize) {
        match *self {}
    }
}
