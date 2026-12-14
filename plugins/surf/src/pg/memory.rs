// SPDX-License-Identifier: GPL-3.0-only
//! Postgres-backed [`MemoryCardStore`] (`surf_memory_files` + `surf_memory_archive`).
//!
//! 小文件（`memory-card.json`、prompt 块、inbox、stats…）照旧整份存一列：
//! [`PgMemoryCardStore::load`] 读一次，引擎跑在缓存上，[`PgMemoryCardStore::flush`]
//! 把改动过的那几个文件写回去（spec §存储 取舍："可用内存缓存+写回"）。
//!
//! `memory-card-full.jsonl` 是例外：它是 append-only 的全量档案，线上 2.5 天就
//! 涨到 100 MB，而原先整份存一列意味着**每次 append 都要重写 100 MB**（实测
//! 1.6 s/次，并且随体积线性变差，一天涨约 27 MB）。现在它一行一条记录存在
//! `surf_memory_archive`：
//!
//! - `append` 只 INSERT 新行（`flush` 时按批 UNNEST）；
//! - `size` 来自累计量，`read_from` 用 `end_offset` 切片；
//! - 缓存只保留尾部窗口 [`ARCHIVE_WINDOW_BYTES`]，进程内存不再随档案线性增长；
//! - 全量统计（stats 文件丢失时的兜底）改由
//!   [`MemoryCardStore::archive_totals`] 提供，不必把 100 MB 读回来重扫。
//!
//! 引擎的 trait 是同步的（照 Node `fs.*Sync` 抄的），缓存因此仍是唯一读源：
//! 档案超出窗口之后 `read()` 返回 `None`——只有 `stats_from_jsonl` 和
//! `read_all_full_records` 会读全文，前者已改成走累计量，后者在体积超阈值时
//! 提前返回。

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::{PgPool, Postgres};

use crate::js;
use crate::store::memory::{
    ArchiveSection, ArchiveTotals, ArchivedLine, FILE_FULL_JSONL, FILE_FULL_STATS, FILE_INBOX,
    InMemoryMemoryCardStore, MemoryCardStore,
};

/// 归档在内存里保留的尾部字节数。
///
/// 读侧的上限由调用方给：`recallFullMemory` 空查询取最后 2 MB，关键词扫描按
/// `maxScanBytes`（chunk 1 MB）向后取；16 MB 给这些留了余量。缓存涨到窗口的
/// 两倍才裁剪，避免每次 append 都搬一次字符串。
const ARCHIVE_WINDOW_BYTES: u64 = 16 * 1024 * 1024;

/// 迁移旧整列时每个 INSERT 批的行数。
const MIGRATION_BATCH: usize = 2_000;

/// 归档文件的运行态：累计量、尾部窗口起点、尚未落库的行。
#[derive(Clone, Default)]
struct ArchiveState {
    totals: ArchiveTotals,
    /// 已落库的字节数/行数；`pending` 落在它们之后。
    flushed_bytes: u64,
    flushed_records: u64,
    /// 缓存文本第一条字节的绝对偏移（0 = 缓存覆盖整份档案）。
    tail_start: u64,
    /// 尚未落库的行（append 之后、flush 之前）。
    pending: Vec<ArchivedLine>,
    /// flush 时先清空整份档案（`write` / `remove` 之后）。
    cleared: bool,
    /// 文件存在（哪怕是空文件）。
    present: bool,
}

impl ArchiveState {
    fn reset(&mut self) {
        self.totals = ArchiveTotals::default();
        self.flushed_bytes = 0;
        self.flushed_records = 0;
        self.tail_start = 0;
        self.pending.clear();
    }
}

/// 活存储只与从它创建的工作副本共享基线。任一侧被重新加载，就有新的身份。
enum Revision {
    Live(Arc<()>),
    Maintenance(Arc<()>),
}

fn is_inbox(file: &str) -> bool {
    file == FILE_INBOX || file.strip_suffix(".1") == Some(FILE_INBOX)
}

pub struct PgMemoryCardStore {
    pool: PgPool,
    character_id: String,
    revision: Revision,
    cache: InMemoryMemoryCardStore,
    dirty: BTreeSet<String>,
    archive: ArchiveState,
    /// 已进过档的记录 id（启动时读一次）。折叠前用它给记录打标，不然
    /// `fullArchivedAt` 会随卡片截断丢失，每次重启都整批重新归档。
    archived_ids: HashSet<String>,
}

