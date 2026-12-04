//! The issues found in Block texts before, kept between sessions so that a Document opened again
//! is not checked from the start: Harper takes several seconds over a long Document. Entries are
//! keyed by a hash of the Block's text and saved under a stamp of what checked them.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Issue;

pub const MEMO_FILE_NAME: &str = "spelling-memo.json";

/// What decides the issues of a text. Entries saved under another stamp are dropped, so change
/// it whenever Harper, Spellbook, the dictionaries or the checking rules change.
pub const STAMP: &str = "harper-core 3.2.0, spellbook 0.4.2, pt_BR 2026-11-24, rules 1";

/// The most Block texts kept; the ones used least recently go first.
const MAX_ENTRIES: usize = 50_000;

type Key = [u8; 16];

#[derive(Serialize, Deserialize)]
struct Stored {
    stamp: String,
    /// Most recently used first.
    entries: Vec<(String, Vec<Issue>)>,
}

/// Block texts checked before and the issues found in each.
#[derive(Default)]
pub struct Memo {
    entries: HashMap<Key, (u64, Vec<Issue>)>,
    /// Counts uses, to know which entries were used last.
    clock: u64,
    changed: bool,
}

fn key_of(text: &str) -> Key {
    let digest = Sha256::digest(text.as_bytes());
    let mut key = [0; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

fn key_to_hex(key: &Key) -> String {
    format!("{:032x}", u128::from_be_bytes(*key))
}

fn key_from_hex(hex: &str) -> Option<Key> {
    (hex.len() == 32)
        .then(|| u128::from_str_radix(hex, 16).ok())
        .flatten()
        .map(u128::to_be_bytes)
}

impl Memo {
    /// Reads a saved memo. One saved under another stamp, or unreadable, starts empty.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let Ok(stored) = serde_json::from_str::<Stored>(text) else {
            return Self::default();
        };
        if stored.stamp != STAMP {
            return Self::default();
        }
        let count = stored.entries.len() as u64;
        let entries = stored
            .entries
            .into_iter()
            .zip((0..count).rev())
            .filter_map(|((hex, issues), used)| Some((key_from_hex(&hex)?, (used, issues))))
            .collect();
        Self {
            entries,
            clock: count,
            changed: false,
        }
    }

    /// The issues found in `text` before, if it was checked.
    pub fn recall(&mut self, text: &str) -> Option<Vec<Issue>> {
        self.clock += 1;
        let clock = self.clock;
        self.entries.get_mut(&key_of(text)).map(|(used, issues)| {
            *used = clock;
            issues.clone()
        })
    }

    /// Keeps the issues just found in `text`.
    pub fn remember(&mut self, text: &str, issues: Vec<Issue>) {
        self.clock += 1;
        self.entries.insert(key_of(text), (self.clock, issues));
        self.changed = true;
    }

    /// The memo to save when something was added since the last call, or `None`.
    pub fn take_changes(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        let mut entries: Vec<(&Key, &(u64, Vec<Issue>))> = self.entries.iter().collect();
        entries.sort_unstable_by_key(|(_, (used, _))| std::cmp::Reverse(*used));
        entries.truncate(MAX_ENTRIES);
        let stored = Stored {
            stamp: STAMP.to_string(),
            entries: entries
                .into_iter()
                .map(|(key, (_, issues))| (key_to_hex(key), issues.clone()))
                .collect(),
        };
        serde_json::to_string(&stored)
            .map_err(|error| log::warn!("The spelling memo could not be written: {error}"))
            .ok()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spelling::IssueKind;

    fn issue(at: usize) -> Issue {
        Issue {
            range: at..at + 3,
            kind: IssueKind::Spelling,
            message: "Not in the Portuguese dictionary.".into(),
            replacements: vec!["the".into(), "tea".into()],
        }
    }

    #[test]
    fn a_text_checked_before_is_recalled_after_a_save() {
        let mut memo = Memo::default();
        memo.remember("Teh cat.", vec![issue(0)]);
        memo.remember("A clean line.", Vec::new());
        let mut again = Memo::parse(&memo.take_changes().unwrap());
        assert_eq!(again.recall("Teh cat."), Some(vec![issue(0)]));
        assert_eq!(again.recall("A clean line."), Some(Vec::new()));
        assert_eq!(again.recall("Never checked."), None);
    }

    #[test]
    fn a_memo_from_another_checker_is_dropped() {
        let mut memo = Memo::default();
        memo.remember("Teh cat.", vec![issue(0)]);
        let saved = memo
            .take_changes()
            .unwrap()
            .replace(STAMP, "harper-core 0.1.0");
        assert!(Memo::parse(&saved).is_empty());
        assert!(Memo::parse("not json").is_empty());
    }

    #[test]
    fn only_new_entries_ask_for_a_save() {
        let mut memo = Memo::default();
        assert_eq!(memo.take_changes(), None);
        memo.remember("One.", Vec::new());
        assert!(memo.take_changes().is_some());
        memo.recall("One.");
        assert_eq!(memo.take_changes(), None);
    }

    #[test]
    fn the_least_recently_used_texts_go_first_when_full() {
        let mut memo = Memo::default();
        for n in 0..=MAX_ENTRIES {
            memo.remember(&format!("Block {n}."), Vec::new());
        }
        memo.recall("Block 0.");
        let mut again = Memo::parse(&memo.take_changes().unwrap());
        assert_eq!(again.len(), MAX_ENTRIES);
        assert!(again.recall("Block 0.").is_some());
        assert!(again.recall("Block 1.").is_none());
        assert!(again.recall(&format!("Block {MAX_ENTRIES}.")).is_some());
    }

    #[test]
    fn recency_survives_a_save() {
        let mut memo = Memo::default();
        memo.remember("Old.", Vec::new());
        memo.remember("New.", Vec::new());
        memo.recall("Old.");
        let again = Memo::parse(&memo.take_changes().unwrap());
        let used = |text: &str| again.entries[&key_of(text)].0;
        assert!(used("Old.") > used("New."));
    }

    /// The stamp names the checker versions in the lock file, so updating either drops the
    /// memo instead of showing marks the new checker would not make.
    #[test]
    fn the_stamp_names_the_locked_checker_versions() {
        let lock = include_str!("../../../../Cargo.lock");
        for name in ["harper-core", "spellbook"] {
            let header = format!("name = \"{name}\"\nversion = \"");
            let at = lock.find(&header).unwrap() + header.len();
            let version = &lock[at..at + lock[at..].find('"').unwrap()];
            assert!(
                STAMP.contains(&format!("{name} {version}")),
                "update STAMP for {name} {version}"
            );
        }
    }
}
