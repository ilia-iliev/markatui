//! The recovery history as the writer meets it: checkpoints handed over as the editor
//! takes them, one more in a pause, and a way to look back through the copies and put
//! one in place of the document.
//!
//! Looking back is a mode of its own. The copy chosen is drawn where the document is, as
//! it reads, and the foot of the screen says how old it is; restoring it is an edit like
//! any other, so undo takes it back and nothing reaches the file until it is saved.

use super::{App, Mode};
use crate::active::Step;
use crate::editor::Editor;
use crate::recovery::Version;

use std::time::{Duration, Instant};

/// How long the keyboard has to be quiet before the document is checkpointed.
const IDLE: Duration = Duration::from_secs(5);
/// How long after one checkpoint taken in a pause the next may be. Those taken before an
/// edit come whenever the edit does.
const CHECKPOINT: Duration = Duration::from_secs(60);

/// What the foot of the screen says when there is nothing to look back through.
const NO_VERSIONS: &str = "No recovery history for this file yet";

/// The copies being looked through, and the one on the screen.
pub(super) struct Browse {
    versions: Vec<Version>,
    choice: usize,
    preview: Editor,
    /// Where the window stood over the document, to go back to.
    scroll: usize,
}

impl App {
    /// Hand the editor's checkpoints to the thread that writes them.
    pub(super) fn send_checkpoints(&mut self) {
        for checkpoint in self.editor.take_checkpoints() {
            self.recovery.send(checkpoint);
        }
    }

    /// A pause after an edit is when the text is worth a copy — but only so often.
    pub(super) fn checkpoint_when_idle(&mut self) {
        let idle = self.edited_at.is_some_and(|at| at.elapsed() >= IDLE);
        let due = self.checkpointed_at.is_none_or(|at| at.elapsed() >= CHECKPOINT);
        if !idle || !due {
            return;
        }
        self.edited_at = None;
        self.checkpointed_at = Some(Instant::now());
        self.editor.checkpoint();
        self.send_checkpoints();
    }

    pub(super) fn open_recovery(&mut self) {
        let versions = self.recovery.versions();
        if versions.is_empty() {
            self.notice.push(NO_VERSIONS.to_string());
            return;
        }
        let preview = Editor::open(versions[0].path());
        self.browse = Some(Browse { versions, choice: 0, preview, scroll: self.scroll });
        self.mode = Mode::Recovering;
        self.scroll = 0;
    }

    /// The copy `step` along: down is older, up is newer.
    pub(super) fn step_version(&mut self, step: Step) {
        let Some(browse) = &mut self.browse else { return };
        let choice = browse.choice.saturating_add_signed(step as isize);
        if choice >= browse.versions.len() || choice == browse.choice {
            return;
        }
        browse.choice = choice;
        browse.preview = Editor::open(browse.versions[choice].path());
        self.scroll = 0;
    }

    /// Put the copy on the screen in place of the document, as one edit.
    pub(super) fn restore_version(&mut self) {
        let Some(browse) = self.close_recovery() else { return };
        let version = &browse.versions[browse.choice];
        match version.text() {
            Ok(text) => {
                self.edit(|editor| editor.restore_version(&text));
                self.notice.push(format!("Restored the copy from {}", ago(version.age())));
            }
            Err(error) => {
                self.editor.error =
                    Some(format!("Could not read {}: {error}", version.path().display()));
            }
        }
    }

    /// Back to the document, and to where the window stood over it.
    pub(super) fn close_recovery(&mut self) -> Option<Browse> {
        self.mode = Mode::Editing;
        let browse = self.browse.take()?;
        self.scroll = browse.scroll;
        Some(browse)
    }

    /// Which copy of how many, how old it is and why it was kept, and the keys.
    pub(super) fn recovery_lines(&self) -> Vec<String> {
        let Some(browse) = &self.browse else { return Vec::new() };
        let version = &browse.versions[browse.choice];
        let why = if version.urgent() { "before an edit" } else { "in a pause" };
        vec![
            format!(
                "RECOVER  {}/{}  {}, {why}",
                browse.choice + 1,
                browse.versions.len(),
                ago(version.age())
            ),
            "↓ older   ↑ newer   enter restore   esc back".to_string(),
        ]
    }
}

/// The document being drawn, out of the two fields it can be: borrowed field by field so
/// that the rest of the app stays free to change while it is held.
pub(super) fn shown<'a>(editor: &'a Editor, browse: &'a Option<Browse>) -> &'a Editor {
    match browse {
        Some(browse) => &browse.preview,
        None => editor,
    }
}

/// How long ago, as a writer would say it.
fn ago(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0 => "just now".to_string(),
        1..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} h ago", minutes / 60),
        1440..2880 => "1 day ago".to_string(),
        _ => format!("{} days ago", minutes / 1440),
    }
}
