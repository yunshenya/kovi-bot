// SPDX-License-Identifier: GPL-3.0-only
//! Config file stamps, so a file edit and an in-memory edit cannot clobber
//! each other.
//!
//! surfcore `src/config-stamps.js` compares `${mtimeMs}:${size}` and treats a
//! missing stamp as "not stale" (old client, or the file cannot be read).
//! surfcore `loadSocialV2State` uses the swapped `${size}:${mtimeMs}`
//! fingerprint for the same "do not write over a newer file" rule. This port
//! stores `size:mtime_ms` (integer milliseconds). Both sides of a compare must
//! use that order; equality is on the whole string.
//!
//! The adopted book is also persisted as `surf_documents.name = 'config-stamps'`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value};

pub const MAIN_CONFIG: &str = "bot.conf.toml";
pub const OVERRIDE_CONFIG: &str = "bot.conf.override.toml";
pub const DOCUMENT: &str = "config-stamps";

static ADOPTED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// `${size}:${mtime_ms}`.
pub fn format_stamp(size: u64, mtime_ms: u128) -> String {
    format!("{size}:{mtime_ms}")
}

/// Stamp of `path`. Missing or unreadable files return `""` (surfcore: not stale).
pub fn file_stamp(path: &Path) -> String {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return String::new(),
    };
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format_stamp(meta.len(), mtime_ms)
}

/// surfcore `isStale`. An empty provided stamp (old client) or an empty
/// current stamp (file unreadable) is not a conflict.
pub fn is_stale(provided: &str, current: &str) -> bool {
    if provided.is_empty() || current.is_empty() {
        return false;
    }
    provided != current
}

pub fn same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Logical names this process last loaded or successfully wrote.
pub fn adopted_book() -> StampBook {
    let guard = ADOPTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    StampBook {
        stamps: guard.clone(),
    }
}

pub fn adopted(name: &str) -> String {
    adopted_book().get(name).to_string()
}

/// Record the stamp of `path` under `name` after a load, reload, or our own write.
pub fn adopt_named(name: &str, path: &Path) {
    let stamp = file_stamp(path);
    let mut guard = ADOPTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if stamp.is_empty() {
        guard.remove(name);
    } else {
        guard.insert(name.to_string(), stamp);
    }
}

pub fn forget(name: &str) {
    let mut guard = ADOPTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.remove(name);
}

/// Refuse an in-memory save when the file moved since we adopted it.
/// `Ok` when we have no stamp yet (surfcore's old client).
pub fn ensure_current(name: &str, path: &Path) -> Result<(), String> {
    let known = adopted(name);
    let current = file_stamp(path);
    if is_stale(&known, &current) {
        return Err(format!(
            "CONFIG_STALE 配置已被别处修改（{name}），本次保存未执行。重新读取磁盘上的配置后再改；直接覆盖会丢掉文件里的修改"
        ));
    }
    Ok(())
}

/// In-memory editor holds `base`. `current` is the disk now.
/// `Err` lists the keys that moved. The caller must not write.
pub fn guard_memory_save(base: &StampBook, current: &StampBook) -> Result<(), Vec<String>> {
    let stale = base.stale_keys(current);
    if stale.is_empty() { Ok(()) } else { Err(stale) }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StampBook {
    stamps: BTreeMap<String, String>,
}

impl StampBook {
    pub fn insert(&mut self, name: impl Into<String>, stamp: impl Into<String>) {
        let stamp = stamp.into();
        let name = name.into();
        if stamp.is_empty() {
            self.stamps.remove(&name);
        } else {
            self.stamps.insert(name, stamp);
        }
    }

    pub fn get(&self, name: &str) -> &str {
        self.stamps.get(name).map(String::as_str).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }

    pub fn capture(&mut self, name: &str, path: &Path) {
        self.insert(name, file_stamp(path));
    }

    /// Keys in `self` whose stamp does not match `current`.
    pub fn stale_keys(&self, current: &StampBook) -> Vec<String> {
        self.stamps
            .iter()
            .filter(|(name, provided)| {
                let now = current.stamps.get(*name).map(String::as_str).unwrap_or("");
                is_stale(provided, now)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn to_json(&self) -> Value {
        let mut stamps = Map::new();
        for (name, stamp) in &self.stamps {
            stamps.insert(name.clone(), Value::String(stamp.clone()));
        }
        Value::Object(Map::from_iter([(
            "stamps".to_string(),
            Value::Object(stamps),
        )]))
    }

    pub fn from_json(value: &Value) -> Self {
        let mut book = StampBook::default();
        let Some(stamps) = value.get("stamps").and_then(Value::as_object) else {
            return book;
        };
        for (name, stamp) in stamps {
            if let Some(stamp) = stamp.as_str() {
                book.insert(name.clone(), stamp);
            }
        }
        book
    }
}

/// What to do with the `config-stamps` document after looking at disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconcile {
    /// Memory matches disk and the document should learn that stamp.
    PersistDisk,
    /// Document, memory, and disk agree.
    InSync,
    /// Disk moved since this process adopted the file. Do not overwrite it
    /// from memory, and do not replace the stored stamp.
    FileEdited { stale: Vec<String> },
}

pub fn reconcile(adopted: &StampBook, disk: &StampBook, stored: &StampBook) -> Reconcile {
    let memory_vs_disk = adopted.stale_keys(disk);
    if !memory_vs_disk.is_empty() {
        return Reconcile::FileEdited {
            stale: memory_vs_disk,
        };
    }
    if stored.is_empty() || !stored.stale_keys(disk).is_empty() {
        Reconcile::PersistDisk
    } else {
        Reconcile::InSync
    }
}
