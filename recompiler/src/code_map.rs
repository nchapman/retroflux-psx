//! Which words of guest memory have been compiled.

const PAGE: u32 = 8;

/// Marks compiled words, and remembers which of them were overwritten.
///
/// Keep it beside the memory it describes and call [`CodeMap::wrote`] for
/// every write, whoever makes it: the CPU, DMA or a debugger.
pub struct CodeMap {
    // Generated stores test one byte per 256 bytes of guest memory.
    pages: Box<[u8]>,
    words: Box<[u64]>,
    hits: Vec<u32>,
}

impl CodeMap {
    /// Cover `size` bytes of guest memory, a multiple of 256.
    #[must_use]
    pub fn new(size: usize) -> Self {
        assert!(size.is_multiple_of(1 << PAGE), "whole pages");
        Self {
            pages: vec![0; size >> PAGE].into(),
            words: vec![0; size.div_ceil(256)].into(),
            hits: Vec::new(),
        }
    }

    /// Record a write of up to four bytes within the aligned word at `offset`.
    #[inline(always)]
    pub fn wrote(&mut self, offset: u32) {
        if self.pages[(offset >> PAGE) as usize] != 0 {
            self.wrote_page(offset);
        }
    }

    #[cold]
    fn wrote_page(&mut self, offset: u32) {
        let word = offset >> 2;
        let (words, bit) = (&mut self.words[(word >> 6) as usize], 1 << (word & 63));
        if *words & bit != 0 {
            // Once is enough: everything that contains the word has to go.
            *words &= !bit;
            self.hits.push(offset & !3);
        }
    }

    /// Whether compiled code has been overwritten and not yet discarded.
    #[inline]
    #[must_use]
    pub fn is_stale(&self) -> bool {
        !self.hits.is_empty()
    }

    /// How many compiled words were overwritten and not yet discarded.
    pub(crate) fn hits(&self) -> usize {
        self.hits.len()
    }

    /// The offset of the last word to be overwritten, plus one, if there are
    /// more than `before`. Otherwise 0.
    pub(crate) fn changed(&self, before: usize) -> u32 {
        if self.hits.len() > before {
            self.hits.last().map_or(0, |offset| offset + 1)
        } else {
            0
        }
    }

    pub(crate) fn take_hits(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.hits)
    }

    pub(crate) fn page(offset: u32) -> u32 {
        offset >> PAGE
    }

    pub(crate) const PAGE_SHIFT: u32 = PAGE;

    pub(crate) fn mark(&mut self, start: u32, end: u32) {
        for offset in (start..end).step_by(4) {
            self.pages[(offset >> PAGE) as usize] = 1;
            self.words[(offset >> 8) as usize] |= 1 << (offset >> 2 & 63);
        }
    }

    pub(crate) fn clear_page(&mut self, page: u32) {
        self.pages[page as usize] = 0;
        self.words[page as usize] = 0;
    }

    /// Forget all marks, for example after replacing all of guest memory.
    pub fn clear(&mut self) {
        self.pages.fill(0);
        self.words.fill(0);
        self.hits.clear();
    }

    pub(crate) fn pages(&self) -> &[u8] {
        &self.pages
    }

    pub(crate) fn size(&self) -> usize {
        self.pages.len() << PAGE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_writes_to_marked_words_are_hits() {
        let mut map = CodeMap::new(1024);
        map.mark(0x100, 0x108);
        map.wrote(0x0fc);
        map.wrote(0x108);
        assert!(!map.is_stale());
        map.wrote(0x107);
        map.wrote(0x104);
        assert!(map.is_stale());
        assert_eq!(map.take_hits(), [0x104]);
        map.clear_page(CodeMap::page(0x100));
        map.wrote(0x104);
        assert!(!map.is_stale());
    }
}
