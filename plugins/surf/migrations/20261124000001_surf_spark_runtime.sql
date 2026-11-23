-- 抖音续火花的运行状态：单行表。
--
-- 为什么落库：`sent_date` / `last_result` 只放进程内的话，重启之后芸汐会
-- 说「今天还没发」，虽然 sidecar 的 sent.json 会拦住重复发送，但她自己
-- 的记忆是错的。这张表只有一个事实来源（id = 1），没有按会话分片的概念。
CREATE TABLE surf_spark_runtime (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    sent_date TEXT NOT NULL DEFAULT '',
    retry_at DOUBLE PRECISION NOT NULL DEFAULT 0,
    running BOOLEAN NOT NULL DEFAULT FALSE,
    login_offered_at DOUBLE PRECISION NOT NULL DEFAULT 0,
    login_polling BOOLEAN NOT NULL DEFAULT FALSE,
    last_result_at DOUBLE PRECISION,
    last_result_at_text TEXT,
    last_result_ok BOOLEAN,
    last_result_summary TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
