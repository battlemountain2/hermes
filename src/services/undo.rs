// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(test)]
mod tests;

use crate::model::{FileEntry, Location};
use std::collections::VecDeque;

const MAX_UNDO_ENTRIES: usize = 20;

/// A reversible file operation that can be undone.
#[derive(Clone, Debug)]
pub enum UndoEntry {
    Rename {
        location: Location,
        old_name: String,
        new_name: String,
    },
    #[expect(
        dead_code,
        reason = "Move, Create, and Duplicate undo entries are queued for Wave 2 wiring"
    )]
    Move {
        sources: Vec<Location>,
        destination: Location,
    },
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Trash undo is queued once trash:/// URI tracking lands in Wave 2"
        )
    )]
    Trash {
        entries: Vec<FileEntry>,
    },
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Move, Create, and Duplicate undo entries are queued for Wave 2 wiring"
        )
    )]
    Create {
        location: Location,
    },
    #[expect(
        dead_code,
        reason = "Move, Create, and Duplicate undo entries are queued for Wave 2 wiring"
    )]
    Duplicate {
        created: Vec<Location>,
    },
    BatchRename {
        renames: Vec<(Location, String, String)>,
    },
}

impl UndoEntry {
    /// Returns a human-readable description of the operation that would be undone.
    pub fn description(&self) -> String {
        match self {
            Self::Rename { old_name, .. } => format!("Undo rename of {old_name}"),
            Self::Move { sources, .. } => {
                if sources.len() == 1 {
                    format!("Undo move of {}", sources[0].display_name())
                } else {
                    format!("Undo move of {} items", sources.len())
                }
            }
            Self::Trash { entries, .. } => {
                if entries.len() == 1 {
                    format!("Undo trash of {}", entries[0].display_name)
                } else {
                    format!("Undo trash of {} items", entries.len())
                }
            }
            Self::Create { location } => {
                format!("Undo creation of {}", location.display_name())
            }
            Self::Duplicate { created, .. } => {
                if created.len() == 1 {
                    format!("Undo duplicate of {}", created[0].display_name())
                } else {
                    format!("Undo duplicate of {} items", created.len())
                }
            }
            Self::BatchRename { renames } => {
                if renames.len() == 1 {
                    format!("Undo rename of {}", renames[0].2)
                } else {
                    format!("Undo rename of {} items", renames.len())
                }
            }
        }
    }
}

/// A bounded stack of reversible file operations.
#[derive(Debug, Default)]
pub struct UndoHistory {
    entries: VecDeque<UndoEntry>,
}

impl UndoHistory {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }

    pub fn push(&mut self, entry: UndoEntry) {
        if self.entries.len() >= MAX_UNDO_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn pop(&mut self) -> Option<UndoEntry> {
        self.entries.pop_back()
    }

    pub fn can_undo(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn describe_last(&self) -> Option<String> {
        self.entries.back().map(UndoEntry::description)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "Used by undo tests and Wave 2 UI"))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "Used by undo tests and Wave 2 UI"))]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn undo_with(
        &mut self,
        f: impl FnOnce(UndoEntry) -> bool,
    ) -> Option<String> {
        let entry = self.pop()?;
        let desc = entry.description();
        if f(entry) {
            Some(desc)
        } else {
            None
        }
    }
}