impl PgMemoryCardStore {
    /// Load all memory files of `character_id`.
    ///
    /// 先把旧的整列归档迁到行表（幂等：迁完就删掉那一列），再只读尾部窗口。
    pub async fn load(pool: PgPool, character_id: &str) -> Result<Self, sqlx_core::Error> {
        Self::migrate_legacy_archive(&pool, character_id).await?;
        Self::repair_archive_ids(&pool, character_id).await?;

        let rows: Vec<(String, String, chrono::DateTime<chrono::Utc>)> = query_as(
            "SELECT file, content, updated_at FROM surf_memory_files WHERE character_id = $1",
        )
        .bind(character_id)
        .fetch_all(&pool)
        .await?;
        let mut cache = InMemoryMemoryCardStore::new();
        let mut marker = false;
        let mut inbox_files = Vec::new();
        for (file, content, updated) in rows {
            if file == FILE_FULL_JSONL {
                // 只剩存在标记；归档本体在 surf_memory_archive。
                marker = true;
                continue;
            }
            cache.write(&file, &content);
            if is_inbox(&file) {
                inbox_files.push((file, updated.timestamp_millis()));
            }
        }
        crate::memory_card::seed_inbox_cursors(&mut cache, &inbox_files);

        let (mut archive, tail) = Self::load_archive(&pool, character_id).await?;
        archive.present = archive.present || marker;
        if archive.totals.records > 0 {
            cache.write(FILE_FULL_JSONL, &tail);
        }

        let archived_ids = Self::load_archived_ids(&pool, character_id).await?;
        Ok(Self {
            pool,
            character_id: character_id.to_string(),
            revision: Revision::Live(Arc::new(())),
            cache,
            dirty: BTreeSet::new(),
            archive,
            archived_ids,
        })
    }

