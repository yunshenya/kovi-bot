// SPDX-License-Identifier: GPL-3.0-only
//! Storage abstraction for the memory card (M27).
//!
//! surfcore persists the card as a set of files under `<memoryDir>/`
//! (surfcore `src/memory-card.js:170`). The port keeps the exact same
//! side effects but routes every read/write through [`MemoryCardStore`], so
//! the engine never touches the filesystem. [`InMemoryMemoryCardStore`] is the
//! test double; P3 will provide a database-backed implementation.

use std::collections::BTreeMap;

/// `memory-card.json` — the decaying card value.
pub const FILE_CARD: &str = "memory-card.json";
/// `memory-card.md` — human readable render.
pub const FILE_MARKDOWN: &str = "memory-card.md";
/// `memory-card-prompt-qq.md` — QQ prompt injection block.
pub const FILE_PROMPT_QQ: &str = "memory-card-prompt-qq.md";
/// `memory-card-prompt-bili.md` — B站 prompt injection block.
pub const FILE_PROMPT_BILI: &str = "memory-card-prompt-bili.md";
/// `memory-inbox.jsonl` — append-only inbox written by the bridge.
pub const FILE_INBOX: &str = "memory-inbox.jsonl";
/// `memory-card-full.jsonl` — append-only full archive.
pub const FILE_FULL_JSONL: &str = "memory-card-full.jsonl";
/// `memory-card-full-stats.json` — full archive counters.
pub const FILE_FULL_STATS: &str = "memory-card-full-stats.json";
/// `memory-card-full.md` — optional full archive export.
pub const FILE_FULL_MARKDOWN: &str = "memory-card-full.md";
/// Legacy single-JSON full archive, migrated to JSONL on first maintenance.
pub const FILE_FULL_JSON: &str = "memory-card-full.json";

/// The persisted artifacts of the memory card engine, addressed by file path.
///
/// Functions mirror the Node `fs` calls the surfcore module uses: `read` is
/// `readFileSync(..., 'utf8')`, `append` is `appendFileSync`, `size` is
/// `statSync(...).size`, `read_from` reads from a byte offset (used for tail
/// scans). Missing files return `None`.
pub trait MemoryCardStore {
    fn read(&self, file: &str) -> Option<String>;
    fn write(&mut self, file: &str, text: &str);
    fn append(&mut self, file: &str, text: &str);
    fn exists(&self, file: &str) -> bool;
    fn size(&self, file: &str) -> Option<u64>;
    fn remove(&mut self, file: &str);
    fn rename(&mut self, from: &str, to: &str);

    /// Bytes `[start, end)` decoded as UTF-8 (Node decodes with replacement).
    fn read_from(&self, file: &str, start: u64) -> Option<String>;
}

/// In-memory implementation. Files are stored as UTF-8 text keyed by path.
#[derive(Clone, Debug, Default)]
pub struct InMemoryMemoryCardStore {
    files: BTreeMap<String, String>,
}

impl InMemoryMemoryCardStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Direct access for tests.
    pub fn text(&self, file: &str) -> Option<&str> {
        self.files.get(file).map(String::as_str)
    }

    pub fn lines(&self, file: &str) -> Vec<String> {
        self.files
            .get(file)
            .map(|t| {
                t.split('\n')
                    .filter(|l| !l.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl MemoryCardStore for InMemoryMemoryCardStore {
    fn read(&self, file: &str) -> Option<String> {
        self.files.get(file).cloned()
    }

    fn write(&mut self, file: &str, text: &str) {
        self.files.insert(file.to_string(), text.to_string());
    }

    fn append(&mut self, file: &str, text: &str) {
        self.files
            .entry(file.to_string())
            .or_default()
            .push_str(text);
    }

    fn exists(&self, file: &str) -> bool {
        self.files.contains_key(file)
    }

    fn size(&self, file: &str) -> Option<u64> {
        self.files.get(file).map(|t| t.len() as u64)
    }

    fn remove(&mut self, file: &str) {
        self.files.remove(file);
    }

    fn rename(&mut self, from: &str, to: &str) {
        if let Some(text) = self.files.remove(from) {
            self.files.insert(to.to_string(), text);
        }
    }

    fn read_from(&self, file: &str, start: u64) -> Option<String> {
        let text = self.files.get(file)?;
        let bytes = text.as_bytes();
        let start = (start as usize).min(bytes.len());
        Some(String::from_utf8_lossy(&bytes[start..]).into_owned())
    }
}
