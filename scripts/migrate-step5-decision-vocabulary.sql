-- 第五步：落盘词汇归一化（台账 §13.2 第九步）
--
-- 背景：`DecisionActionKind` 的线上取值从 `send_message` / `reach_out` / `use_tool`
-- 改成 `speak` / `act`。运行时曾用 serde 别名读兼容旧值，所以**读**曾经不需要这一步；
-- 但**写**不兼容：执行态快照的乐观写是同版本要求
-- `snapshot = EXCLUDED.snapshot`（jsonb 值相等），而新二进制把同一条记录重新编码成
-- 新词汇，于是同版本幂等重存会永远判成冲突
-- （`executive state version conflicts with the stored version`，每秒重试）。
-- 所以这一份**是必需的**，不是可选的整理。
--
-- 只动两个地方：
--   yunxi_executive_snapshots.snapshot   嵌套的 selected_action（实测 7 处）
--   yunxi_decision_records.record        顶层的 selected_action（实测 780 行）
-- 投递账本**不动**：它的 action_kind 是持久化指纹的哈希输入（见台账 §5.1）。
--
-- 这一步也是**删掉别名与历史变体的前提**（台账 §15）：数据归一化之后，Core 侧不再
-- 保留任何读兼容——旧拼写读不出来是故意的，它意味着"库里还有没归一化的值"。
--
-- 不重写历史：这里改的是**编码**，解码后的值不变（老值与新值读回来是同一个变体）。
-- 本脚本运行时会建两份备份表；**生产库上的那两份已按明确授权删除**（删前做过等价比对：
-- 迁移时已存在的行线上与备份只差词汇替换，其余差异都是迁移后真实流量新增的）。
-- 因此回滚**不依赖备份表**，见文件末尾的反向替换路径。
--
-- **替换写法保持原样**（形状锚定的文本替换）——它就是 2026-09-16 在生产上实际跑过的那份，
-- 把一份已经执行完的迁移改写成另一种没在同样的数据上验证过的形式，风险大于收益。
-- 事后加强的是**断言**（见第 4 步的两层）：路径层断言让"改的确实是那个字段"这件事可查。
-- 下次写迁移时按台账 §11.2 办：能按路径锚定就按路径锚定。
--
-- 用法：psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -1 -f migrate-step5-decision-vocabulary.sql

BEGIN;

-- 1) 备份（幂等：已存在就不重建）
CREATE TABLE IF NOT EXISTS yunxi_executive_snapshots_backup_step5 AS
    TABLE yunxi_executive_snapshots;
CREATE TABLE IF NOT EXISTS yunxi_decision_records_backup_step5 AS
    TABLE yunxi_decision_records;

-- 2) 执行态快照：只替换 `"key": "old"` 这个完整形状，绝不按裸词替换
UPDATE yunxi_executive_snapshots
SET snapshot = replace(
        replace(
            replace(
                snapshot::text,
                '"selected_action": "send_message"',
                '"selected_action": "speak"'
            ),
            '"selected_action": "reach_out"',
            '"selected_action": "speak"'
        ),
        '"selected_action": "use_tool"',
        '"selected_action": "act"'
    )::jsonb
WHERE snapshot::text ~ '"selected_action": "(send_message|reach_out|use_tool)"';

-- 3) 决策记录：同上（顶层字段）
UPDATE yunxi_decision_records
SET record = replace(
        replace(
            replace(
                record::text,
                '"selected_action": "send_message"',
                '"selected_action": "speak"'
            ),
            '"selected_action": "reach_out"',
            '"selected_action": "speak"'
        ),
        '"selected_action": "use_tool"',
        '"selected_action": "act"'
    )::jsonb
WHERE record::text ~ '"selected_action": "(send_message|reach_out|use_tool)"';

