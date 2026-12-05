//! The issues found in Block texts before, kept between sessions so that a Document opened again
//! is not checked from the start: Harper takes several seconds over a long Document. Entries are
//! keyed by a hash of the Block's text and saved under a stamp of what checked them.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Issue;

pub const MEMO_FILE_NAME: &str = "spelling-memo.json";

/// The checker versions. The full stamp ([`stamp`]) adds a hash of the dictionaries and of the
/// checking code, so any change to either drops the entries saved before it.
const VERSIONS: &str = "harper-core 3.2.0, spellbook 0.4.2";

/// What the issues of a text depend on: the files of this module that decide them (language,
/// words, rules, replacements) and the Portuguese dictionary.
const CHECKER_SOURCES: &[&[u8]] = &[
    include_bytes!("mod.rs"),
    include_bytes!("english.rs"),
    include_bytes!("portuguese.rs"),
    include_bytes!("words.rs"),
    super::portuguese::AFF,
    super::portuguese::DIC,
];

static STAMP: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = Sha256::new();
    for source in CHECKER_SOURCES {
        hasher.update(source);
    }
    let digest = hasher.finalize();
    format!("{VERSIONS}, {}", key_to_hex(&key_from(&digest)))
});

/// The stamp a memo is saved under; entries saved under another one are dropped.
#[must_use]
pub fn stamp() -> &'static str {
    &STAMP
}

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
pub struct IssueMemo {
    entries: HashMap<Key, (u64, Arc<[Issue]>)>,
    /// Counts uses, to know which entries were used last.
    clock: u64,
    /// Whether anything was added or used since the last save.
    changed: bool,
}

/// The entries of a memo at one moment, to save without holding the memo.
pub struct MemoSnapshot(Vec<(Key, u64, Arc<[Issue]>)>);

