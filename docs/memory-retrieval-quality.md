# Memory phase 4：检索质量

> **状态：** 现状 · 2026-10-08 · 用语义相关 + 地板 + 预算替换词面子串召回

## 1. 审计：每一条会进提示词的召回路

| 来源 | 入口 | 旧排名 | 注入条数（旧） | 本轮 |
|---|---|---|---|---|
| 长期记忆（会话） | `hydrate_planner_context` → `MemoryStore::recall` | `STRPOS` + CJK bigram `lexical_terms`，字典序 `(词面, 语义×1000, 重要度, 新鲜度)`，不足则 `backfill_recall_pool` | 每作用域最多 32，两作用域合计可达 64，规划器上限 128，提示词 `take(32)` | 查询改由对话窗口拼出；语义路径关掉 STRPOS 与补满；`select_memories` 地板 + MMR；每源 ≤4 |
| 长期记忆（人物） | 同上，`MemoryScope::Person` | 同上 | 同上 32 | 同上 |
| 未结之事补召回 | 激活的 open loop 摘要再 `recall` 一次 | 同上 | 再最多 32，按 id 去重并入 | 仍用摘要作查询（摘要本身信息量够）；结果进同一预算 |
| 人物档案 | `MemoryQuery::profile`，不看本轮正文 | 不排名，按作用域+类别取 | 最多 12 条常驻 | **不动**：档案不是相似度检索 |
| Mind 信念 / 偏好 / 兴趣 | `MindSnapshotStoreProvider` → `relevant()` | `lexical_relevance` / `strpos(dedupe_key)` | 各上限 8（快照默认） | 短/低信息量查询跳过词面召回；空查询（心跳）仍加载常驻状态 |
| Mind 议程 / 未决问题 | `list_active` / `list_open` | 不按正文匹配 | 各上限 8 / 6 | **不动** |
| 行为账本（边界/承诺/线索/情绪） | `behavioral_view` 快照 | 列出活着的项，不按正文检索 | 各自 hydrate 上限 | **不动** |
| 情节（`kind=episode` 行为项） | `view.episodes` → `rank_episodes` | 衰减显著度 + 轻度新近 | `MAX_PLANNER_EPISODES` | **不动**：不是词面检索 |
| Mind 情节表 `yunxi_episodes` | 巩固/晋升，不进本轮提示词检索 | — | — | **不动** |
| V1 `PeerContext::recall_related` | 旧回复路径 / `memory.recall` 工具 | 同一 `MemoryStore::recall` | 调用方 limit，Core 夹到 32 | 自动走新排名（同一 store） |
| 开放环激活 | `activate_open_loops` 用 `lexical_relevance` | 行为激活，不是提示词记忆块 | — | 本轮不改（不是记忆注入） |

生产事故（2026-10-08）：群消息「差一点」三字。CJK bigram 含「一点」，`STRPOS` 命中大量含「一点」的记忆，再按字典序 + 补满到 32 × 两作用域，日志里出现 **43 条**召回。

## 2. 设计

策略版本：`semantic-mmr@2026-10.5`。关掉 `memory.semantic_retrieval_enabled` 即回到 `fusion-lexicographic@2026-09.2`（STRPOS + 字典序 + 补满）。`2026-10.5` 起丢掉她自己最近发出的会话行，召回账本只写过线候选 ∪ top N。

1. **查询**：`form_retrieval_query` 用最近 `retrieval_window_turns`（默认 6）轮对话、当前话题、本句。发言人身份用于 participant 分，不写进查询词（UUID 没有语义）。历史里的宿主媒体标记（#48：`[图片：…]`、`[图片，未查看]`、`[语音]`、`[转发消息]`、`[卡片：…]`）按结构解析——冒号后的说明/标题保留进查询，无载荷的占位丢弃，避免「图片」「未查看」这类协议词驱动召回。ASCII 方括号（`arr[0]`）不动。
2. **候选**：语义路径把全句词面针留空，取新近/重要度窗口 + embedding id（失败则空）。覆盖度支改喂 `discovery_terms`（整段 CJK + 长 ASCII，**不是** CJK bigram），好让又旧又低重要度、但带话题词的真值进候选池。排名阶段**不再**用 STRPOS 当相关性。
3. **打分**：有向量时 cosine；否则候选集上的字符 n-gram IDF（无停用词表）。再加新近、显著度、participant，且这三项不得超过相关性本身——人物作用域里 participant=1.0 不得把只共享标记的闲聊抬过地板。短查询提高地板（默认 0.55），且无向量时直接空结果。
4. **多样性**：MMR λ 负责散开；硬去重只收近乎同一句（字符 n-gram Jaccard ≥ 0.8，或两边都有向量时 cosine ≥ 0.95）。「他喜欢爵士」/「他最近在学爵士钢琴」/「他去看了爵士演出」必须三条都在。
5. **预算**：每源 4、总计 8、约 1600 字。档案单独成段，不占这条预算。
6. **失败**：嵌入超时/故障只 WARN，改走 IDF。账本写入失败不影响召回。
7. **可观测**：每源 `info` 一行 `policy=… q_info=… cutoff=… cand=… inj=… scores=[+/-…]`；写入 `yunxi_memory_recalls` 的 `combined_millis` / `cutoff_millis` / `query_info_millis` / `injected`（附加列）；回放 `decision_reason` 追加 `retrieval=…`。

没有交叉编码器重排：本机 rerank 是额外模型调用，本轮用 embedding cosine + IDF 已够，且有超时。

## 3. 离线评估（合成夹具，无真实聊天）

夹具在 `crates/yunxi-core/src/memory/retrieval.rs` 与 `crates/yunxi-core/tests/retrieval_eval.rs`。

| 夹具 | 旧 injected | 新 injected | 旧 P@5 | 新 P@5 |
|---|---:|---:|---:|---:|
| 「差一点」+ 40 条「一点」噪声 | ≥20 | 0 | <0.2 | 空注入（回归指标是条数） |
| 「你还记得我喜欢爵士吗」 | 会夹带高重要度无关行 | 爵士偏好进前几条，≤3 | — | 相关项命中 |
| 转述 + 人工 embedding | 重要度把相关项压下去 | cosine 救出转述 | — | 相关项第 1 |

## 4. 成本与延迟

- 嵌入：沿用现有 `bge-small-zh-v1.5` 本机服务，查询向量一次；失败则 0 次。超时仍是 `embedding_timeout_secs`。
- 无新的 LLM 调用。IDF / MMR 是纯 CPU，候选 ≤ 百级。
- 短查询无嵌入时连 SQL 候选都跳过。

## 5. 配置

见 `bot.conf.example.toml` `[memory]`：`semantic_retrieval_enabled`（kill switch）及 `retrieval_*` 地板、预算、MMR λ、近重复门槛、窗口、短查询字数天花板。

## 6. 风险

- 窗口拼查询可能把上一轮无关闲聊带进检索。靠地板和 MMR 压；窗口默认 6。
- 无嵌入时短句召回为空：宁可漏、不灌噪声。有窗口语境时短句会变得有信息量。
- `LAST_TRACE` 是进程内互斥量，并发群可能串行日志。回放仍带 query 文本可对账。
- 宿主媒体标记（#48 已合入）：caption / 卡片 / 展开转发的载荷可以召回；`[图片，未查看]` 等空占位不进查询。回放里 understanding-gate 与 `retrieval=` 痕迹可同时写入 `decision_reason`。