-- 4) 断言：两处都不该再有任何旧值（事务内失败即整体回滚）
--
-- 分**两层**，缺一层就查不出对应的问题：
--   (a) 全局层：整个文档里不再出现旧值——挡住"漏掉了某个位置"；
--   (b) 路径层：**目标路径**上不再出现旧值——这一层才让本脚本的"按形状文本替换"可审计。
--       文本替换只锚定 `"selected_action": "旧值"` 这个**形状**，不认路径；所以它可能
--       改写文档里**别的**同名键（本仓审计时在夹具上复现过：`active_plan.selected_action`
--       会被一起改掉）。只有 (b) 能证明"我改的确实是那一个字段"，而 (a) 对过度改写是瞎的。
DO $$
DECLARE
    remaining_snapshots INTEGER;
    remaining_records INTEGER;
    path_snapshots INTEGER;
    path_records INTEGER;
BEGIN
    SELECT count(*) INTO remaining_snapshots
    FROM yunxi_executive_snapshots
    WHERE snapshot::text ~ '"selected_action": "(send_message|reach_out|use_tool)"';
    SELECT count(*) INTO remaining_records
    FROM yunxi_decision_records
    WHERE record::text ~ '"selected_action": "(send_message|reach_out|use_tool)"';
    IF remaining_snapshots <> 0 OR remaining_records <> 0 THEN
        RAISE EXCEPTION 'step5 归一化不完整: snapshots=% records=%',
            remaining_snapshots, remaining_records;
    END IF;

    -- 路径层：只认真正属于 `DecisionRecordSnapshot` 的那个键。
    SELECT count(*) INTO path_snapshots
    FROM yunxi_executive_snapshots
    WHERE jsonb_path_exists(snapshot,
        'strict $.recent_decisions[*].selected_action
           ? (@ == "send_message" || @ == "reach_out" || @ == "use_tool")'::jsonpath);
    SELECT count(*) INTO path_records
    FROM yunxi_decision_records
    WHERE jsonb_path_exists(record,
        'strict $.selected_action
           ? (@ == "send_message" || @ == "reach_out" || @ == "use_tool")'::jsonpath);
    IF path_snapshots <> 0 OR path_records <> 0 THEN
        RAISE EXCEPTION 'step5 目标路径上仍有旧值: snapshots=% records=%',
            path_snapshots, path_records;
    END IF;
END
$$;

COMMIT;

-- 回滚（把编码还原成旧词汇）——两种路径：
--
-- A) 备份表还在时（本脚本刚跑完、尚未清理）：整行还原，最保险。
--   BEGIN;
--   UPDATE yunxi_executive_snapshots s SET snapshot = b.snapshot
--     FROM yunxi_executive_snapshots_backup_step5 b WHERE s.scope_key = b.scope_key;
--   UPDATE yunxi_decision_records r SET record = b.record
--     FROM yunxi_decision_records_backup_step5 b WHERE r.id = b.id;
--   COMMIT;
--
-- B) 备份表已清理时（生产库当前状态）：反向替换，逐行等价。
--   BEGIN;
--   UPDATE yunxi_executive_snapshots SET snapshot =
--     replace(replace(snapshot::text,
--       '"selected_action": "speak"', '"selected_action": "send_message"'),
--       '"selected_action": "act"',   '"selected_action": "use_tool"')::jsonb
--   WHERE snapshot::text ~ '"selected_action": "(speak|act)"';
--   UPDATE yunxi_decision_records SET record =
--     replace(replace(record::text,
--       '"selected_action": "speak"', '"selected_action": "send_message"'),
--       '"selected_action": "act"',   '"selected_action": "use_tool"')::jsonb
--   WHERE record::text ~ '"selected_action": "(speak|act)"';
--   COMMIT;
--   唯一性依据：迁移时 `reach_out` 为 0，故 `speak` 只可能来自 `send_message`。
--   注意：这只还原**迁移前的行**；迁移后新产生的记录会被一并写成旧词汇（那是旧代码
--   需要的形态），不会丢数据。
--
-- 两条路径都**必须先把代码退回旧版本**，否则下一次同版本幂等重存会再次冲突。
--
-- 清理备份表（生产库已执行，留档备查；不放进脚本本体，避免重跑时误删安全网）：
--   DROP TABLE IF EXISTS yunxi_executive_snapshots_backup_step5;
--   DROP TABLE IF EXISTS yunxi_decision_records_backup_step5;

