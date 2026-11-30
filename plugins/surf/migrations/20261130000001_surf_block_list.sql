-- 访问名单从白名单改为黑名单（2026-11-30）。
--
-- 旧语义：`surf_access_list` 里列出的群/好友**才能**跟机器人说话；空名单 =
-- 谁都进不来。新语义：`surf_block_list` 里列出的群/好友**不能**说话；空名单 =
-- 所有人都能说话。两者语义相反，绝不能在原表上翻转——回滚到旧二进制时，一张
-- 被当作白名单读的黑名单会让"只有被拉黑的人能说话"，那是最坏的一种错。
--
-- 因此新开一张表，旧表**只退役、不删除、不清空**：
--   * 新代码不再读 `surf_access_list`，它里面的行不产生任何行为；
--   * 保留原行是为了回滚时旧二进制仍能按白名单工作（回滚后仍然只有原来那些人）。
--   * 表上留一句注释，避免后来的人把它当活表继续往里写。
CREATE TABLE surf_block_list (
    kind TEXT NOT NULL CHECK (kind IN ('friend', 'group')),
    target_id BIGINT NOT NULL CHECK (target_id > 0),
    -- 为什么拉黑。空串表示"没写原因"，后台面板会显示成"未填写"。
    note TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (kind, target_id)
);

COMMENT ON TABLE surf_access_list IS
    '已退役（2026-11-30）：白名单时代留下的行，运行时不再读取，仅作回滚依据；'
    '现在决定谁能说话的是 surf_block_list（黑名单，空=全部放行）。';