    /// 累计量 + 尾部窗口文本。
    async fn load_archive(
        pool: &PgPool,
        character_id: &str,
    ) -> Result<(ArchiveState, String), sqlx_core::Error> {
        type TotalsRow = (i64, i64, i64, i64, i64, i64, i64, i64);
        let (records, bytes, chars, owner, bili, qq, pet, other) = query_as::<Postgres, TotalsRow>(
            "SELECT COUNT(*)::bigint,
                    COALESCE(MAX(end_offset), 0)::bigint,
                    COALESCE(SUM(chars), 0)::bigint,
                    COUNT(*) FILTER (WHERE section = 'owner')::bigint,
                    COUNT(*) FILTER (WHERE section = 'bili')::bigint,
                    COUNT(*) FILTER (WHERE section = 'qq')::bigint,
                    COUNT(*) FILTER (WHERE section = 'pet')::bigint,
                    COUNT(*) FILTER (WHERE section = 'other')::bigint
               FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_one(pool)
        .await?;

        let totals = ArchiveTotals {
            records: records.max(0) as u64,
            bytes: bytes.max(0) as u64,
            chars: chars.max(0) as u64,
            counts: [
                owner.max(0) as u64,
                bili.max(0) as u64,
                qq.max(0) as u64,
                pet.max(0) as u64,
                other.max(0) as u64,
            ],
        };
        let mut state = ArchiveState {
            totals,
            flushed_bytes: totals.bytes,
            flushed_records: totals.records,
            present: totals.records > 0,
            ..ArchiveState::default()
        };

        let tail_from = totals.bytes.saturating_sub(ARCHIVE_WINDOW_BYTES);
        let rows: Vec<(i64, String)> = query_as::<Postgres, (i64, String)>(
            "SELECT end_offset, line
               FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2 AND end_offset > $3
              ORDER BY seq",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .bind(tail_from as i64)
        .fetch_all(pool)
        .await?;

        let mut text = String::new();
        for (end_offset, line) in rows {
            if text.is_empty() {
                let row_bytes = line.len() as u64 + 1;
                state.tail_start = (end_offset.max(0) as u64).saturating_sub(row_bytes);
            }
            text.push_str(&line);
            text.push('\n');
        }
        Ok((state, text))
    }

    /// 把旧的整列归档拆成行（幂等）。
    ///
    /// 只在 `surf_memory_files` 里还留着非空 `memory-card-full.jsonl` 时动作；
    /// 整个迁移在一个事务里，失败就整体回滚，不会留下半份行表。
    async fn migrate_legacy_archive(
        pool: &PgPool,
        character_id: &str,
    ) -> Result<(), sqlx_core::Error> {
        let content: Option<String> = query_scalar::<Postgres, String>(
            "SELECT content FROM surf_memory_files WHERE character_id = $1 AND file = $2",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_optional(pool)
        .await?;
        let Some(content) = content else {
            return Ok(());
        };
        if content.is_empty() {
            return Ok(());
        }

        let mut tx = pool.begin().await?;
        let existing: i64 = query_scalar::<Postgres, i64>(
            "SELECT COUNT(*)::bigint FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_one(&mut *tx)
        .await?;

        if existing == 0 {
            let mut batch: Vec<ArchivedLine> = Vec::with_capacity(MIGRATION_BATCH);
            let mut ends: Vec<i64> = Vec::with_capacity(MIGRATION_BATCH);
            let mut seq: i64 = 0;
            let mut offset: i64 = 0;
            for chunk in content.split_inclusive('\n') {
                offset += chunk.len() as i64;
                let line = chunk.strip_suffix('\n').unwrap_or(chunk);
                if line.is_empty() {
                    // 空行不建行，但字节仍计入 offset：size 要和原文件一致。
                    continue;
                }
                let (chars, section, record_id) = archived_metadata(line);
                seq += 1;
                batch.push(ArchivedLine {
                    line: line.to_string(),
                    chars,
                    section,
                    record_id,
                });
                ends.push(offset);
                if batch.len() >= MIGRATION_BATCH {
                    insert_archive_rows(
                        &mut tx,
                        character_id,
                        FILE_FULL_JSONL,
                        seq - batch.len() as i64,
                        &batch,
                        &ends,
                    )
                    .await?;
                    batch.clear();
                    ends.clear();
                }
            }
            if !batch.is_empty() {
                insert_archive_rows(
                    &mut tx,
                    character_id,
                    FILE_FULL_JSONL,
                    seq - batch.len() as i64,
                    &batch,
                    &ends,
                )
                .await?;
            }
        }

        // 无论哪条路径，旧整列都不再需要：行表是唯一真相。
        query("DELETE FROM surf_memory_files WHERE character_id = $1 AND file = $2")
            .bind(character_id)
            .bind(FILE_FULL_JSONL)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 已进过档的记录 id（折叠前给记录打标用）。
    async fn load_archived_ids(
        pool: &PgPool,
        character_id: &str,
    ) -> Result<HashSet<String>, sqlx_core::Error> {
        let rows: Vec<(String,)> = query_as::<Postgres, (String,)>(
            "SELECT DISTINCT record_id FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2 AND record_id <> ''",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// 给从记录表折回来的记录补上「已归档」标记。
    ///
    /// `fullArchivedAt` 原本只活在内存卡里：卡片被上限截断之后，下一次启动从
    /// `surf_memory_records` 折回来时标记已经丢了，于是整张卡被重新归档
    /// （线上 121,276 行里只有 4,610 个不同 id）。归档表才是「哪些 id 进过档」
    /// 的权威记录，折叠前按它补标记。
    ///
    /// 标记值只用来判真假（`archiveDecayedToFull` 只看 truthiness），这里统一
    /// 用本次加载的时间——真正的时间戳留在归档行自己的 `archivedAt` 里。
    pub fn stamp_archived(&self, rows: &mut [js::Val], stamp: &str) {
        if self.archived_ids.is_empty() {
            return;
        }
        for row in rows.iter_mut() {
            let id = row.get("id").to_string_or_empty();
            if !id.is_empty() && self.archived_ids.contains(&id) {
                row.set("fullArchivedAt", js::Val::str(stamp));
            }
        }
    }

    /// 给历史行补 `record_id`，并按 id 去重（保留最早一行）。
    ///
    /// 去重后必须重排 `end_offset`——它是累计字节偏移，直接 DELETE 会留下
    /// 空洞，`size` 和 `read_from` 都会对不上。所以整表重建一次。统计文件也
    /// 一并作废：它是按旧行数攒的，重建后由 `ensure_full_archive` 从累计量
    /// 重新算。
    async fn repair_archive_ids(pool: &PgPool, character_id: &str) -> Result<(), sqlx_core::Error> {
        let pending: i64 = query_scalar::<Postgres, i64>(
            "SELECT COUNT(*)::bigint FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2 AND record_id IS NULL",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_one(pool)
        .await?;
        if pending == 0 {
            return Ok(());
        }

        let rows: Vec<(String, String)> = query_as::<Postgres, (String, String)>(
            "SELECT COALESCE(record_id, ''), line FROM surf_memory_archive
              WHERE character_id = $1 AND file = $2 ORDER BY seq",
        )
        .bind(character_id)
        .bind(FILE_FULL_JSONL)
        .fetch_all(pool)
        .await?;

        let mut seen: HashSet<String> = HashSet::new();
        let mut kept: Vec<ArchivedLine> = Vec::with_capacity(rows.len());
        let mut ends: Vec<i64> = Vec::with_capacity(rows.len());
        let mut offset = 0i64;
        for (stored_id, line) in rows {
            let (chars, section, parsed_id) = archived_metadata(&line);
            let record_id = if stored_id.is_empty() {
                parsed_id
            } else {
                stored_id
            };
            if !record_id.is_empty() && !seen.insert(record_id.clone()) {
                continue;
            }
            offset += line.len() as i64 + 1;
            ends.push(offset);
            kept.push(ArchivedLine {
                line,
                chars,
                section,
                record_id,
            });
        }

        let mut tx = pool.begin().await?;
        query("DELETE FROM surf_memory_archive WHERE character_id = $1 AND file = $2")
            .bind(character_id)
            .bind(FILE_FULL_JSONL)
            .execute(&mut *tx)
            .await?;
        for (index, chunk) in kept.chunks(MIGRATION_BATCH).enumerate() {
            let start = index * MIGRATION_BATCH;
            insert_archive_rows(
                &mut tx,
                character_id,
                FILE_FULL_JSONL,
                start as i64,
                chunk,
                &ends[start..start + chunk.len()],
            )
            .await?;
        }
        query("DELETE FROM surf_memory_files WHERE character_id = $1 AND file = $2")
            .bind(character_id)
            .bind(FILE_FULL_STATS)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 已进过档的记录 id（折叠与补齐都用它判断）。
    pub fn archived_ids(&self) -> &HashSet<String> {
        &self.archived_ids
    }

    /// Files changed since the last flush.
    pub fn dirty_files(&self) -> impl Iterator<Item = &str> {
        self.dirty.iter().map(String::as_str)
    }

    fn mark_dirty(&mut self, file: &str) {
        if !is_inbox(file)
            && let Revision::Live(token) = &mut self.revision
        {
            // 有正在计算的副本时分离基线，即使本次改动随后已落库也不能接受旧结果。
            Arc::make_mut(token);
        }
        self.dirty.insert(file.to_string());
    }

    /// 锁外只做同步计算。未落库的文件和归档行仍由原存储负责，不能复制后重复提交。
    pub(super) fn maintenance_snapshot(&self) -> Option<Self> {
        let Revision::Live(token) = &self.revision else {
            return None;
        };
        if !self.dirty.is_empty() || !self.archive.pending.is_empty() || self.archive.cleared {
            return None;
        }
        Some(Self {
            pool: self.pool.clone(),
            character_id: self.character_id.clone(),
            revision: Revision::Maintenance(Arc::clone(token)),
            cache: self.cache.clone(),
            dirty: BTreeSet::new(),
            archive: self.archive.clone(),
            archived_ids: self.archived_ids.clone(),
        })
    }

    /// 回到会话锁内、工作副本 flush 之前检查。副本只允许读取 inbox。
    pub(super) fn accepts_maintenance(&self, snapshot: &Self) -> bool {
        matches!((&self.revision, &snapshot.revision),
            (Revision::Live(current), Revision::Maintenance(base)) if Arc::ptr_eq(current, base))
            && !snapshot.dirty.iter().any(|file| is_inbox(file))
    }

    /// 验证、flush 和采用必须在同一次持锁期间完成。保留活存储的 inbox 及其脏标记。
    pub(super) fn adopt_maintenance(&mut self, mut snapshot: Self) {
        debug_assert!(self.accepts_maintenance(&snapshot) && snapshot.dirty.is_empty());
        for file in [FILE_INBOX, &format!("{FILE_INBOX}.1")] {
            match self.cache.text(file) {
                Some(text) => snapshot.cache.write(file, text),
                None => snapshot.cache.remove(file),
            }
        }
        self.cache = snapshot.cache;
        self.archive = snapshot.archive;
        self.archived_ids = snapshot.archived_ids;
        self.revision = Revision::Live(Arc::new(()));
    }

    /// Persist every changed file (upsert) or removed file (delete) atomically.
    ///
    /// 归档只写新增的行；小文件照旧整份 upsert。
    pub async fn flush(&mut self) -> Result<(), sqlx_core::Error> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        if self.dirty.contains(FILE_FULL_JSONL) {
            if self.archive.cleared {
                query("DELETE FROM surf_memory_archive WHERE character_id = $1 AND file = $2")
                    .bind(&self.character_id)
                    .bind(FILE_FULL_JSONL)
                    .execute(&mut *tx)
                    .await?;
            }
            if !self.archive.pending.is_empty() {
                let base_seq = self.archive.flushed_records as i64;
                let mut ends: Vec<i64> = Vec::with_capacity(self.archive.pending.len());
                let mut offset = self.archive.flushed_bytes as i64;
                for line in &self.archive.pending {
                    offset += line.line.len() as i64 + 1;
                    ends.push(offset);
                }
                insert_archive_rows(
                    &mut tx,
                    &self.character_id,
                    FILE_FULL_JSONL,
                    base_seq,
                    &self.archive.pending,
                    &ends,
                )
                .await?;
            }
            // 存在标记：空档案也要在重启后还叫「存在」；`remove` 之后则连标记一起删，
            // 否则下次 `load` 会把它读回成「存在」。
            if self.archive.present {
                query(
                    "INSERT INTO surf_memory_files (character_id, file, content)
                     VALUES ($1, $2, '')
                     ON CONFLICT (character_id, file)
                     DO UPDATE SET content = '', updated_at = NOW()",
                )
                .bind(&self.character_id)
                .bind(FILE_FULL_JSONL)
                .execute(&mut *tx)
                .await?;
            } else {
                query("DELETE FROM surf_memory_files WHERE character_id = $1 AND file = $2")
                    .bind(&self.character_id)
                    .bind(FILE_FULL_JSONL)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        for file in &self.dirty {
            if file == FILE_FULL_JSONL {
                continue;
            }
            match self.cache.text(file) {
                Some(content) => {
                    query(
                        "INSERT INTO surf_memory_files (character_id, file, content)
                         VALUES ($1, $2, $3)
                         ON CONFLICT (character_id, file)
                         DO UPDATE SET content = EXCLUDED.content, updated_at = NOW()",
                    )
                    .bind(&self.character_id)
                    .bind(file)
                    .bind(content)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    query("DELETE FROM surf_memory_files WHERE character_id = $1 AND file = $2")
                        .bind(&self.character_id)
                        .bind(file)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await?;
        self.mark_flushed();
        Ok(())
    }

    fn mark_flushed(&mut self) {
        self.archive.flushed_bytes = self.archive.totals.bytes;
        self.archive.flushed_records = self.archive.totals.records;
        self.archive.pending.clear();
        self.archive.cleared = false;
        self.dirty.clear();
    }

    /// 把缓存裁到窗口大小：只从行边界切，保证缓存始终是完整行的后缀。
    fn trim_window(&mut self) {
        let Some(text) = self.cache.text(FILE_FULL_JSONL).map(str::to_owned) else {
            return;
        };
        let Some(cut) = window_cut(&text, ARCHIVE_WINDOW_BYTES) else {
            return;
        };
        self.archive.tail_start += cut as u64;
        self.cache.write(FILE_FULL_JSONL, &text[cut..]);
    }
}

/// 把缓存裁到 `window` 字节时应该从哪个字节切起。
///
/// 切点必须落在换行之后，否则缓存的第一行是半截——`read_from` 会把它当成
/// 一条记录读出去。返回 `None` 表示还没到两倍窗口，不用裁。
fn window_cut(text: &str, window: u64) -> Option<usize> {
    let len = text.len() as u64;
    if len <= window * 2 {
        return None;
    }
    let excess = (len - window) as usize;
    text.as_bytes()[excess..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|i| excess + i + 1)
}

/// 一批归档行写进 `surf_memory_archive`。
///
/// `base_seq` 是**已经落库**的行数：本批的 `seq` 从 `base_seq + 1` 起。
/// `ends` 与 `lines` 等长，是该行结束时的累计字节偏移。
async fn insert_archive_rows(
    tx: &mut sqlx_core::transaction::Transaction<'_, Postgres>,
    character_id: &str,
    file: &str,
    base_seq: i64,
    lines: &[ArchivedLine],
    ends: &[i64],
) -> Result<(), sqlx_core::Error> {
    if lines.is_empty() {
        return Ok(());
    }
    let seqs: Vec<i64> = (0..lines.len() as i64).map(|i| base_seq + i + 1).collect();
    let chars: Vec<i32> = lines
        .iter()
        .map(|l| i32::try_from(l.chars).unwrap_or(i32::MAX))
        .collect();
    let sections: Vec<&str> = lines.iter().map(|l| l.section.as_str()).collect();
    let texts: Vec<&str> = lines.iter().map(|l| l.line.as_str()).collect();
    let record_ids: Vec<&str> = lines.iter().map(|l| l.record_id.as_str()).collect();

    query(
        "INSERT INTO surf_memory_archive
             (character_id, file, seq, end_offset, chars, section, line, record_id)
         SELECT $1, $2, t.seq, t.end_offset, t.chars, t.section, t.line, t.record_id
           FROM UNNEST($3::bigint[], $4::bigint[], $5::int[], $6::text[], $7::text[], $8::text[])
                AS t(seq, end_offset, chars, section, line, record_id)",
    )
    .bind(character_id)
    .bind(file)
    .bind(&seqs)
    .bind(ends)
    .bind(&chars)
    .bind(&sections)
    .bind(&texts)
    .bind(&record_ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 从一条归档行反解派生存量（`chars` = `text` 的 UTF-16 长度，`section` =
/// `fullSectionOf`）。解析失败时按 `other` / 0 处理：迁移不能让一行坏数据
/// 挡住整份档案。
fn archived_metadata(line: &str) -> (u64, ArchiveSection, String) {
    let Ok(record) = serde_json::from_str::<js::Val>(line) else {
        return (0, ArchiveSection::Other, String::new());
    };
    let chars = js::len16(&record.get("text").or(&js::Val::str("")).to_js_string()) as u64;
    let section = crate::memory_card::full_section_of(&record)
        .parse()
        .unwrap_or_default();
    (chars, section, record.get("id").to_string_or_empty())
}

/// 把一段 JSONL 文本拆成归档行（`append` 的兼容路径用）。
fn parse_archived_text(text: &str) -> Vec<ArchivedLine> {
    text.split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (chars, section, record_id) = archived_metadata(line);
            ArchivedLine {
                line: line.to_string(),
                chars,
                section,
                record_id,
            }
        })
        .collect()
}

impl MemoryCardStore for PgMemoryCardStore {
    fn read(&self, file: &str) -> Option<String> {
        if file == FILE_FULL_JSONL {
            // 窗口之外的那部分不在内存里；返回值必须是整份，否则宁可不给。
            if self.archive.tail_start > 0 {
                return None;
            }
            return self.cache.read(file);
        }
        self.cache.read(file)
    }

    fn write(&mut self, file: &str, text: &str) {
        if file == FILE_FULL_JSONL {
            self.archive.cleared = true;
            self.archive.reset();
            self.archive.present = true;
            self.cache.write(file, "");
            self.mark_dirty(file);
            if !text.is_empty() {
                let lines = parse_archived_text(text);
                self.append_archive(file, &lines);
            }
            return;
        }
        self.cache.write(file, text);
        self.mark_dirty(file);
    }

    fn append(&mut self, file: &str, text: &str) {
        if file == FILE_FULL_JSONL {
            let lines = parse_archived_text(text);
            self.append_archive(file, &lines);
            return;
        }
        self.cache.append(file, text);
        self.mark_dirty(file);
    }

    fn append_archive(&mut self, file: &str, lines: &[ArchivedLine]) {
        if file != FILE_FULL_JSONL {
            let mut text = String::new();
            for line in lines {
                text.push_str(&line.line);
                text.push('\n');
            }
            self.append(file, &text);
            return;
        }
        if lines.is_empty() {
            return;
        }
        let mut text = String::new();
        for line in lines {
            // 同一进程里也可能再折叠一次（`insert_memory_record` 会走 reload），
            // 集合不跟着更新就会把刚归档的记录再写一遍。
            if !line.record_id.is_empty() {
                self.archived_ids.insert(line.record_id.clone());
            }
            self.archive.totals.records += 1;
            self.archive.totals.bytes += line.line.len() as u64 + 1;
            self.archive.totals.chars += line.chars;
            self.archive.totals.counts[line.section.index()] += 1;
            text.push_str(&line.line);
            text.push('\n');
        }
        self.cache.append(file, &text);
        self.archive.pending.extend(lines.iter().cloned());
        self.archive.present = true;
        self.trim_window();
        self.mark_dirty(file);
    }

    fn archive_totals(&self, file: &str) -> Option<ArchiveTotals> {
        if file == FILE_FULL_JSONL && self.archive.present {
            return Some(self.archive.totals);
        }
        None
    }

    fn exists(&self, file: &str) -> bool {
        if file == FILE_FULL_JSONL {
            return self.archive.present;
        }
        self.cache.exists(file)
    }

    fn size(&self, file: &str) -> Option<u64> {
        if file == FILE_FULL_JSONL {
            return self.archive.present.then_some(self.archive.totals.bytes);
        }
        self.cache.size(file)
    }

    fn remove(&mut self, file: &str) {
        if file == FILE_FULL_JSONL {
            self.archive.reset();
            self.archive.cleared = true;
            self.archive.present = false;
            self.cache.remove(file);
            self.mark_dirty(file);
            return;
        }
        self.cache.remove(file);
        self.mark_dirty(file);
    }

    fn rename(&mut self, from: &str, to: &str) {
        // 归档的文件名由引擎固定（`memory-card-full.jsonl`），只有 legacy 的
        // `memory-card-full.json` 与 inbox 会被 rename，这里不特殊处理它。
        if self.cache.exists(from) {
            self.cache.rename(from, to);
            self.mark_dirty(from);
            self.mark_dirty(to);
        }
    }

    fn read_from(&self, file: &str, start: u64) -> Option<String> {
        if file == FILE_FULL_JSONL {
            if !self.archive.present {
                return None;
            }
            let total = self.archive.totals.bytes;
            if start >= total {
                return Some(String::new());
            }
            // 起点落在窗口之前时，从窗口起点开始给：调用方都是「从尾部往前取」，
            // 多给一段不会丢记录（首行残缺会被 JSON 解析挡掉）。
            let from = start.max(self.archive.tail_start);
            return self.cache.read_from(file, from - self.archive.tail_start);
        }
        self.cache.read_from(file, start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只做同步语义的单测：`connect_lazy` 不建连接，`flush` 一律不调用。
    fn store() -> PgMemoryCardStore {
        let pool = sqlx_postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/never-connected")
            .expect("lazy pool");
        PgMemoryCardStore {
            pool,
            character_id: "xiaojingyu".to_string(),
            revision: Revision::Live(Arc::new(())),
            cache: InMemoryMemoryCardStore::new(),
            dirty: BTreeSet::new(),
            archive: ArchiveState::default(),
            archived_ids: HashSet::new(),
        }
    }

    fn line(id: &str, text: &str, section: ArchiveSection) -> ArchivedLine {
        ArchivedLine {
            line: format!("{{\"id\":\"{id}\",\"text\":\"{text}\"}}"),
            chars: js::len16(text) as u64,
            section,
            record_id: id.to_string(),
        }
    }

    #[tokio::test]
    async fn maintenance_rejects_dirty_foreign_and_superseded_work() {
        let mut live = store();
        let mut work = live.maintenance_snapshot().unwrap();
        assert!(!store().accepts_maintenance(&work), "同一角色的另一份会话");
        assert!(work.maintenance_snapshot().is_none());
        work.write(FILE_FULL_STATS, "updated");
        assert!(live.accepts_maintenance(&work));
        live.write(FILE_FULL_STATS, "reloaded");
        assert!(live.maintenance_snapshot().is_none());
        live.mark_flushed();
        assert!(!live.accepts_maintenance(&work), "落库不能复活过期快照");

        let mut work = live.maintenance_snapshot().unwrap();
        work.append(FILE_INBOX, "stale");
        assert!(!live.accepts_maintenance(&work), "禁止旧副本写入收件箱");
        live.archive
            .pending
            .push(line("a", "待写", ArchiveSection::Qq));
        assert!(live.maintenance_snapshot().is_none());
    }

    #[tokio::test]
    async fn adoption_preserves_rotated_inbox_and_pending_writes() {
        let mut live = store();
        let previous = format!("{FILE_INBOX}.1");
        live.write(&previous, "old");
        live.write(FILE_INBOX, "before");
        live.mark_flushed();
        let sibling = live.maintenance_snapshot().unwrap();
        let mut work = live.maintenance_snapshot().unwrap();
        work.write(FILE_FULL_STATS, "computed");
        work.append_archive(FILE_FULL_JSONL, &[line("a", "归档", ArchiveSection::Qq)]);

        live.append(FILE_INBOX, "+during");
        live.remove(&previous);
        live.rename(FILE_INBOX, &previous);
        live.append(FILE_INBOX, "after");
        assert!(live.accepts_maintenance(&work));
        work.mark_flushed();
        live.adopt_maintenance(work);
        assert_eq!(live.read(&previous).as_deref(), Some("before+during"));
        assert_eq!(live.read(FILE_INBOX).as_deref(), Some("after"));
        assert_eq!(live.dirty, BTreeSet::from([FILE_INBOX.into(), previous]));
        assert_eq!(live.read(FILE_FULL_STATS).as_deref(), Some("computed"));
        assert!(live.archived_ids().contains("a"));
        assert_eq!(live.archive.flushed_records, 1);
        live.mark_flushed();
        assert!(!live.accepts_maintenance(&sibling));

        let work = live.maintenance_snapshot().unwrap();
        live.remove(FILE_INBOX);
        live.mark_flushed();
        live.adopt_maintenance(work);
        assert!(!live.exists(FILE_INBOX), "不能复活已删除的收件箱");
        assert!(live.dirty.is_empty());
    }

    #[tokio::test]
    async fn append_tracks_size_and_totals_without_reading_the_file_back() {
        let mut store = store();
        store.write(FILE_FULL_JSONL, "");
        assert!(store.exists(FILE_FULL_JSONL));
        assert_eq!(store.size(FILE_FULL_JSONL), Some(0));

        let a = line("m1", "小鲸鱼", ArchiveSection::Qq);
        let b = line("m2", "owner", ArchiveSection::Owner);
        let expected = format!("{}\n{}\n", a.line, b.line);
        store.append_archive(FILE_FULL_JSONL, &[a, b]);

        assert_eq!(store.size(FILE_FULL_JSONL), Some(expected.len() as u64));
        assert_eq!(
            store.read(FILE_FULL_JSONL).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            store.read_from(FILE_FULL_JSONL, 0).as_deref(),
            Some(expected.as_str())
        );

        let totals = store.archive_totals(FILE_FULL_JSONL).expect("totals");
        assert_eq!(totals.records, 2);
        assert_eq!(totals.bytes, expected.len() as u64);
        assert_eq!(totals.chars, 3 + 5);
        assert_eq!(totals.counts[ArchiveSection::Qq.index()], 1);
        assert_eq!(totals.counts[ArchiveSection::Owner.index()], 1);
    }

    #[tokio::test]
    async fn read_refuses_a_windowed_archive_but_read_from_still_serves_the_tail() {
        let mut store = store();
        store.write(FILE_FULL_JSONL, "");
        let a = line("m1", "aaaa", ArchiveSection::Qq);
        let b = line("m2", "bbbb", ArchiveSection::Qq);
        store.append_archive(FILE_FULL_JSONL, &[a, b]);
        let total = store.size(FILE_FULL_JSONL).expect("size");

        // 模拟裁剪：缓存只剩最后一行，tail_start 指向它的起点。
        let last_len = line("m2", "bbbb", ArchiveSection::Qq).line.len() as u64 + 1;
        store.cache.write(
            FILE_FULL_JSONL,
            &format!("{}\n", line("m2", "bbbb", ArchiveSection::Qq).line),
        );
        store.archive.tail_start = total - last_len;

        assert_eq!(store.read(FILE_FULL_JSONL), None, "全量已不在内存里");
        // 落在窗口之前的起点，从窗口起点开始给（多给不丢记录）。
        let tail = store.read_from(FILE_FULL_JSONL, 0).expect("tail");
        assert_eq!(
            tail,
            format!("{}\n", line("m2", "bbbb", ArchiveSection::Qq).line)
        );
        assert_eq!(store.read_from(FILE_FULL_JSONL, total).as_deref(), Some(""));
    }

    #[test]
    fn window_cut_lands_on_a_line_start() {
        let text = "aaaa\nbbbb\ncccc\n";
        // len=15, window=6 ⇒ 从 9 起找换行，切在 10（"cccc\n" 的起点）。
        assert_eq!(window_cut(text, 6), Some(10));
        assert_eq!(&text[10..], "cccc\n");
    }

    #[test]
    fn window_cut_keeps_everything_below_two_windows() {
        assert_eq!(window_cut("aaaa\n", 6), None);
        assert_eq!(window_cut("", 6), None);
    }

    #[tokio::test]
    async fn append_archive_republishes_blank_free_lines() {
        let mut store = store();
        let a = line("m1", "x", ArchiveSection::Qq);
        store.append_archive(FILE_FULL_JSONL, &[a]);
        assert_eq!(
            store.read(FILE_FULL_JSONL).as_deref(),
            Some("{\"id\":\"m1\",\"text\":\"x\"}\n")
        );
        assert!(store.dirty_files().any(|f| f == FILE_FULL_JSONL));
    }

    #[test]
    fn metadata_reads_utf16_length_and_section() {
        // 4 字节 emoji 在 JS 里是 2 个 UTF-16 单元，不是 1 个字符。
        let (chars, section, id) =
            archived_metadata("{\"id\":\"m1\",\"text\":\"🤣\",\"platform\":\"qq\"}");
        assert_eq!(chars, 2);
        assert_eq!(section, ArchiveSection::Qq);
        assert_eq!(id, "m1");

        // tags 里的 owner 优先于 platform。
        let (_, section, _) =
            archived_metadata("{\"text\":\"x\",\"platform\":\"qq\",\"tags\":[\"owner\"]}");
        assert_eq!(section, ArchiveSection::Owner);

        // 坏行不能让整份档案卡住。
        assert_eq!(
            archived_metadata("not json"),
            (0, ArchiveSection::Other, String::new())
        );
    }

    #[tokio::test]
    async fn stamp_archived_marks_only_records_the_archive_knows() {
        let mut store = store();
        store.archived_ids.insert("m1".to_string());
        let mut rows = vec![
            js::Val::obj().with("id", "m1"),
            js::Val::obj().with("id", "m2"),
            js::Val::obj().with("id", ""),
        ];
        store.stamp_archived(&mut rows, "2026-11-05T00:00:00.000Z");
        assert_eq!(
            rows[0].get("fullArchivedAt").to_js_string(),
            "2026-11-05T00:00:00.000Z"
        );
        assert!(!rows[1].get("fullArchivedAt").truthy());
        assert!(!rows[2].get("fullArchivedAt").truthy());
    }

    #[test]
    fn parse_archived_text_skips_blank_lines() {
        let parsed = parse_archived_text("{\"text\":\"a\"}\n\n{\"text\":\"b\"}\n");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].line, "{\"text\":\"a\"}");
        assert_eq!(parsed[1].line, "{\"text\":\"b\"}");
    }

    #[tokio::test]
    async fn write_resets_totals_and_marks_the_rows_for_deletion() {
        let mut store = store();
        store.write(FILE_FULL_JSONL, "");
        let one = line("m1", "x", ArchiveSection::Qq);
        let expected = one.line.len() as u64 + 1;
        store.append_archive(FILE_FULL_JSONL, &[one]);
        assert_eq!(store.size(FILE_FULL_JSONL), Some(expected));

        store.write(FILE_FULL_JSONL, "");
        assert_eq!(store.size(FILE_FULL_JSONL), Some(0));
        assert!(store.archive.cleared);
        assert_eq!(
            store.archive_totals(FILE_FULL_JSONL).map(|t| t.records),
            Some(0)
        );
    }
}
