# NeoBot 经验落地：已完成项与待办交接

> **状态：** 在办方案 · 2026-09-26 · 从 NeoBot（`SuperQuail/NeoBot`）全面分析里筛出可移植项，第一批已落地并发版；第二批两项待做

## 这一轮为什么做、做了什么

对 NeoBot（Python 写的 LLM QQ 机器人）做了一次全面考古，把它的机制与教训逐条对照本仓库，
筛掉"这边已经更强"和"与既定方向相反"的项（工具按需加载、提示词双文件、决策留痕、
注入防护、存储层压缩都被判为不值得移植，理由见各自的对照结论），落地下表九项。

| 提交 | 内容 | 对应 NeoBot 的经验 |
|---|---|---|
| `972fca8` | 模型用量读 provider 真 `usage`：新增 `llm_prompt_tokens` / `llm_completion_tokens` / `llm_cached_tokens` | 用量的精确口径与缓存价差（此前只有"中文 1 字≈1 token"的估算，缓存命中看不见） |
| `95e5a21` | 面板改宿主可执行命令的配置要一次性确认；表单/原文/恢复备份**三条路径同一道门** | 它给宿主副作用配的凭据门；这里是"一个已登录 POST 就能拿 shell"的对照 |
| `9ad90c8` | `check-docs.py` 接进 CI（原先只在 ci-local 里跑） | 文档纪律的机械校验 |
| `f60fd66` | `server_config.stream_include_usage`（默认关）：让流式调用也能被精确计量 | 读数要能真正落地 |
| `2ab41a1` | 重新生成 `config_docs.json`，补齐 6 个漏更新字段与 2 个分区 | "配置即文档单一真相源" |
| `75a2d7e` | `tools.max_history_chars`：单轮工具历史超预算时折叠**最早**的结果 | "压缩而非摘要、保留最近 N 条、刻意不动消息顺序" |
| `ce2c8f3` | 配置字段「产品侧无消费者」门禁 + 基线 | 它的"有 schema、有文档、无读者"那一类 bug |
| `b0c9c39` | 修门禁漏掉带参数访问器的 bug，并更正"10 个死键"清单 | —— |
| `07de05c` | 补 `972fca8` 漏掉的 rustfmt | —— |

发版：`b0c9c391`（= 当时 HEAD）已按 `scripts/deploy-local.sh --require-clean` 上线。

### 两处更正值

1. 2026-09-16 评审那份"10 个死配置键"里 **8 个是活的**（`recent_topic_cooldown_secs`、
   `decay_days`、`negative_threshold`、`warm_recovery_count`、三个 `sticker_reaction_*`、
   `call_motives`）。原判据按"字段名 == 访问器名"grep，漏掉了带额外参数的访问器
   （`pub fn may_call_for(&self, motive)`）。**没有删任何键**；真无消费者的只有
   `embedding_rerank_enabled` / `embedding_rerank_top_n`（整条 rerank 未接线，
   `EmbeddingClient::rerank` 挂着 `#[allow(dead_code)]`，属 roadmap 的 P3）与
   `autonomous_conversation_group_max_turns`（**故意保留**的反序列化兼容位）。
   基线见 [`../scripts/config-reader-baseline.txt`](../scripts/config-reader-baseline.txt)。
2. 变异脚本的"从基准整份拷回"必须在**跑过 fmt 之后**拍基准：这一轮踩过一次——
   基准拍在 fmt 之前，还原时把格式一起退回去，于是 `cargo fmt --check` 在下一个提交才红
   （`07de05c` 修的）。AGENTS.md §1.2 记的是这条的另一面。

## 待办一：Core 路提示词前缀稳定化

**问题**：`plugins/model/src/yunxi/core_model.rs` 用十几处 `messages.insert(0, …)` 把
"当轮才有、顺序随条件变"的块插到最前（`:7161-7449` 一带），persona 最后才插（`:7449`）
又被工具指令顶到后面（`:7709` / `:7847`）；`core_thoughts_instruction`（`:1899`）还把随
时间衰减的 `pressure_at(now)` 写进 system。结果是 system 前缀每轮都在变，模型侧的前缀
缓存拿不到命中，而且**每轮都在为它付钱**。

**要做**：把 persona 固定到最前、易变块移到末尾（或降级为紧随其后的 user 块），
host 路（`utils.rs:779/1023/1032`）已经是这个形状，可以照它改。

**约束与验收**：
- 只调插入位置，**不改任何一条正文**（与 `merge_system_messages` 同一纪律：装法变、内容不变）；
- 必须重跑行为验证（`scripts/verify-chat-shape.sh`、`scripts/chat_shape_ab.py` 之类现成手段）；
- 私聊 system 里烘进了逐轮读库的 `relationship_level`（`utils.rs:4645/4694`），一并评估；
- 全仓目前**没有任何前缀缓存字段**（`cache_control` / `prompt_cache` / `cached_tokens`
  在请求体侧零命中），所以"命中率有没有变好"要用上游侧的读数验证，或先只按"system 是否
  逐轮变化"这条可本地判定的判据来钉。

## 待办二：27 条 `#[ignore]` 真库用例接线

**问题**：全仓 106 条 `#[ignore]`，CI 里只跑了 74 条；剩下 27 条（含擦除、gag 账本、
幂等初始化）今天没有门禁——`grep ci.yml` 对这些用例名零命中。

**要做**：
1. 按 AGENTS.md §1.0 的做法把它们加进 `.github/workflows/ci.yml`（逐条 `--exact`），
   `scripts/ci-local.sh` 的名单是从 workflow 抽的，因此会自动跟上；
2. 加一条断言："每条 `#[ignore]` 必须在 ci.yml 里出现，或在豁免清单里有理由"
   （`scripts/ci-db-gate-names.py` 已经在做类似的事，可以扩展它）；
3. 按 §1.1 逐条对真库跑一遍（本机 PostgreSQL 18 + `kovi_test` 角色），别整批跑。

## 相关材料

- NeoBot 侧分析快照与完整报告在 `/tmp/neobot-analysis/`（临时目录，不随仓库走）；
- 本轮每个提交的信息里都写了**验证清单**与**变异验证结论**，包括"哪一格没有自动化覆盖"
  的如实声明（usage 的接线、工具历史预算的接线），需要时按那里补接缝用例。
