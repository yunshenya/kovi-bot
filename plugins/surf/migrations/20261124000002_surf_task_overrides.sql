-- 定时任务的运行时覆盖：早安与抖音续火花各一行。
--
-- 为什么不写配置：`current/` 是只读发布目录，长期改动只能落在
-- `runtime/bot.conf.override.toml`——那是一份全量文件、由人维护、带注释，
-- 让聊天里的工具去改写它，要么丢注释、要么每次都要备份+重校验。这张表只存
-- 「她在聊天里改了什么」，读取时与配置合并：
--   daily_hhmm  非空 = 每日时刻覆盖；空 = 沿用配置/默认。
--   next_at     > 0 = 一次性时刻（毫秒）；只覆盖它自己那一天。
--   targets     NULL = 不覆盖自动发送名单；数组 = 覆盖（`[]` 表示明确不发）。
CREATE TABLE surf_task_overrides (
    task TEXT PRIMARY KEY,
    daily_hhmm TEXT NOT NULL DEFAULT '',
    next_at DOUBLE PRECISION NOT NULL DEFAULT 0,
    targets JSONB,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
