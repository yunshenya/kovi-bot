-- SPDX-License-Identifier: GPL-3.0-only
-- surf: append-only archive rows for `memory-card-full.jsonl`.
--
-- 为什么单独一张表：这份文件是 append-only 的全量档案，2.5 天就到 100 MB。
-- 原先它整份存在 `surf_memory_files.content` 一列里，任何一次 append 都要把
-- 整列重写一遍（线上实测 1.6 s/次，且随体积线性变差，一天涨 ~27 MB）。
-- 改成一行一条记录之后，append 只写新行；`size`/`read_from` 用累计字节
-- 偏移（`end_offset`）切片，缓存只留尾部窗口。
--
-- `chars` 是记录 `text` 的 UTF-16 长度（JS 的 `.length`），`section` 是
-- `fullSectionOf` 的分类结果——两者都在写入时算好，这样统计重建（stats 文件
-- 丢失时的兜底）不用再扫全文。

CREATE TABLE surf_memory_archive (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    file TEXT NOT NULL CHECK (btrim(file) <> ''),
    seq BIGINT NOT NULL CHECK (seq > 0),
    -- 该行结束时的累计字节数（含行尾换行）；窗口切片与 size 都靠它。
    end_offset BIGINT NOT NULL CHECK (end_offset >= 0),
    chars INTEGER NOT NULL CHECK (chars >= 0),
    section TEXT NOT NULL CHECK (section IN ('owner', 'bili', 'qq', 'pet', 'other')),
    line TEXT NOT NULL,
    PRIMARY KEY (character_id, file, seq)
);

-- 尾部窗口：WHERE character_id = $1 AND file = $2 AND end_offset > $3 ORDER BY seq
CREATE INDEX surf_memory_archive_window_idx
    ON surf_memory_archive (character_id, file, end_offset);

-- 启动时的一次性汇总（count / max(end_offset) / sum(chars) / 分段计数）。
CREATE INDEX surf_memory_archive_totals_idx
    ON surf_memory_archive (character_id, file)
    INCLUDE (end_offset, chars, section);
