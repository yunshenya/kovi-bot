-- 定时任务的「今天跳过」与「暂停 N 天」。
--
-- 为什么落表而不是只在进程内：跳过/暂停是主人的明确指令，重启后必须还算数；
-- 而它们又都是**会自己过期**的临时状态，所以带一个日期/时刻，读的时候顺便清掉：
--   skip_date      本地日期（`YYYY-MM-DD`）；空串表示没有。
--   paused_until   暂停到这个时刻（毫秒）；0 表示没有。到点自动恢复，不需要
--                  任何定时器去“解除暂停”。
ALTER TABLE surf_task_overrides
    ADD COLUMN skip_date TEXT NOT NULL DEFAULT '',
    ADD COLUMN paused_until DOUBLE PRECISION NOT NULL DEFAULT 0;
