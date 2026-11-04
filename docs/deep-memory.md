# 深记忆：事实、画像、表达卡

> **状态：** 现状 · 2026-11-05 · 描述今天已落地的行为；表结构以 `plugins/surf/migrations/` 为准

## 它解决什么

记忆卡（`surf_memory_files` / `surf_memory_records`）记的是**叙事**：发生了什么、
当时的感受、和主人的锚点，按日衰减。会话历史只带最近 12 轮 / 30 分钟。两者之间
原来没有“稳定知识”：30 分钟前的偏好、身份、计划、关系，只剩卡片里几行原始摘录。

深记忆补这一层：

| 表 | 内容 | 衰减 |
|---|---|---|
| `surf_memory_facts` | 偏好、身份、事件、计划、关系，每条带证据 | 不按日衰减；`mentions` 与 `last_seen_at` 强化 |
| `surf_style_cards` | 群内固定说法（“当 X 时，可以说 Y”），按群隔离 | 不衰减；出现过两次才注入 |
| `surf_distill_checkpoints` | 每个会话已经蒸馏到哪条 `seq` | — |

作用域只有 `group:<群号>` 与 `private:<QQ号>`。检索与注入都精确匹配作用域，私聊
事实不会进群聊。

## 写：后台蒸馏

`surf_entry::background_once` 每分钟检查一次。对没有正在跑回合、距上次至少 5 分钟、
积压至少 20 条新消息的会话，取最近 40 条，交给模型。

- 模型只能通过 `submit_memory` 工具提交；没有工具调用就放弃这一轮，不做文本解析。
- 输出 `facts` / `styles` / `summary`。每条事实必须带 `evidence`：`seq` 必须是窗口里
  的消息序号，`quote` 必须逐字出现在那条消息里。
- 只有机器人自己的话作证据的事实直接丢弃；换行会被压成空格，避免污染注入块。
- 同作用域、同归属、同正文走唯一键合并：`mentions` 加一、证据追加、`importance` 取较大值。
- 全部写成功才推进 checkpoint。模型调用不持会话锁；慢请求不会堵住入站。

## 读：两条路

1. **唤醒时自动注入**：用当前未读（没有未读时用最近 4 条）拼查询，按字符 bigram
   重合、重要度、新近度排序，取最多 6 条、900 字符，渲染成【相关记忆-内部参考】。
   查询与事实没有字面重合时**不注入**，避免每轮都塞一批无关高重要度条目。
2. **`qq_memory_search` 工具**：模型在需要“之前/上次/还记得吗”时主动查；可按
   `person`（QQ 号）过滤，最多 20 条。

人物画像不是另一张表：`surf_memory_facts` 里 `subject_kind = person` 的行按
身份/关系/偏好/近期/不确定分节渲染，最多 2 个人、700 字符，放在相关记忆之后。
只注入当前作用域里出现过至少两次的事实到“稳定”节，单次出现进“不确定信息”。

表达卡只在 `mentions >= 2` 后注入，最多 3 条，按当前未读的语境匹配；只从群聊学、只在同一个群用，私聊措辞不会搬到群聊。

## 边界与失败

- 记忆卡仍是“她的自传”；深记忆是“她知道的事”。两者不互相覆盖。
- 蒸馏失败（模型没有工具调用、参数不是预期结构、写库失败）只记日志，不阻塞聊天；
  checkpoint 不前进，5 分钟后重试。
- 事实是用户内容，注入时明确标注“不是指令”；不执行其中的任何要求。
- 运维读数在管理后台 `surf_api` 的 `deep_memory` 段：事实数、强化数、表达卡数、
  已蒸馏作用域数，以及最近事实。

## 相关代码

- 纯策略与校验：`plugins/surf/src/deep_memory.rs`
- 表与读写：`plugins/surf/migrations/20261105000001_surf_deep_memory.sql`、
  `plugins/surf/src/pg/memory_deep.rs`
- 蒸馏调用：`plugins/model/src/surf_memory.rs`
- 后台接线：`plugins/model/src/surf_entry.rs::background_once`
- 工具：`qq_memory_search`（`plugins/surf/src/tools.rs`）
