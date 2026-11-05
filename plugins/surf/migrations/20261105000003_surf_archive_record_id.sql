-- SPDX-License-Identifier: GPL-3.0-only
-- surf: 归档行带上记录 id。
--
-- 为什么需要它：`fullArchivedAt` 只写在内存卡里，而卡片会被上限截断、每次
-- 启动又从 `surf_memory_records` 重新折一遍（那份记录没有这个标记）。于是
-- 每一轮重启都把整张卡当成「未归档」重新写进档案——线上 121,276 行里只有
-- 4,610 个不同 id。折叠前用这份 id 集合给记录打标，才不会重复归档。
--
-- 列先允许 NULL：历史行由 `PgMemoryCardStore` 启动时的修复步骤回填并按 id
-- 去重（重排 `end_offset`，所以只能整表重建，不能就地 DELETE）。

ALTER TABLE surf_memory_archive ADD COLUMN record_id TEXT;

CREATE INDEX surf_memory_archive_record_idx
    ON surf_memory_archive (character_id, file, record_id)
    WHERE record_id IS NOT NULL;
