//! Recovery points: the document as it stood just before an edit that throws text away
//! wholesale, and now and then while the writer works. They are not undo states — undo
//! forgets, and these outlive the run — so they are only handed over here, for the
//! recovery history to write out somewhere else.
//!
//! Taking one costs a clone of the block list: the blocks themselves are the ones undo
//! already shares, and turning them back into markdown is left to whoever writes it out.

use super::{Editor, blocks};
use crate::active::Active;

use std::sync::Arc;

/// The document at one moment, ready to be written out as markdown.
#[derive(Clone)]
pub struct Checkpoint {
    blocks: Vec<Arc<String>>,
    gaps: Vec<Arc<String>>,
    /// Taken before an edit, rather than because the writer paused.
    urgent: bool,
}

impl Checkpoint {
    pub fn source(&self) -> String {
        blocks::source(&self.blocks, &self.gaps)
    }

    pub fn urgent(&self) -> bool {
        self.urgent
    }
}

impl Editor {
    /// The document as it stands, before an edit that takes text away: a cut, a section
    /// deleted, a selection typed over, every occurrence replaced at once.
    pub fn keep_before_edit(&mut self) {
        self.keep(true);
    }

    /// The document as it stands, where it has changed since the last point was kept.
    pub fn checkpoint(&mut self) {
        self.keep(false);
    }

    /// Before an edit that goes over a selection, whatever the size of it.
    pub(super) fn keep_selection(&mut self) {
        if self.selection().is_some() {
            self.keep_before_edit();
        }
    }

    fn keep(&mut self, urgent: bool) {
        self.store_active();
        if self.kept_last.as_ref().is_some_and(|last| last.same(&self.blocks, &self.gaps)) {
            return;
        }
        let checkpoint =
            Checkpoint { blocks: self.blocks.clone(), gaps: self.gaps.clone(), urgent };
        self.kept_last = Some(checkpoint.clone());
        self.kept.push(checkpoint);
    }

    /// The points kept since this was last asked, oldest first.
    pub fn take_checkpoints(&mut self) -> Vec<Checkpoint> {
        std::mem::take(&mut self.kept)
    }

    /// Put a version of the document from the recovery history in place of this one, as
    /// one edit that undo takes back. Nothing is written: the file changes when it is
    /// saved, like any other edit.
    pub fn restore_version(&mut self, source: &str) {
        self.keep_before_edit();
        let (blocks, gaps, hoisted) = super::file::parsed(source);
        self.blocks = blocks;
        self.gaps = gaps;
        self.hoisted |= hoisted;
        self.index = self.index.min(self.blocks.len() - 1);
        self.anchor = None;
        self.active = Active::new(&self.blocks[self.index], self.active.cursor());
        self.record_edit();
    }
}

impl Checkpoint {
    /// Whether these are the very blocks the point was taken from. A block that has been
    /// typed into is a new allocation, so pointers are enough to say nothing has changed.
    fn same(&self, blocks: &[Arc<String>], gaps: &[Arc<String>]) -> bool {
        same(&self.blocks, blocks) && same(&self.gaps, gaps)
    }
}

fn same(kept: &[Arc<String>], now: &[Arc<String>]) -> bool {
    kept.len() == now.len() && kept.iter().zip(now).all(|(kept, now)| Arc::ptr_eq(kept, now))
}
