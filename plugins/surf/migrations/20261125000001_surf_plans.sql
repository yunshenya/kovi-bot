-- 她自己的一份安排（`plans` 工具 / `surf_plans`）。
--
-- 一张表回答三个问题：她打算在什么时候做什么、怎么算做完、做完没有。
-- 早安 / 续火花这类固定的每日动作仍由 `surf_task_overrides` 与各自的计划器负责；
-- 这张表承接的是「额外冒出来的一件事」，两者共用 `background_once` 的 60s tick。
--
-- 为什么要 verify：长任务最常见的失败形态是「活没干完就说做完了」。`task` 必须
-- 带一条真能跑起来的验证命令；跑不过就按没做完重试，连续 `MAX_ATTEMPTS` 次进
-- `blocked`，等她下一次面对主人时提一句。
CREATE TABLE surf_plans (
    id TEXT PRIMARY KEY,
    -- 在哪个会话说/做、向谁交代；task 固定是主人私聊（工坊工具只在那里）。
    key TEXT NOT NULL CHECK (key ~ '^(group|private):[0-9]+$'),
    -- self（她自己排的）| owner（主人安排）| system（宿主补的）
    source TEXT NOT NULL DEFAULT 'self',
    -- task：到点叫醒她去做，必须带 verify；预留 watch/routine 给后续迁移。
    kind TEXT NOT NULL DEFAULT 'task',
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    done_when TEXT NOT NULL DEFAULT '',
    -- 可执行判据：一条命令，退出码 0 才算做完。空串只允许出现在没有终态判据的 kind 上。
    verify TEXT NOT NULL DEFAULT '',
    due_at TIMESTAMPTZ NOT NULL,
    repeat_kind TEXT NOT NULL DEFAULT 'none',
    repeat_hhmm TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'planned',
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT NOT NULL DEFAULT '',
    last_result TEXT NOT NULL DEFAULT '',
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    started_at TIMESTAMPTZ,
    finished_at TIMESTAMPTZ
);

CREATE INDEX surf_plans_due ON surf_plans (status, due_at);