fn key_from(digest: &[u8]) -> Key {
    let mut key = [0; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

fn key_of(text: &str) -> Key {
    key_from(&Sha256::digest(text.as_bytes()))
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

impl IssueMemo {
    /// Reads a saved memo. One saved under another stamp starts empty.
    ///
    /// # Errors
    /// When the text is not a saved memo.
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        let stored = serde_json::from_str::<Stored>(text)?;
        if stored.stamp != stamp() {
            return Ok(Self::default());
        }
        let count = stored.entries.len() as u64;
        let entries = stored
            .entries
            .into_iter()
            .zip((0..count).rev())
            .filter_map(|((hex, issues), used)| {
                Some((key_from_hex(&hex)?, (used, Arc::from(issues))))
            })
            .collect();
        Ok(Self {
            entries,
            clock: count,
            changed: false,
        })
    }

    /// The issues found in `text` before, if it was checked.
    pub fn recall(&mut self, text: &str) -> Option<Vec<Issue>> {
        self.clock += 1;
        let clock = self.clock;
        let (used, issues) = self.entries.get_mut(&key_of(text))?;
        *used = clock;
        self.changed = true;
        Some(issues.to_vec())
    }

    /// Keeps the issues just found in `text`. Past a quarter over the limit, the texts used
    /// least recently are forgotten down to the limit.
    pub fn remember(&mut self, text: &str, issues: Vec<Issue>) {
        self.clock += 1;
        self.entries
            .insert(key_of(text), (self.clock, Arc::from(issues)));
        self.changed = true;
        if self.entries.len() > MAX_ENTRIES + MAX_ENTRIES / 4 {
            let mut used: Vec<u64> = self.entries.values().map(|(used, _)| *used).collect();
            let (_, &mut oldest_kept, _) =
                used.select_nth_unstable_by(MAX_ENTRIES - 1, |a, b| b.cmp(a));
            self.entries.retain(|_, (used, _)| *used >= oldest_kept);
        }
    }

    /// The entries to save when something changed since the last call, or `None`.
    pub fn take_changes(&mut self) -> Option<MemoSnapshot> {
        std::mem::take(&mut self.changed).then(|| {
            MemoSnapshot(
                self.entries
                    .iter()
                    .map(|(key, (used, issues))| (*key, *used, Arc::clone(issues)))
                    .collect(),
            )
        })
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

impl MemoSnapshot {
    /// The saved form: the [`MAX_ENTRIES`] texts used last, most recent first.
    ///
    /// # Errors
    /// When the issues cannot be written as JSON.
    pub fn to_json(mut self) -> Result<String, serde_json::Error> {
        self.0
            .sort_unstable_by_key(|(_, used, _)| std::cmp::Reverse(*used));
        self.0.truncate(MAX_ENTRIES);
        serde_json::to_string(&Stored {
            stamp: stamp().to_string(),
            entries: self
                .0
                .into_iter()
                .map(|(key, _, issues)| (key_to_hex(&key), issues.to_vec()))
                .collect(),
        })
    }
}

fn locked(memo: &Mutex<IssueMemo>) -> MutexGuard<'_, IssueMemo> {
    memo.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The issues of each text in `chunk`, in order: from `memo` for the texts checked before, and
/// from `check` for the rest, which `memo` then keeps. `check` is called only when some text is
/// new, without holding `memo`; when it fails (`None`) those texts get no issues and are not
/// kept.
pub fn recall_or_check(
    memo: &Mutex<IssueMemo>,
    chunk: Vec<String>,
    check: impl FnOnce(Vec<String>) -> Option<Vec<(String, Vec<Issue>)>>,
) -> Vec<(String, Vec<Issue>)> {
    let recalled: Vec<Option<Vec<Issue>>> = {
        let mut memo = locked(memo);
        chunk.iter().map(|text| memo.recall(text)).collect()
    };
    let missing: Vec<String> = chunk
        .iter()
        .zip(&recalled)
        .filter(|(_, issues)| issues.is_none())
        .map(|(text, _)| text.clone())
        .collect();
    let mut found = if missing.is_empty() {
        Vec::new()
    } else if let Some(checked) = check(missing) {
        let mut memo = locked(memo);
        for (text, issues) in &checked {
            memo.remember(text, issues.clone());
        }
        checked.into_iter().map(|(_, issues)| issues).collect()
    } else {
        Vec::new()
    }
    .into_iter();
    chunk
        .into_iter()
        .zip(recalled)
        .map(|(text, issues)| {
            let issues = issues.unwrap_or_else(|| found.next().unwrap_or_default());
            (text, issues)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spelling::IssueKind;
    use std::cell::RefCell;

    fn issue(at: usize) -> Issue {
        Issue {
            range: at..at + 3,
            kind: IssueKind::Spelling,
            message: "Not in the Portuguese dictionary.".into(),
            replacements: vec!["the".into(), "tea".into()],
        }
    }

    fn saved(memo: &mut IssueMemo) -> String {
        memo.take_changes().unwrap().to_json().unwrap()
    }

    #[test]
    fn a_text_checked_before_is_recalled_after_a_save() {
        let mut memo = IssueMemo::default();
        memo.remember("Teh cat.", vec![issue(0)]);
        memo.remember("A clean line.", Vec::new());
        let mut again = IssueMemo::parse(&saved(&mut memo)).unwrap();
        assert_eq!(again.recall("Teh cat."), Some(vec![issue(0)]));
        assert_eq!(again.recall("A clean line."), Some(Vec::new()));
        assert_eq!(again.recall("Never checked."), None);
    }

    #[test]
    fn a_memo_from_another_checker_is_dropped_and_a_broken_one_is_an_error() {
        let mut memo = IssueMemo::default();
        memo.remember("Teh cat.", vec![issue(0)]);
        let other = saved(&mut memo).replace(stamp(), "harper-core 0.1.0");
        assert_eq!(IssueMemo::parse(&other).unwrap().len(), 0);
        assert!(IssueMemo::parse("{\"stamp\": ").is_err());
    }

    #[test]
    fn only_a_memo_that_changed_or_was_used_asks_for_a_save() {
        let mut memo = IssueMemo::default();
        assert!(memo.take_changes().is_none());
        memo.remember("One.", Vec::new());
        assert!(memo.take_changes().is_some());
        assert!(memo.take_changes().is_none());
        memo.recall("Not there.");
        assert!(memo.take_changes().is_none());
        memo.recall("One.");
        assert!(memo.take_changes().is_some());
    }

    #[test]
    fn the_least_recently_used_texts_go_first_when_full() {
        let mut memo = IssueMemo::default();
        for n in 0..=MAX_ENTRIES {
            memo.remember(&format!("Block {n}."), Vec::new());
        }
        memo.recall("Block 0.");
        let mut again = IssueMemo::parse(&saved(&mut memo)).unwrap();
        assert_eq!(again.len(), MAX_ENTRIES);
        assert!(again.recall("Block 0.").is_some());
        assert!(again.recall("Block 1.").is_none());
        assert!(again.recall(&format!("Block {MAX_ENTRIES}.")).is_some());
    }

    #[test]
    fn the_memo_in_memory_stays_near_the_limit() {
        let mut memo = IssueMemo::default();
        let total = MAX_ENTRIES * 2;
        for n in 0..total {
            memo.remember(&format!("Draft {n}."), Vec::new());
        }
        assert!(memo.len() <= MAX_ENTRIES + MAX_ENTRIES / 4);
        assert!(memo.recall(&format!("Draft {}.", total - 1)).is_some());
        assert!(memo.recall("Draft 0.").is_none());
    }

    #[test]
    fn recency_survives_a_save() {
        let mut memo = IssueMemo::default();
        memo.remember("Old.", Vec::new());
        memo.remember("New.", Vec::new());
        memo.recall("Old.");
        let again = IssueMemo::parse(&saved(&mut memo)).unwrap();
        let used = |text: &str| again.entries[&key_of(text)].0;
        assert!(used("Old.") > used("New."));
    }

    #[test]
    fn recalled_and_checked_texts_keep_the_order_of_the_chunk() {
        let memo = Mutex::new(IssueMemo::default());
        locked(&memo).remember("A.", vec![issue(0)]);
        locked(&memo).remember("C.", vec![issue(1)]);
        let asked = RefCell::new(Vec::new());
        let found = recall_or_check(
            &memo,
            vec!["A.".into(), "B.".into(), "C.".into(), "D.".into()],
            |texts| {
                asked.replace(texts.clone());
                Some(
                    texts
                        .into_iter()
                        .enumerate()
                        .map(|(n, text)| (text, vec![issue(10 + n)]))
                        .collect(),
                )
            },
        );
        assert_eq!(asked.into_inner(), vec!["B.", "D."]);
        assert_eq!(
            found,
            vec![
                ("A.".into(), vec![issue(0)]),
                ("B.".into(), vec![issue(10)]),
                ("C.".into(), vec![issue(1)]),
                ("D.".into(), vec![issue(11)]),
            ]
        );
        assert_eq!(locked(&memo).recall("D."), Some(vec![issue(11)]));
    }

    #[test]
    fn a_chunk_the_memo_knows_needs_no_check() {
        let memo = Mutex::new(IssueMemo::default());
        locked(&memo).remember("A.", Vec::new());
        let found = recall_or_check(&memo, vec!["A.".into()], |_| {
            panic!("the memo knew every text")
        });
        assert_eq!(found, vec![("A.".into(), Vec::new())]);
    }

    #[test]
    fn a_failed_check_gives_no_issues_and_is_not_kept() {
        let memo = Mutex::new(IssueMemo::default());
        let found = recall_or_check(&memo, vec!["Teh.".into()], |_| None);
        assert_eq!(found, vec![("Teh.".into(), Vec::new())]);
        assert_eq!(locked(&memo).recall("Teh."), None);
    }

    /// The stamp names the checker versions in the lock file, so updating either drops the
    /// memo instead of showing marks the new checker would not make.
    #[test]
    fn the_stamp_names_every_locked_version_of_the_checkers() {
        let lock = include_str!("../../../../Cargo.lock");
        for name in ["harper-core", "spellbook"] {
            let header = format!("name = \"{name}\"\nversion = \"");
            let versions: Vec<&str> = lock
                .match_indices(&header)
                .map(|(at, _)| {
                    let at = at + header.len();
                    &lock[at..at + lock[at..].find('"').unwrap()]
                })
                .collect();
            assert_eq!(versions.len(), 1, "one locked {name}");
            assert!(
                stamp().contains(&format!("{name} {}", versions[0])),
                "update VERSIONS for {name} {}",
                versions[0]
            );
        }
    }
}
