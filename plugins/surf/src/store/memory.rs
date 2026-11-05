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

/// 归档记录的分段（`fullSectionOf`，surfcore `src/memory-card.js`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveSection {
    Owner,
    Bili,
    Qq,
    Pet,
    #[default]
    Other,
}

impl ArchiveSection {
    /// 顺序即 [`ArchiveTotals::counts`] 的下标顺序。
    pub const ALL: [Self; 5] = [Self::Owner, Self::Bili, Self::Qq, Self::Pet, Self::Other];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Bili => "bili",
            Self::Qq => "qq",
            Self::Pet => "pet",
            Self::Other => "other",
        }
    }

    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Owner => 0,
            Self::Bili => 1,
            Self::Qq => 2,
            Self::Pet => 3,
            Self::Other => 4,
        }
    }
}

/// 反解 `fullSectionOf` 的字符串（落库列只为审计/汇总，读回来要能对上）。
/// 未知值落到 [`ArchiveSection::Other`]，所以不会失败。
impl std::str::FromStr for ArchiveSection {
    type Err = std::convert::Infallible;

    fn from_str(section: &str) -> Result<Self, Self::Err> {
        Ok(match section {
            "owner" => Self::Owner,
            "bili" => Self::Bili,
            "qq" => Self::Qq,
            "pet" => Self::Pet,
            _ => Self::Other,
        })
    }
}

/// 一条归档记录，外加写入时算好的派生存量。
///
/// `chars` 是记录 `text` 的 UTF-16 长度（JS 的 `.length`），`section` 是
/// `fullSectionOf` 的结果。两者都只在写入时算一次：统计重建（stats 文件丢失
/// 时的兜底）按列汇总即可，不必再把 100 MB 全文读回来重扫。
#[derive(Clone, Debug)]
pub struct ArchivedLine {
    pub line: String,
    pub chars: u64,
    pub section: ArchiveSection,
    /// 记录的 `id`（`mem_*` / `kovi_*`）。
    ///
    /// 折叠时靠它判断「这条已经进过档了」：`fullArchivedAt` 只活在内存卡里，
    /// 卡片一被截断、记录再从表里折回来就丢了标记，没有 id 就会重复归档。
    pub record_id: String,
}

/// 归档文件的累计量。
///
/// 行表实现靠它代替「读全文再统计」；`counts` 的下标见
/// [`ArchiveSection::ALL`]。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveTotals {
    pub records: u64,
    pub bytes: u64,
    pub chars: u64,
    pub counts: [u64; 5],
}

/// The persisted artifacts of the memory card engine, addressed by file path.
///
/// Functions mirror the Node `fs` calls the surfcore module uses: `read` is
/// `readFileSync(..., 'utf8')`, `append` is `appendFileSync`, `size` is
/// `statSync(...).size`, `read_from` reads from a byte offset (used for tail
/// scans). Missing files return `None`.
/// `Send` 是必需的：会话要在 `tokio::spawn` 的异步块里驱动工具循环，
/// 而工具（`qq_memory_search`）需要拿到 `&mut dyn MemoryCardStore`。
pub trait MemoryCardStore: Send {
    fn read(&self, file: &str) -> Option<String>;
    fn write(&mut self, file: &str, text: &str);
    fn append(&mut self, file: &str, text: &str);
    fn exists(&self, file: &str) -> bool;
    fn size(&self, file: &str) -> Option<u64>;
    fn remove(&mut self, file: &str);
    fn rename(&mut self, from: &str, to: &str);

    /// Bytes `[start, end)` decoded as UTF-8 (Node decodes with replacement).
    fn read_from(&self, file: &str, start: u64) -> Option<String>;

    /// 追加一批已经算好派生量的归档行。
    ///
    /// 默认实现退化成拼成文本再 [`Self::append`]——内存实现与测试替身走这条；
    /// 按行存表的实现覆盖它，只 INSERT 新行，不再重写整份档案。
    fn append_archive(&mut self, file: &str, lines: &[ArchivedLine]) {
        let mut text = String::new();
        for line in lines {
            text.push_str(&line.line);
            text.push('\n');
        }
        self.append(file, &text);
    }

    /// 归档文件的累计量。
    ///
    /// `None` 表示这个实现不单独记账，调用方要退回「读全文再统计」。
    fn archive_totals(&self, _file: &str) -> Option<ArchiveTotals> {
        None
    }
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
