//! Pieces the screenshot editor and the video editor share.
//!
//! Mostly undo and redo. The two editors snapshot different state, but the
//! stack rules are the same, so they live here once. Each step is the state
//! as it was immediately before one edit: an edit records its own "before",
//! undo is a restore rather than an inverse operation, and undo moves the
//! state it replaces onto the redo stack.

use windows::core::w;
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CLEARTYPE_QUALITY, DEFAULT_CHARSET, FF_DONTCARE, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, HFONT,
};

/// How many edits back you can go. Deep enough that nobody hits the wall in a
/// real session, shallow enough that the clones stay cheap.
pub const LIMIT: usize = 40;

pub struct History<T> {
    steps: Vec<T>,
    redo: Vec<T>,
    /// The redo stack as it was before the latest push. An edit that turns
    /// out not to be one (a stray click, an abandoned caption) gives it back,
    /// so a misclick after an undo does not cost the redo.
    redo_before_push: Vec<T>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        History {
            steps: Vec::new(),
            redo: Vec::new(),
            redo_before_push: Vec::new(),
        }
    }
}

impl<T> History<T> {
    /// Record `before` as an undo point. Call before mutating. A new edit
    /// ends whatever could have been redone.
    pub fn push(&mut self, before: T) {
        self.record(before);
        self.redo_before_push = std::mem::take(&mut self.redo);
    }

    fn record(&mut self, step: T) {
        self.steps.push(step);
        if self.steps.len() > LIMIT {
            self.steps.remove(0);
        }
    }

    /// Drop the most recent step without applying it, for an edit that turned
    /// out not to be one (a stray click that drew nothing).
    pub fn discard(&mut self) {
        self.steps.pop();
        self.redo = std::mem::take(&mut self.redo_before_push);
    }

    /// Take back the most recent step and hand it out to be applied, as if
    /// the edit it began had never happened. Not redoable.
    pub fn revert(&mut self) -> Option<T> {
        let step = self.steps.pop()?;
        self.redo = std::mem::take(&mut self.redo_before_push);
        Some(step)
    }

    /// Step back. `current` is the state being replaced; it becomes redoable.
    pub fn undo(&mut self, current: T) -> Option<T> {
        let step = self.steps.pop()?;
        self.redo.push(current);
        self.redo_before_push.clear();
        Some(step)
    }

    /// Step forward again. `current` becomes undoable, and the rest of the
    /// redo stack stays.
    pub fn redo(&mut self, current: T) -> Option<T> {
        let step = self.redo.pop()?;
        self.record(current);
        self.redo_before_push.clear();
        Some(step)
    }

    #[cfg(test)]
    pub fn depth(&self) -> usize {
        self.steps.len()
    }
}

/// Ctrl+Y, or Ctrl+Shift+Z: the two redo chords Windows apps use. Plain
/// Ctrl+Z is undo. `key` is the virtual key pressed with Ctrl held.
pub fn is_redo_key(key: u16, shift: bool) -> bool {
    key == 0x59 || (key == 0x5A && shift)
}

/// Whether a Ctrl chord is undo or redo at all.
pub fn is_history_key(key: u16) -> bool {
    key == 0x5A || key == 0x59
}

/// Picking a tool arms it until it is put away: picking the armed one again
/// disarms, picking another switches. Nothing else clears it except Esc, so a
/// run of boxes or arrows takes one trip to the palette.
pub fn tool_after_pick<T: PartialEq + Copy>(current: Option<T>, picked: T) -> Option<T> {
    (current != Some(picked)).then_some(picked)
}

/// The editors' UI font: Segoe UI at `height` pixels.
pub unsafe fn make_font(height: i32, weight: i32) -> HFONT {
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        FONT_OUTPUT_PRECISION(0),
        FONT_CLIP_PRECISION(0),
        CLEARTYPE_QUALITY,
        FF_DONTCARE.0 as u32,
        w!("Segoe UI"),
    )
}

#[cfg(test)]
mod tests {
    use super::{is_history_key, is_redo_key, tool_after_pick, History, LIMIT};

    #[test]
    fn undo_restores_the_state_from_before_each_edit() {
        let mut history = History::default();
        history.push(0);
        history.push(1);
        history.push(2);
        assert_eq!(history.depth(), 3);
        // Newest first, and each undo hands back the "before" of its edit.
        assert_eq!(history.undo(3), Some(2));
        assert_eq!(history.undo(2), Some(1));
        assert_eq!(history.undo(1), Some(0));
        assert_eq!(history.undo(0), None);
    }

    #[test]
    fn redo_walks_forward_again_through_what_undo_replaced() {
        let mut history = History::default();
        history.push(0);
        history.push(1);
        assert_eq!(history.undo(2), Some(1));
        assert_eq!(history.undo(1), Some(0));
        assert_eq!(history.redo(0), Some(1));
        assert_eq!(history.redo(1), Some(2));
        assert_eq!(history.redo(2), None);
        // A redone step is undoable again.
        assert_eq!(history.undo(2), Some(1));
        assert_eq!(history.redo(1), Some(2));
    }

    #[test]
    fn a_new_edit_after_undo_clears_redo() {
        let mut history = History::default();
        history.push(0);
        assert_eq!(history.undo(1), Some(0));
        history.push(0);
        assert_eq!(history.redo(1), None);
    }

    #[test]
    fn a_stray_click_or_an_abandoned_edit_after_undo_keeps_redo() {
        let mut history = History::default();
        history.push(0);
        assert_eq!(history.undo(1), Some(0));
        // A click that drew nothing pushes, then takes it back.
        history.push(0);
        history.discard();
        assert_eq!(history.redo(0), Some(1));
        // Undo again, then start and abandon an edit.
        assert_eq!(history.undo(1), Some(0));
        history.push(0);
        assert_eq!(history.revert(), Some(0));
        assert_eq!(history.depth(), 0);
        assert_eq!(history.redo(0), Some(1));
    }

    #[test]
    fn a_discarded_step_is_not_undoable() {
        let mut history = History::default();
        history.push(0);
        history.push(1);
        history.discard();
        assert_eq!(history.depth(), 1);
        assert_eq!(history.undo(1), Some(0));
        assert_eq!(history.undo(0), None);
        // Discarding an empty stack is a no-op, not a panic.
        history.discard();
        assert_eq!(history.revert(), None);
    }

    #[test]
    fn history_forgets_the_oldest_steps_past_the_limit() {
        let mut history = History::default();
        for n in 0..LIMIT + 10 {
            history.push(n);
        }
        assert_eq!(history.depth(), LIMIT);
        assert_eq!(history.undo(0), Some(LIMIT + 9));
        let mut last = 0;
        while let Some(step) = history.undo(0) {
            last = step;
        }
        assert_eq!(last, 10);
        // Redo is bounded the same way on the way back.
        for _ in 0..LIMIT + 5 {
            let _ = history.redo(0);
        }
        assert!(history.depth() <= LIMIT);
    }

    #[test]
    fn picking_the_armed_tool_puts_it_away() {
        assert_eq!(tool_after_pick(None, 3), Some(3));
        assert_eq!(tool_after_pick(Some(3), 3), None);
        assert_eq!(tool_after_pick(Some(2), 3), Some(3));
    }

    #[test]
    fn redo_chords_are_ctrl_y_and_ctrl_shift_z() {
        assert!(is_redo_key(0x59, false));
        assert!(is_redo_key(0x59, true));
        assert!(is_redo_key(0x5A, true));
        assert!(!is_redo_key(0x5A, false));
        assert!(is_history_key(0x5A) && is_history_key(0x59));
        assert!(!is_history_key(0x58));
    }
}
