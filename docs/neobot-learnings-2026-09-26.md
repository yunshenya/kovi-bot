# NeoBot 经验落地：已完成项与待办交接

> **状态：** 在办方案 · 2026-09-26（**2026-09-28 追加一节**）· 从 NeoBot（`SuperQuail/NeoBot`）
> 全面分析里筛出可移植项：第一批九项已落地并发版（`b0c9c391`），第二批两项已落地（见下）。
> 前缀命中率那件仍未达预期（读数见"结论更正"）；私聊关系语气已结案。
> **最新一轮是 2026-09-27/28 的"聊天记录不自然"四类修复**（见文末那一节：三个提交 + 三套读数口径）。

**这一轮（第二批）落地了什么**

| 提交 | 内容 | 验证 |
|---|---|---|
| `6ed6157` | Core 提示词装成「稳定头 / 对话 / 逐轮块」：人格独占头部（逐字不变），历史按追加生长，一切逐轮才有的块（念头抓人度、关系/情绪数值、记忆、档案、世界投影、回合契约、工具口径）排在用户原文之后 | `scripts/ci-local.sh` 12 组 + 74 条真库门禁全绿；两条新用例在"把尾段挪回对话之前"的变异下**红** |
| `767d444` | 修：群擦除用例缺 `yunxi_action_delivery_ledger`，干净库上一直会红（接进 CI 才现形） | 干净库上修前 42P01 / 修后 1 passed；变异回错误写法复现同一条 42P01 |
| `1a2fd09` | 24 条从没跑过的 `#[ignore]` 真库用例接进 CI（逐条 `--ignored --exact`）+ 一道"每条 `#[ignore]` 必须有门禁或写明理由"的门禁 | 干净库上 98/98 条真库门禁逐条跑通；门禁三种反例（没接线 / 僵尸豁免 / 理由为空）都红 |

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
3. **第二批的数在交接时数错了两次**（同一类错：拿位置/名字当判据）：
   - "全仓 106 条 `#[ignore]`、CI 跑 74 条、剩 27 条"——106 是**全仓**（另 3 条在
     `crates/yunxi-core` 与 `plugins/model/tests/boundary_integration.rs`），
     `-p model --lib` 是 **103** 条；"CI 跑 74 条"是 `ci-db-gate-names.py` 的口径
     （**按设计跳过要 Redis 的步骤**，本机没 Redis），而 `redis_store::tests::` 那条
     **本来就在 CI 里**。所以真没接线的不是 27 而是 **28**（多的一条是本轮新加的）。
   - 教训与 §1.0 同源：**"CI 跑了几条"这个问题只有一个权威答案**——拿 ci.yml 当正本
     数（含 Redis 步骤、含 `for test in` 循环里那份名字），不要拿"本机跑得动几条"的
     名单去当覆盖数。这道新门禁（`ci-check-ignored-tests.py`）现在把它钉住了。

## 第二批一（已落地 `6ed6157`）：Core 路提示词前缀稳定化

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

**落地结果**（做法与验收见 `6ed6157` 的提交信息）：

- 实测是 **25 处**（不只是"十几处"）`insert(0, …)`，压出来的顺序里 persona 排在第 5 位，
  逐轮变的块（念头 `pressure_at(now)`、关系/情绪数值、记忆、档案、世界投影）**全部夹在
  persona 与历史之间** ⇒ 前缀从 persona 之后几段就断，整段历史每轮全价重算；
- 改成三段：`assemble_core_messages(persona, dialogue, turn_blocks)`。装配段里
  `messages` **到装配点才绑定**，所以在那里再写 `messages.insert(0, …)` 是编译不过的——
  尾段只能进 `turn_blocks`。25 处 `insert(0, …)` 的相对顺序一个字没动，只换容器；
- 顺带修了被这次装法改出来的一个坑（AGENTS §4）：**Intrinsic 那条路原来对整个列表倒着
  取、超预算就 `break`**，尾块挪到末尾之后它会在够到对话之前先把预算吃光（本机这条路
  2048 token ≈ 8 KB，而尾块本来就比它宽），**用户刚说的那句会被整段丢掉**。改成两趟取
  （先取最近的对话轮，剩余预算再给资料/口径块），判据不再依赖位置；
- `merge_system_messages` 的字段说明同步了它的真实代价：**它会把尾段 system 一起拉回
  最前**（那是它存在的理由：Qwen 这类 template 要求 system 在最前）⇒ 打开它 = 拿前缀
  命中换端点兼容。默认关，只有路由指向自建端点时才该开。

**验收里没做到的那一半（如实记账）**：交接里点的两个"现成手段"这轮都没跑——
`scripts/verify-chat-shape.sh` 量的是**线上正在跑的那一版**（这轮改动还没上线），
`scripts/chat_shape_ab.py` 比的是**契约正文**（这次一个字都没改，它按构造就测不出差异）。
真正钉住这件事的是三条新用例（装配形状、连续两轮前缀逐字节相同、Intrinsic 不丢最新一轮），
每一条都做了"改回错误实现就红"的变异验证；**命中率本身要上线后用 `llm_cached_tokens`
（`972fca8` 加的那三个精确计数之一）量**，本机量不到。

## 第二批二（已落地 `767d444` + `1a2fd09`）：28 条 `#[ignore]` 真库用例接线

**问题**：`-p model --lib` 有 103 条 `#[ignore]`，CI 点名 75 条，**28 条从来没跑过**
（含擦除、gag 账本、幂等初始化、执行层与心智存储契约）。`cargo test --workspace` 不跑
`#[ignore]`，所以"写了测试"与"有了门禁"是两件事。

**落地结果**：

1. **24 条接进 `.github/workflows/ci.yml`**（新增一步 `Run the store integration tests
   that had no gate`，逐条 `--ignored --exact`）；`scripts/ci-local.sh` 的下限跟着从
   74 抬到 **98**（它只收"要 `--ignored` 且要 `DATABASE_URL`、跳过 Redis 步骤"的那批，
   口径见脚本头部）。
2. **4 条进豁免清单** [`../scripts/ignored-test-exemptions.txt`](../scripts/ignored-test-exemptions.txt)，
   每条写明理由：2 条要真实模型端点且真花钱、1 条要 810MB 的 minimind 资产（`models/` 已
   gitignore）、1 条是手工的生产只读诊断。
3. **新门禁** [`../scripts/ci-check-ignored-tests.py`](../scripts/ci-check-ignored-tests.py)：
   名单从 `cargo test -- --ignored --list` 抽，"登记过"从 workflow 抽
   （`ci-db-gate-names.py --coverage`，含 Redis 步骤与不带 `--ignored` 的那批），
   两边都不手写。**豁免清单里的僵尸条目同样报错**——清单自己也会腐坏。
   已接进 CI，也接进 `scripts/ci-local.sh`（第 9.5 步）。
4. **接线当场抓到一个真 bug**：`postgres_group_erasure_barrier_purges_runtime_references_and_mapping`
   在干净库上 `42P01: relation "yunxi_action_delivery_ledger" does not exist`——
   它自己列了一份 schema 清单，少了群擦除真正会走到的那几张表，而本地开发库早就有，
   于是**一直绿在一个"这张表刚好在"的前提上**。修法是改用那份唯一的清单
   （`erasure_tests::initialize_erasure_schemas`，见 `767d444`）。这正是这条待办
   存在的意义：**没有门禁的测试连"它是红的"都不会告诉你**。

## 还没做的两件

1. **上线量前缀命中率**（代码已发版 `f9e8b4ad`，读数留给真实流量）：
   - **发布**：`scripts/deploy-local.sh --require-clean` 于 2026-09-26 12:55 CST 上线，
     revision `f9e8b4ad`，readiness 通过。启动日志里那两条 WARN 都是**旧行**
     （`no_unregistered_system_text` 自己写明"最早 09-20、最近 09-25"），不是这次改动。
   - **前提一：端点得认这个读数开关。** 主回复路径是**全流式**，而流式默认不上报
     `usage`。在生产端点上实测：带 `stream_options.include_usage` HTTP 200 且回
     `usage`（含 `prompt_cache_hit_tokens` / `prompt_tokens_details.cached_tokens`），
     **不带则一个字都不回**——所以此前 `llm_prompt_tokens` 那几格只有非流式的识图与
     面板探针在写（当天 9525 输入 / 5376 命中，约占估算总量的 3%），
     **主回复路径此前没有任何基线**。
   - **前提二：打开 `server_config.stream_include_usage`**（2026-09-26 13:24 CST，经
     同意后改的生产配置）：先备份到 `/var/backups/kovi-bot-toml-20260926-132451`，
     写进 `current/bot.conf.toml` 的 `[server_config]`（发布时会继承），再
     `POST /api/config/reload` 回读生效值——`stream_include_usage=True`、
     `merge_system_messages=False`（后者必须是 false，尾段装法才在线上成立）。
   - **读法**（服务器上跑；`llm_cached_tokens / llm_prompt_tokens` 就是命中率）：

     ```bash
     DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
     psql "$DB" -c "SELECT day,
         max(amount) FILTER (WHERE metric='llm_prompt_tokens') AS 输入,
         max(amount) FILTER (WHERE metric='llm_cached_tokens') AS 命中,
         round(100.0 * max(amount) FILTER (WHERE metric='llm_cached_tokens')
               / nullif(max(amount) FILTER (WHERE metric='llm_prompt_tokens'), 0), 1) AS 命中率
       FROM yunxi_metrics_daily WHERE day >= current_date - 7 GROUP BY day ORDER BY day;"
     ```
   - **对照口径要小心**：改造**之前**主路径没有读数，所以不存在"改造前后同日对比"。
     能回答"值不值"的两条路：① 看打开之后的**绝对值**稳定在什么水位；
     ② 要严格 A/B 就把旧 revision（服务器 `releases/` 里留着最近 5 个，含 `b0c9c391`）
     重发一个窗口再比——那是一次有意的回退发布，要另说。
2. **私聊 system 里的关系语气**（交接里说"一并评估"）：现在 `relationship_level` 由
   `generate_private_system_prompt`（`utils.rs`）拼进**头部那条 system**，同一个事实
   又由 `attach_private_profile_context` 作为尾段 Data 块下发一次。评估结论：它**逐轮不变**
   （按人稳定，只在等级真的变时才动），所以**不是**这次要修的那类逐轮抖动；能再拿到的
   只有"换人也不变 ⇒ 跨会话共用同一段前缀"这一点收益，代价是把一条**指令**降级成尾部块。
   **结论（2026-09-26 结案）：不动。** 除了"按人稳定"这条，审计数据还表明 Core 的私聊
   回合只有 0–4/天（近七天：0、0、0、0、0、4）——私聊走的是宿主那条路，
   Core 的流量几乎全在群聊。改它收益上限极低，不值得为它冒一次行为变更的风险。
3. **剩下漏在哪：对话段本身是个滑动窗口**（2026-09-26 第一份读数指向这里）。
   发布后头 7 个真回合（13:08–13:11）的读数：输入 87216 / 命中 19968 ≈ **22.9%**，
   而按人均摊约 **870 token/次**——那正好是**人格那一段**的量级。也就是说：
   稳定头命中上了，**历史那一段没命中**。根因是两个历史窗口都从**队首**滑：

   | 路径 | 窗口 | 后果 |
   |---|---|---|
   | 私聊 | `MAX_CORE_RECENT_DIRECT_MESSAGES = 8`（按条数） | 满 8 条之后**每一轮**都丢掉最旧一条 |
   | 群聊 | `GROUP_CONTEXT_WINDOW_SECS = 180` + `GROUP_CONTEXT_LIMIT = 24` | 每来一条新消息，超出 3 分钟的那些就掉出去 |

   历史是**一条 JSON** 渲染出来的（`{"messages":[…]}`），队首一变，那条 JSON 从第一个
   元素起就不一样了 ⇒ 前缀从**历史开头**就断，只剩人格命中。这不是这次改动的错（原来
   连人格都命中不了），而是**下一个真正的杠杆**。读数会随窗口变化，所以
   **这个 22.9% 是"七轮爆发期"的数**，不是稳态值。
   把历史拆成逐条消息**不解决问题**（丢掉最旧一条时前缀照样从那个位置断），
   真正的做法是让窗口从"逐轮丢最旧一条"变成"**偶尔整段重锚**"。

   **已上线的那一格读数**（`d1f78025`，只增计数、不加表不加列，按 AGENTS §2.1 的常设
   窄授权随发布上去）：每轮比一次"同一会话上一轮的历史段头是不是同一条事件"，记
   `core_history_prefix_reused` / `core_history_prefix_shifted`。首次见到的会话与没有
   历史段的回合**两格都不记**（把新会话算成命中会把读数抬高）。读法：

   ```bash
   DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
   psql "$DB" -c "SELECT day,
       max(amount) FILTER (WHERE metric='core_history_prefix_shifted') AS 滑动,
       max(amount) FILTER (WHERE metric='core_history_prefix_reused')  AS 沿用,
       round(100.0 * max(amount) FILTER (WHERE metric='core_history_prefix_shifted')
             / nullif(max(amount) FILTER (WHERE metric='core_history_prefix_shifted')
                    + max(amount) FILTER (WHERE metric='core_history_prefix_reused'), 0), 1) AS 滑动率
     FROM yunxi_metrics_daily WHERE day >= current_date - 7 GROUP BY day ORDER BY day;"
   ```

   判据与实现都在 `RecentConversation` / `history_prefix_reading`（`core_model.rs`）：
   历史段头由**窗口自己**报（不在装配处重抄一份判据），上一轮的头只在内存里存一轮
   （`BoundedCache<ConversationId, EventId>`，64 个会话），不落库、不参与判定。
   它回答的是"**稳态下有多少回合因此丢掉整段前缀**"——值不值得动窗口由它说话。

   **已落地的修法**（`8bfa35f8`，2026-09-26 **16:29:39 CST** 上线；读对照读数时以这个
   时刻切窗口，`yunxi_wire_audits.occurred_at` 与用量都是按天累计的，别把发布前后的
   回合混在一起算）：窗口带**锚点**。上一轮保留的第一条只要还在硬上限内，
   这一轮就截在它——窗口只往后长，整段历史继续是上一轮的前缀；撑到硬上限才整段重锚回
   原来的口径。私聊硬上限 16 条（软口径仍是 8），群聊硬上限 360 秒 / 48 条（软口径仍是
   180 秒 / 24）。滑动从**每轮**降到**每 8 轮一次**（私聊），代价是窗口在 8–16 条之间
   浮动，多出来的几条本来就在**缓存价**那一档。对照读数还是上面那两条 SQL：
   `core_history_prefix_shifted` 该显著变小，而 `llm_cached_tokens / llm_prompt_tokens`
   该显著变大。**发布前的基线**（2026-09-26 15:41）：命中率 34.0%、滑动 12 : 沿用 13。

   **本机测得的锚点效果**（不必等线上流量：走真实代码路径 + 合成节奏，60 轮，数"头有没有动"）：

   | 场景 | 带锚点滑动 | 不带锚点（老行为） |
   |---|---|---|
   | 群聊（每 20 秒一条） | **5 / 60** | 50 / 60 |
   | 私聊（每 60 秒一条） | **5 / 60** | 51 / 60 |

   也就是前缀断裂率 **≈ 83–85% → 8%**（差的 15% 是开头窗口没满的预热轮，不是锚点的功劳，
   所以用例的下限写在 80% 而不是 90%）。这条判据钉在
   `anchored_{group,direct}_window_slides_once_per_growth_cycle_not_every_turn` 里，
   并且验过"忽略锚点 / 硬上限改回软口径 / 只认锚点不截断"三种变异都会让它红。

   一个**实现细节值得记**：群聊的硬上限写的是 2×（360 秒 / 48 条），但 `WorkingState`
   的 `max_conversation_events` 默认是 **32**，所以 48 条那一档在默认配置下**够不到**
   ——真正起作用的是 360 秒那一档（20 秒节奏下软窗口 10 条、硬窗口 19 条，循环 ≈ 10 轮）。
   两处都留着是有意的（状态上限一旦调大，硬上限仍然表达"最多回看多久/多少条"），
   但别以为窗口真能到 48 条。

   **锚点的收益随节奏衰减，慢到一定程度直接归零**（本机 120 轮模拟，同一段代码换节奏）：

   | 群聊节奏 | 10s | 20s | 60s | 120s | ≥300s |
   |---|---|---|---|---|---|
   | 带锚点滑动 | 7 | 11 | 29 | 39 | **0** |
   | 不带锚点滑动 | 101 | 110 | 116 | 118 | 0 |

   最后那格 **0 不是好消息**：群聊软窗口是 180 秒，节奏慢于它时每一轮的候选都被软窗口
   清空 ⇒ 历史段为空 ⇒ 头为空 ⇒ **锚点根本没机会立起来**（前缀没断，是因为压根没有历史
   可断，同时也**没有历史可命中**）。所以慢群聊里她看不到群历史——这是 180 秒那条既有
   口径的行为，不是这次改动引入的，但它**决定了锚点收益的上限**。

   这条边界现在有用例钉着（`anchored_group_window_stops_helping_once_the_pace_slows_past_the_soft_window`）。
   谁要动 180 秒那条口径（例如"闲时也保留最近 N 条"），那条用例会红——那是一次**行为
   变更**，得有读数说话：线上 `core_history_prefix_*` 与 `wire_prompt_*` 两条
   读数就能回答"她面对的群聊节奏到底落在哪一档"。

4. **一格不预设断点在哪的读数：请求与上一轮的共同前缀**（`c5eeda8f`，2026-09-26
   **17:03:28 CST** 上线；只增计数，随 §2.1 的窄授权上线）。

   为什么还要它：第 3 条那格只说"历史窗口头有没有动"，而前缀可能断在**别的地方**——
   排在历史**之前**的任何一块（群聊的成员名单、自治轮的话题、逐轮投影）一变，后面
   整段历史就都白搭，而那格读数看不出来。这格把整份请求按 64 字节切块做指纹，与
   同一会话上一轮**逐块比**。`c5eeda8f` 最初只装在 Core 的装配点上，`73429b48` 起
   搬到 `model::prompt_prefix`：**宿主那条路的主回复**（日常大多数）与 **Core 的装配点**
   共用同一套切块与比对，只差一个键（群号 / QQ 号 vs 会话 UUID）。合起来覆盖的是
   **会话轮**（群聊/私聊可见回复、精确条数批次、定时任务投递、Core 回合含工具轮）；
   **不覆盖**影子提问、面板探针、视觉描述这类每轮重新拼提示词的调用——它们本来就不吃
   前缀缓存，混进来只会把读数读低（我先前写成"覆盖所有模型调用"，那是过头话）。记两对计数——
   全体 `wire_prompt_blocks_total` / `wire_prompt_prefix_blocks_reused`，以及**只算
   对话轮**的 `wire_prompt_conversation_*`（影子提问、工具清单查找、面板探针那些
   每轮都是新拼的提示词，混进来会把"对话前缀复用"读低）。比值就是"上游最多能命中多少"。

   ```bash
   DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
   psql "$DB" -c "SELECT day,
       max(amount) FILTER (WHERE metric='wire_prompt_conversation_prefix_blocks_reused') AS 共用块,
       max(amount) FILTER (WHERE metric='wire_prompt_conversation_blocks_total')         AS 总块,
       max(amount) FILTER (WHERE metric='wire_prompt_conversation_cold_blocks_total')    AS 冷启动块,
       round(100.0 * max(amount) FILTER (WHERE metric='wire_prompt_conversation_prefix_blocks_reused')
             / nullif(max(amount) FILTER (WHERE metric='wire_prompt_conversation_blocks_total'), 0), 1) AS 真实复用率,
       round(100.0 * max(amount) FILTER (WHERE metric='wire_prompt_conversation_prefix_blocks_reused')
             / nullif(max(amount) FILTER (WHERE metric='wire_prompt_conversation_blocks_total')
                    - max(amount) FILTER (WHERE metric='wire_prompt_conversation_cold_blocks_total'), 0), 1) AS 装配质量
     FROM yunxi_metrics_daily WHERE day >= current_date - 7 GROUP BY day ORDER BY day;"
   ```

   **生产节奏与承载点在场率**（2026-09-26 用**已经在库里的**审计行算出来，不必等新流量）：

   | 相邻两次 Core 回合的间隔 | p25 | 中位 | p90 | ≤60s | ≤180s | >10min |
   |---|---|---|---|---|---|---|
   | 秒 | 22 | 126 | 2865 | 44/114 | 61/114 | 32/114 |

   （跨会话汇总，所以**比单会话真实节奏更短**——真实的只会更慢。）也就是说流量是
   **两头沉**的：约四成回合在爆发里（≤1 分钟），近三成隔了十分钟以上。这决定了该怎么读
   锚点那份读数：**爆发段该几乎不断**（模拟里 10–20 秒节奏下滑动 6–9%），中间段 24–33%，
   而十多分钟后的那一段**上游缓存本身可能已经过期**——那部分就算装配完美也命中不了。
   所以聚合出来的 `共用块/总块` 落在中段是正常的，判据要分档看，不要跟 100% 比。

   同一批数据还回答了两件事：
   - **承载点在场率**（`known_instructions` 里有没有那一段）：群历史 76–97%（近七天
     43/51、49/56、29/38、116/125、58/62、128/133、38/39），群成员与之同量级
     ⇒ 上一轮担心的"慢群聊里历史为空"**不是生产常态**（那档最多占一成），
     所以"闲时也保留最近 N 条"这条候选**降级**，不值得现在动。
   - **私聊历史 0–4/天** ⇒ Core 的流量几乎全在群聊（私聊走宿主那条路）。
     于是交接里的第 2 条（私聊 system 里的关系语气）可以**结案**：它按人稳定、
     而且 Core 的私聊回合本来就只有个位数百分比，动它收益上限极低。

   两条读数的分工：**这格是"还剩多少没吃到"**（近似上界，64 字节粒度），
   `llm_cached_tokens / llm_prompt_tokens` 是**真正的账**；两者差得多，说明除了装配
   还有别的东西在断前缀（上游的缓存过期、报文里 `messages` 之外的变化）。
   只留指纹不留正文（含用户原话的那份请求一个字都不进内存缓存），有界 16 个会话。
   `03bb02c7` 起**冷启动也记**（`..._cold_blocks_total`）：第一版"没有上一轮就什么都不记"
   在稀疏流量下会一直是一排 0，而 0 既可能是"没数据"也可能是"真没复用"——现在第一轮
   调用就有数（`total` 有值、`reused = 0`、`cold = total`），两种口径都算得出：真实复用率
   （含冷启动，账单上真实发生的那份）与装配质量（只算有可比上一轮的回合）。

   **第一份传输层读数**（2026-09-26 19:35，上线 27 分钟后第一批调用落地）：

   ```
   wire_prompt_blocks_total                   199
   wire_prompt_cold_blocks_total              199
   wire_prompt_conversation_blocks_total      199
   wire_prompt_conversation_cold_blocks_total 199
   （wire_prompt_prefix_blocks_reused 尚未出现 = 0）
   ```

   **全部是冷启动、复用为 0**，而这是**预期**而不是坏消息：那些调用都是各自会话在
   本进程（19:08 重启之后）里的**第一轮**。要读到"复用"必须在**同一个会话**里出现
   第二轮。两条推论写在这里：① 一次部署会把所有锚点与指纹缓存清空，所以**频繁发版会
   抬高冷启动占比**（今天发了 5 版）；② 页面上如果只显示一个聚合比值，务必连
   `..._cold_blocks_total` 一起看，否则冷启动会把比值压低到看不出装配质量。

   **第二份读数（19:40）——第一个有意义的数**：

   ```
   总块 1709 / 冷启动 679 / 可复用 198
   ⇒ 可比回合（1709−679 = 1030 块）的可复用比例 ≈ **19%**
   ```

   比本机模拟预期的低得多（模拟里锚点生效时"每 10 轮才断一次"，可比回合该在 70%+）。
   但**聚合值分不清两种完全不同的情形**：① 大多数回合保住了前缀、少数回合整段重来
   （要处理的是重锚/压缩那几个时刻）；② 几乎每个回合都从开头就断（说明有块排在历史
   **之前**且每轮都在变）。所以 `fd7b39ad` 补了三格分布计数（`wire_prompt_reuse_none`
   / `_partial` / `_full`，只算可比回合）——**下一份读数先看分布，再决定往哪儿修**。

   两个已经能排除的方向（本机/读码确认）：宿主群聊的系统提示是**常量**拼出来的
   （`group_system_prompt()` = 配置 + 两个常量），群历史是内存里的追加列表、不是每轮从
   库里重渲染（所以没有时间戳漂移）；`limit_memory_size` 与 `maybe_compress_conversation`
   都会改队首，但前者在压缩正常工作时够不到、后者是低频事件。

   **第三份读数（20:20）——更新：新增的全是冷启动**

   ```
   总块 2197（+488）/ 冷启动 1167（+488）/ 可复用 198（+0）
   ```

   也就是说 19:40 之后记录到的每一轮都是**各自会话在本进程里的第一轮**，没有再出现
   可比回合。两条推论：① 晚上这批流量是**摊在很多会话上的一次性回合**（加上今天重启
   6 次，每次重启都会把所有指纹缓存清空），所以"冷启动占比"高达 53%；② 真实复用率
   （含冷启动）只有 `198/2197 ≈ 9%`——**但这不是装配的问题**：没有上一轮可比的回合，
   任何装配顺序都拿不到复用。要看装配质量只能看可比回合那一格。

   **本机把宿主群聊那条路钉住了**（`789fb490` 的用例，真实函数连跑 26 轮）：
   触发裁剪之前**每轮复用 ≈ 总块数 − 1~3 块**（187/189）⇒ 系统提示与整段历史都在前缀
   里，这条路是健康的；裁剪那一下（`limit_memory_size` 丢最旧一条）之后回落到**只剩
   系统提示**（165/189，而系统提示在宿主群聊里占大头）。所以线上那 19% 若继续出现，
   断点应当在**中段/深处**（裁剪与压缩），而不是开头——`789fb490` 新加的断点分档
   （`wire_prompt_break_at_zero` / `_in_head` / `_in_middle` / `_deep`）下一批流量就能
   直接回答这个，不用再猜。

   **第四份读数（20:58）——终于能算"平均每轮"了**（轮数那格刚上线）：

   ```
   3 轮 = 1 冷启动 + 2 可比；块数 1470（≈490 块/轮 ≈ 31 KB/轮）
   可复用 179（≈90 块/轮 ≈ 5.8 KB/轮）
   分布：partial ×2（累计 5）；断点：in_middle ×2（累计 5）
   ```

   两块拼起来结论清楚：**这些回合是 Core 的群聊回合**（31 KB 正是审计里 24–44 KB 那个量级），
   而**断了大约 5.8 KB**——按 Core 的装法，那正好落在**历史段开头**（人格 ~1–2 KB +
   群成员 ~1–3 KB + 历史指令几百字节 ⇒ 历史 JSON 从 ~3–6 KB 开始）。也就是说：
   **稳定头与成员段命中了，历史段从第一个元素起就是新的**——这正是"窗口重锚了"的形状，
   与 `core_history_prefix_*` 的 13 滑动 : 15 沿用（约 46% 滑动）互相印证。

   **下一步杠杆（由上面三份读数决定）**：群聊窗口的**时间口径**该放宽成"条数为主、
   时间为辅"。理由是数据而不是偏好：

   1. 线上相邻 Core 回合的间隔中位数 126 秒、>10 分钟占 28%（跨会话汇总，单会话只会更慢）；
   2. 群聊的软窗口是 **180 秒**、硬上限 **360 秒**——按上面的节奏，锚点常常在两次说话
      之间就"过期"了，于是**每轮重锚**、历史段每轮重新计费（本机模拟同向：60 秒节奏
      24%、120 秒 33%、≥300 秒直接归零）；
   3. **私聊那条路本来就没有时间窗**（`MAX_CORE_RECENT_DIRECT_MESSAGES = 8` 条，不看年龄），
      群聊这条的 180 秒才是**异类**；
   4. 收益上限已经量出来：锚点保住时本机实测复用 ≈ 99%（宿主那条路 187/189），
      而现在是 18%。

   **已落地**（`4f570220`，2026-09-26 **21:20 CST** 上线）：软口径 **24 条** / 硬上限
   **48 条** / 时间只做 **6 小时兜底**；常量改成 Core 自己的
   （`CORE_GROUP_WINDOW_KEEP_MESSAGES` / `_HARD_MESSAGES` / `_GUARD_SECS`），不再借用
   宿主那组 `GROUP_CONTEXT_*`（那组还管着宿主"最近群消息"块，借来改会连宿主一起改）。
   **行为变了**：慢群聊里她会看到更旧的消息（最多 48 条、6 小时内）——与私聊一致。
   三条钉旧口径的用例按新语义重写，四个变异（兜底改回 180/360 秒、硬上限砍到 4 条、
   软口径砍到 2 条）逐个验过都被抓住。

   **上线后的第一眼（21:38，样本还小）**：`core_history_prefix_*` 从 15 : 13 变成
   **19 沿用 : 14 滑动**——新代码之后 5 个 Core 回合里 **4 个窗口头没动**（旧口径下
   大约一半在滑）。真正该看的"每轮复用多少块"要等下一批**会话轮**可比回合（那两格
   现在还是改动前的 2 轮）。

   **顺带量到一个旁路读数**：影子提问那类调用（`complete_detached`，见
   `AUXILIARY_PROMPT_KEY`）自己的复用率约 **70%**（新增 239 块里 144 块可复用，
   扣掉 35 块冷启动）——它们比会话轮多得多，而且本来就吃得住前缀。

   **怎么判读**（先对齐预期，再看数）：装配质量（只算有可比上一轮的回合）**高**说明
   "稳定头 + 历史"真的落在前缀里；**低**则说明还有东西在断前缀，而那东西不一定在
   装配顺序上（本机实测：锚点生效时群聊的窗口滑动 5/60，历史上游的块才是最可能的断点）。
   真实复用率含冷启动，天然低于装配质量，两者之差就是"新会话/刚重启"那部分的占比。
   钱的意义：命中价与未命中价**差一个量级**（`metrics.rs` 里那句口径），所以每把复用率
   抬 10 个百分点，输入那一项的花费就少约 9%。

   **读这格之前先知道它的天花板在哪**（2026-09-26 分析）：装法现在是
   `[人格][对话段：历史指令 + 历史 + 用户原文][逐轮块：回合契约、工具口径、记忆、档案、
   心智/情绪/关系/世界投影][逐轮资料块]`。上游能命中到**用户原文之前**为止——
   于是**逐轮块那一段（几 KB 到十几 KB）结构上永远命不中**，用户原文本身也是新的。
   所以 `共用块 / 总块` 落到 50–70% 是**正常**，不是"还没修好"；判据要跟
   "剩下那一段是不是全在用户原文之后"比，而不是跟 100% 比。

   几条**已经排除**的路（省得下一轮重查）：
   - `ModelConf` 字段顺序：**这条我先前记错了**——报文键是按字母序排的（见下），
     与字段顺序无关，所以「按字母重排字段」不是风险；
   - 群聊 `members` 块：来自 `conversation_members.list()` 的库查询，成员行只在会话解析时
     被 touch（不是每条消息），所以它是低频变动，不值得为它动装配；
   - 把历史拆成逐条消息：**不解决问题**（丢掉最旧一条时前缀照样从那个位置断）；
   - 把回合契约/工具口径挪到历史之前：它们逐轮类型不同（普通轮 / 工具轮 / 跟进轮），
     挪上去就会在类型切换时把**整段历史**一起踢出缓存——不划算。

   一个已经确认的**邻居**（2026-09-26 **更正过一次**）：报文里**排在 `messages` 之前的
   每个键都必须逐轮不变**，否则整段历史每轮都对缓存失效。但这条性质**不**由
   `ModelConf` 的字段顺序决定——`serde_json::Map` 默认是 BTreeMap（本仓库没开
   `preserve_order`），`to_value` 出来的键**按字母序**排：
   `max_tokens < messages < model < stream < stream_options < temperature < thinking <
   tool_choice < tools`。所以"`tools` 在 `messages` 之后"靠的是**字母序的巧合**，
   改字段顺序动不了它（我先前写成"字段顺序有意义"，那是错的，已在代码注释与本文件更正）。
   真正会踩的坑是**加一个排在 `messages` 前面的逐轮字段**（`aaa_debug` / `current_time`
   / `frequency_penalty` 这类）：它会悄悄插到消息前面，什么都不报错，只让账单变贵。
   现在有门禁钉住它——`the_wire_body_keeps_messages_before_the_tool_list` 断言
   `messages` 之前**只有 `max_tokens`**（逐轮不变），并验过"加一个 `aaa_debug` 字段"
   的变异会让它红。

## 收尾：这一轮（无人值守）做完的与留下的

**做完的**（每一项都有读数或本机证据撑着）：

| # | 事项 | 落地 | 证据 |
|---|---|---|---|
| 1 | Core 历史窗口**带锚点**（逐轮滑动 → 偶尔重锚） | `8bfa35f8` | 本机模拟 84% → 8%；线上 `core_history_prefix_*` 出现"沿用 > 滑动" |
| 2 | 群聊窗口口径改成**条数为主**（软 24 / 硬 48 / 6 小时兜底） | `4f570220` | 第四份读数指出"断在历史开头"，本机四变异用例 |
| 3 | 读数的**生产者**端到端验过（宿主路 + Core 路 + 旁路） | `73429b48` `707e00da` | 三个模块的用例 + 变异；线上三套计数都在动 |
| 4 | 读数本身修了三处**会骗人**的地方 | `03bb02c7` `a5e8a2c5` 等 | 冷启动不再静默、轮数可算、断点可定位 |
| 5 | 三处**我自己写错的结论**更正 | `8dce3461` `69910514` `35be3dbc` | 报文键序是字母序不是字段序、`role/content` 顺序、覆盖面不是"所有模型调用" |
| 6 | 私聊关系语气**结案**（不动） | 本文件 | Core 私聊回合 0–4/天，且那条语气按人稳定 |

**还差一次确认读数**（需要真实会话轮，21:20 之后还没有）：

```bash
DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
psql "$DB" -c "SELECT
    max(amount) FILTER (WHERE metric='wire_prompt_conversation_comparable_turns')             AS 可比轮,
    max(amount) FILTER (WHERE metric='wire_prompt_conversation_prefix_blocks_reused')
      / nullif(max(amount) FILTER (WHERE metric='wire_prompt_conversation_comparable_turns'),0) AS 每轮复用块,
    max(amount) FILTER (WHERE metric='wire_prompt_conversation_blocks_total')
      / nullif(max(amount) FILTER (WHERE metric='wire_prompt_conversation_comparable_turns')
             + max(amount) FILTER (WHERE metric='wire_prompt_conversation_cold_turns'),0)   AS 每轮总块,
    max(amount) FILTER (WHERE metric='wire_prompt_reuse_full')  AS 整段保住,
    max(amount) FILTER (WHERE metric='wire_prompt_reuse_none')  AS 全断
  FROM yunxi_metrics_daily WHERE day = current_date;"
```

判读：**改动前**每轮复用 ≈ 90 块 / 490 块（≈18%），断点集中在 `_in_middle`（历史段开头）；
改动后要看到**每轮复用块数明显上升**、`reuse_full` 出现、`break_at_zero` 保持为 0。
注意 `wire_prompt_conversation_*` 只数会话轮，旁路那部分（影子提问等，复用率约 70%）
在聚合那两对里，**相减**才是旁路那一份。

**一次未复现的真库门禁失败**（如实记下）：收尾那轮 `scripts/ci-local.sh` 里
`yunxi::mind_store::tests::postgres_mind_store_contracts_are_durable_bounded_and_atomic`
红了一次，失败点在 **schema DDL**（`mind_store.rs:245` 那条建索引），不在断言上；
随后在干净库上单独重跑 **3/3 通过**，代码自上一次全绿以来没有任何改动（只有文档提交）。
既没复现、也拿不到当时的完整输出（`ci-local` 只留一行的摘要），所以这里不写结论、
只记事实：**若它再出现，先去查 schema 初始化那条路径**（建索引 / 元锁），
别从测试断言入手。

**结论更正（23:20 读数到手后）**：改动**没有**达到预期。会话轮可比回合的逐字节复用是
**14.9%**（1481/9965；改前 19%），而且**每一例都断在中段**（约 99 块 ≈ 6.3 KB/轮），
分布里**没有一例 `reuse_full`**。头部稳定性确实好了（`core_history_prefix_*` 15:13 →
19 沿用 : 14 滑动），但**窗口口径不是那个断点**——我上一节写的"下一步看群成员块/话题块"
因此**未必对**，先别照着做。

**为回答"15% 是不是上限"已经装好的一格**（`83ba3381`，23:31 上线，只增读数）：
在 Core 的装配点把一份提示词按装配三段分别量块数（同一把 64 字节的尺子）：

| 键 | 含义 |
|---|---|
| `core_turn_head_blocks` | 稳定头：人格 + 群成员 + 历史指令 + 历史 JSON |
| `core_turn_prompt_blocks` | 这一轮的用户原文 |
| `core_turn_tail_blocks` | 逐轮块 + 逐轮资料（回合契约、工具口径、记忆、档案、心智/情绪/关系/世界投影）——**结构上永远命不中，它的量直接决定上限** |
| `core_turn_turns` | 轮数（别拿和除以猜的轮数） |

```bash
DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
psql "$DB" -c "SELECT metric, amount FROM yunxi_metrics_daily
  WHERE day = current_date AND metric LIKE 'core_turn_%' ORDER BY metric;"
```

判读：把三段除以 `core_turn_turns` 得每段平均块数，再与 `wire_prompt_conversation_prefix_blocks_reused`
（≈99 块/轮）对照——**若 `head` 就 ≈99 块，说明可复用部分已经吃满，剩下的是尾段太大**
（那是成本 vs 质量那条线）；**若 `head` 明显大于 99 块，说明头里还有东西在变**，那就继续
往"头里哪一块变了"查（下一步可以按块位置逐段比，而不是只看断点落在哪个区间）。

**待办**：这一格需要**至少一个 Core 回合**才有数（约 23:31 上线，到 23:44 还没有回合；
当晚最后一次 Core 回合在 21:20 前后）。有了数再来定"收尾"还是"继续缩尾段"。

**下一次可接着做的**（都还没做，按优先级）：

1. 若确认读数显示每轮复用仍偏低，下一个要看的是**群成员块**（`core_group_members`）与
   **自治轮的话题块**——它们排在历史**之前**，一变就把整段历史踢出缓存；
2. Core 的 `recent_events` 状态上限（`max_conversation_events = 32`）比窗口硬上限（48 条）
   更早生效，所以群聊那条"48 条"在默认配置下够不到——要真正用满窗口得同时调状态上限；
3. 旁路调用（影子提问）占调用数大头、复用率约 70%，还有约三成没吃到——它自己的形状
   值得单独看一轮。

## 再一轮（2026-09-27/28）：把"聊天记录极其不自然"拆成四类，逐类修掉并发版

用户口径原话：「你看那聊天记录还是极其不自然，看一下怎么优化」。做法是先**只读排查**
——线上语料 `yunxi_dialogue_samples` 近 7 天 471 条 + 服务器出站日志 09-22~09-27 共
348 条 `[send]`（后者才是"她真正发出去的字"，语料只记核心回合产出的那份）——把观感拆成
**四类各有根因**的问题，再按 纯 bug → 量级 → 句式 分三批落地、每批一个提交。

### 三个提交

| 提交 | 内容 | 验证 |
|---|---|---|
| `379d978d` | ① 视觉看不懂图不再让**整轮**消失（09-24~09-27 六条「回复链路异常」里五条的真因：本地视觉 Provider `supports_vision=false` → 载荷被 `return`）；② `留空。`/`保持安静，不接话。`/`我保持沉默。` 这类**弃权声明**在 Core 路判成静默（不是"空回复→修复→告警"）；③ 系统通知统一 `【系统】` 前缀；④ 正文里孤零零的 `]` | `ci-local` 12 组 + 98 条真库门禁全绿；七个变异逐个验过并逐份字节比对（RESTORED-CLEAN） |
| `e8ce70c1` | 群里主动开口**明显收量**：接续最小间隔 `0 → 120`、未点名下限 `90 → 150`、焦点 TTL `120 → 60`、延后晋升 `all → off`；点名那两份额度一个字没动（20 秒 / 20 条） | 新增 `shipped_group_pacing_keeps_unsolicited_replies_rationed`：把四个不变量钉在**仓库里那两份配置**上；两个变异（改回 0 / 改回 all）都被抓住 |
| `c277fdf9` | 跨轮复读硬判据 + 口气契约第 11~13 条（不要复读自己、别把对方的话换个说法还回去、连着两条别都是安慰/判断） | 三条新用例（含"判据要有生产者"：用 serde 从 JSON 造会话快照）；四个变异全红；不新增指令承载点（并进既有的 `human_chat_style`） |

发版：`c277fdf9` 已按 `scripts/deploy-local.sh` 上线（readiness 核对通过），00:42 又以 `--require-clean` 重发一次对齐到 HEAD `4640f1fe`（换 release 不影响 override），服务端
`runtime/bot.conf.override.toml` 追加了那四个键，改动前备份在
`/var/backups/kovi-bot-toml-20260928002930`（md5 `ae232723de5bc39e6682b336cdec9b6d`）。

### 线上证据（排查时的四类，存下来当下一次的第一手材料）

| 症状 | 实测 | 根因 |
|---|---|---|
| 发出去的根本不是聊天 | 私聊出站 21 条里 **8 条是系统文案**（6 条「回复链路异常」+ 2 条漏接来电）；群里 `留空。`×2、`保持安静，不接话。`×2、68 字内心复盘 | 失败信封/通知走的是普通私聊通道；弃权声明两条旧判据都够不着（`first_person_turn_avoidance` 要求"我 + 回合动作 + 回避"） |
| 群里每条都接 | 09-27 14:45~15:01：**入站 23 条、她发 18 条**；她 76%（287/379）的群发言是"没人点名"时主动接的 | **对话焦点**那条通道：她一回复就刷新窗口（TTL 120 s），窗口内绕开低频抽样，于是几乎常开；同窗口 `group reply paced` 只出现 1 次——额度不是瓶颈 |
| 复读与模板 | 私聊同一个"你好"四次换来同一句开场白；群里 01:40 问过的问题 01:42 又问一遍；26 秒内把同一句换个说法再说一遍 | 同轮气泡之间的近重复早有网（`merge_near_duplicate_bubbles`），**跨轮没有**；上下文里其实带着她自己 01:42 的原句，所以不是历史掉了 |
| 协议残渣 | 09-22 一天四条只剩 `]` 的正文 | 字节数把形状钉死：`raw=120 / visible=93`，标记 27 + 正文 91 —— **模型写的是 `[[STICKER 芸汐的照片]]]`**，解析只吃掉第一个 `]]`，剩下的 `]` 进了正文，而整条仍能过"有没有意义字符"那条按整条判的检查 |

### 三套读数口径与判读（下一轮直接用）

**① 配置真的生效了吗**（改配置后必做，比读文件可靠）：

```bash
# token 在服务器上，curl 也必须在服务器上跑（admin 只监听 127.0.0.1:6098）
ssh <host> 'TOKEN=$(cat /home/ubuntu/kovi-bot/runtime/.yunxi-admin-token | tr -d "\n"); \
  curl -s -X POST -H "Authorization: Bearer $TOKEN" http://127.0.0.1:6098/api/config/reload' \
| python3 -c 'import json,sys; d=json.load(sys.stdin)["values"]["group_interjection"]; \
  print({k: d[k] for k in ("continuation_reply_gap_secs","continuation_focus_ttl_secs","reply_gap_secs","promote_shadow_candidates")})'
```

（响应的形状是 `{"masked":…,"ok":…,"values":{…}}`，配置在 `values` 下面按段分组——
第一版写成顶层 `["group_interjection"]` 会 KeyError，09-28 00:45 重发时抓到的。）

09-28 00:42 重发后实测生效值：`continuation_reply_gap_secs=120`、`continuation_focus_ttl_secs=60`、
`reply_gap_secs=150`、`promote_shadow_candidates="off"`、`continuation_window_secs=90`（≤150 ✓）、
点名档未动（`addressed_reply_gap_secs=20` / `addressed_reply_rate_limit=20`）。
注意**主配置那份 `current/bot.conf.toml` 里还是旧值**（`promote_shadow_candidates="all"`、
`reply_rate_limit=4`），生效的一直是 override 叠加后的结果——查配置要查合并后的那份；
override 放在 `runtime/` 里、不随发布重写，所以换 release 不会把它弄丢（这次重发验过）。

**② 量级收了多少**（这条是"明显收"的验收）：

```bash
DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')
psql "$DB" -c "SELECT date_trunc('hour', created_at) AS 小时, destination_kind AS 目的地, count(*)
  FROM yunxi_action_delivery_ledger
  WHERE created_at >= now() - interval '24 hours' GROUP BY 1,2 ORDER BY 1 DESC;"
```

判读：生效前基线（群 641996763 全天出站）09-23 **89** 条、09-25 34、09-26 66、09-27 68。
要看到的是**活跃时段里她的主动发言降到大约每 2~3 分钟一条**，而不是"每条群消息都接一句"。
被点名的回复**不该减少**——它走 20 秒那一档，与这次调的四项无关；若点名的也少了，
先查 `group reply paced` 那条日志里的 `addressed=true` 与额度计数，别去怪接续间隔。

**③ 新路径有没有在工作**（四条日志，出现即说明新代码在跑）：

```bash
journalctl -u kovi-bot.service --since today --no-pager | grep -cE \
 "vision analysis unavailable|abstention notice treated as silence|repeated reply dropped|repeats her own recent line"
```

判读：`abstention notice treated as silence` 与 `repeated reply dropped` 是**修好了**的信号
（她把弃权声明写进正文 / 群里复读时被拦下）；`repeats her own recent line` 是**没拦住**的信号
（点名或私聊，判据命中但按取舍照发）——后者的数量就是"契约那三条够不够"的读数。
`hygiene.no_internal_marker_leak` 启动时仍报 9 处内部内容：逐条查过语料，**最新一条是
09-23 14:16**，正是这批被修掉的历史行，会随 7 天窗口自己滚出去（09-30 之后再红才是新问题）。

### 没验到的（如实）

- **出站前那段处置**（弃权→沉默、复读→丢气泡）在一万行的 turn 里造不出夹具：它调用的两个
  纯函数（`reply_text_is_turn_abstention`、`bubbles_without_repeat`）有用例有变异，
  真实效果只能靠上面第 ③ 条日志给读数。
- `vision analysis unavailable` 要等下一次有人发图才会出现；在那之前"降级真的救回了那一轮"
  只有单元级证据（`unavailable_vision_degrades_the_turn_instead_of_killing_it`）。
- 契约第 11~13 条**没有** A/B 读数（`scripts/chat_shape_ab.py` 跑一次约 3 次调用 ×N 场景，
  这一轮没跑）；它的效果口径就是第 ③ 条里 `repeats her own recent line` 的计数。

### 下一次可接着做的

1. 收 24 小时后的第 ②、③ 条读数：量级是否落到"每 2~3 分钟一条"，以及复读有没有真的变少。
   **若量级没降**：先看 `conversation focus set` 的频次（焦点是否仍在自保持），再看
   `group reply paced` 里 `addressed` 的比例——那说明量级是被"点名档"撑起来的，该动的是
   `addressed_reply_rate_limit`（生产 override 现在是 20），而不是刚调的这四项。
2. 契约那三条若压不住复读（`repeats her own recent line` 持续出现），下一步是给**点名/私聊**
   那条路补一次"重生成"，且必须走已有的 `core_reply_repair` 承载点——零提示词台账的
   承载点清单**只减不增**，别为它新开一条常驻指令。
3. 私聊开场白（"你好呀，今天想聊点什么呀？"）属于同一族但走的是私聊路：它现在被契约覆盖，
   没有硬判据的沉默保护（私聊照发）。要更硬就得在私聊路也接 `repeated_visible_reply`，
   代价是"对方又一次打招呼时她可能什么都不说"——这个取舍得先问用户。

## 再一轮（2026-09-28 晚）：图片"不知道意思就不回答"——根因是线上 intrinsic 包被拒载

### 用户口径与现象

"现在解决图片不知道意思就不回答的这个问题"。线上取证（`journalctl -u kovi-bot`，
群 641996763 / 687898502，09-28 20:01~20:33）：群友连发十几张图，她一条都没接；同期
唯一带文字的那张图配文回了句"zhan，那这么拆完之后，两边各管什么呀"；白天另有两条把
"看不到图"说出口的（11:05「这张图我还没看懂诶，是有什么梗吗」、12:58「云深，这个生化
危机，我还没看清图里是什么，先别吓我呀」）。

### 根因（三条，按"她为什么看不懂"排序）

| # | 形状 | 证据 |
| --- | --- | --- |
| ① | **线上 intrinsic 包被拒载**（真因）：服务器那份 `models/yunxi-intrinsic/minimind-3o/manifest.toml` 是 09-12 装的旧格式、**没有 `role` 声明**，而 `82f7c79a`（09-20）之后"清单的角色声明是加载的唯一来源" ⇒ 整包判不可用。**不只视觉**：`[model.intrinsic] enabled=true` 那部分路由也一直失败退回 DeepSeek | `[Warn] Yunxi Intrinsic asset bundle unavailable: manifest declares no asset for required role \`weights\``；之后每次带图回合 `vision analysis unavailable, degraded to text-only turn: images=1 reason=本地 Intrinsic 视觉分析失败: 模型不支持视觉（supports_vision=false，health=Unavailable）`（09-28 共 4 次） |
| ② | **看不到图时她把这件事说出口**：降级说明写着"可以自然地承认这张图你还没看清楚"（`379d978d` 那版措辞） | 20:20「我也没看明白」 |
| ③ | **图配文被一起硬静默**：Core 的 `group_image_turn_without_vision` 只看"群里 + 带图 + 看不到"，没看有没有文字 | `core_model.rs` 原判据；另有"群里未点名的纯图片一律静默" 334 次/3 天——**那条是设计**，用户 09-28 明确选"保持现状" |

判据上的一个反直觉点：`resolve_image_urls` 失败（图片地址取不回来）**7 天 0 次**，
`图片理解失败` 那条通知同样 0 次。也就是说"看不到图"从来不是下载失败，而是**视觉
Provider 不可用**——所以任何只盯着"下载失败/超时"的排查都会扑空。

### 线上怎么修的（已生效）

资产没坏：服务器上 11 个文件的 sha256 与仓库 `model-assets/yunxi-intrinsic/minimind-3o-full/manifest.toml`
**逐条相符**，差的只是那 5 行 `role`。所以修法是"补清单 + 重启"，没换版本、没重下 415MB：

```bash
d=/home/ubuntu/kovi-bot/models/yunxi-intrinsic/minimind-3o
cp -p $d/manifest.toml /home/ubuntu/kovi-bot/runtime/manifest.toml.bak-$(date +%Y%m%d-%H%M%S)
install -m 0644 model-assets/yunxi-intrinsic/minimind-3o-full/manifest.toml $d/manifest.toml
rm -f /home/ubuntu/kovi-bot/runtime/ready && sudo -n systemctl restart kovi-bot.service
```

**判据**（下次先看这一行）：启动日志里出现 `Yunxi Intrinsic manifest verified: 11 assets`
= 好了；出现 `Yunxi Intrinsic asset bundle unavailable: ...` = 还是坏的。重启后 8 秒
readiness 通过、常驻内存 +约 230MB（服务器可用 1.7GB，安全）；启动自检没报
`Yunxi Intrinsic startup self-test failed`。

### 代码改了什么（`54709f3d` + `bc325045`，**还没发版**）

- `54709f3d`：`append_unavailable_vision_note` 的降级说明改成"不要猜、不要假装看到过，
  **更不要在正文里说明自己看不清**，就按对方文字正常回应；只有对方明确问起图里是什么时
  才如实说这次没能看到"；`group_image_turn_without_vision` 加 `has_text`——只有"只有一张
  图、又看不到它"的群聊回合才沉默，图配文走正常生成。**未点名的纯图片静默口径没动。**
- `bc325045`：**顺带修的一个真坑**（这次重启当场触发，必须记）：`bridge.rs` 按设计用本次
  启动的能力位替换库里那份（"never trust a previous process's capability bit"），但版本
  没推进；持久化层对"同版本、不同内容"是如实报冲突的 ⇒ **每秒一条**
  `Executive persistence failed: executive state version conflicts with the stored version`
  （重启前 7 天 0 条），一直刷到下一次真实回合推版本为止。现在替换启动事实同时
  `bump` 版本（没变不推），`restore_snapshot` 收回成 crate 内部原语。

### 怎么验的

- **本机实测同一份权重能跑视觉**：`cargo test -p yunxi-core --lib -- --ignored
  bundled_minimind_vision_smoke_test` 通过（20.7s，峰值 RSS 695MB）——这条排除了"引擎
  不行"，才敢把结论钉在"清单格式"上。
- 变异验证（脚本按 AGENTS.md §1.2 的形状）：措辞那条与 `has_text` 各一个变异、executive
  那条两个变异，**四个全部 RED**，恢复后与基准逐字节一致（`/tmp/mut_vision.py`、
  `/tmp/mut_exec.py`）。
- `scripts/ci-local.sh` 13 组全绿（含 fmt/clippy/wired/98 条真库门禁）。
- `ci-check-wired.sh` 抓到"`fn restore_snapshot` 变成没人引用的公开项"——正是这次入口
  更换留下的边，撤成私有后基线 93 条不再增长。

### 没验到的（如实）

- **端到端的"她真的看清了这张图"还没有线上读数**：模型清单修好之后还没有人发过图，
  下一次有人发图时看两行日志即可判读——`vision analysis unavailable` **不再出现**＝视觉
  在跑；回复正文里出现画面细节＝真的看到了。
- 代码那两个提交的功能效果（不提图、图配文不静默）要发版之后才有线上读数。
- 服务器上 intrinsic 文本路由恢复之后**慢不慢**（4 vCPU、`max_new_tokens=256`）还没有
  读数：看 `Model gateway attempt: purpose=... elapsed_ms=` 里走本地那些回合的耗时。

### 下一次可接着做的

1. 发版后收三样读数：`vision analysis unavailable` 的每日计数（应归零）、含图回合的
   回复里有没有画面细节、`Executive persistence failed` 是否彻底消失（版本冲突那格）。
2. 若 intrinsic 文本路由恢复后明显变慢，先量 `elapsed_ms` 再说要不要收紧
   `[executive] shadow_mode` / `shadow_routing`，别先改提示词。
3. 仓库里 `bot.conf.toml` 的 `[vision] provider` 仍是 `disabled`（与线上 255 行差异，
   线上那份是服务器上手工维护的）：这次只改了那句**说错的注释**（"本地 Intrinsic 模型不
   支持视觉"是假的）。要不要把仓库那份也改成 `intrinsic`，得先定"仓库这份是模板还是
   生产快照"——留着问用户。

### 同一轮第二件：好感刻度重定（`79267447`）——"她只能涨不能降"的真正原因

用户问「现在好感度是只增加不减少的吗？」。查完**正好相反**：不是只增不减，而是
**几乎不动**，真动的时候降比升快。

线上取证（近 8 天 + 库里 135 行关系）：

- 证据分布：不友好判定 **31 次** / 善意判定 **8 次** / 道谢 **2 次**。不友好集中在两个人
  （白浅 12、雨斤 10）；抽查原文确认是"建货""剑货""贱"这类直接骂她，**不是把玩笑误判**。
- 135 行关系里 **123 行好感恒为 0.000**、10 行负、2 行正，最高 +0.029、最低 −0.046。
- 所有读点一次都没触发过：好感 0.25 / 0.6 / −0.25（`core_model.rs:3451`）、张力 0.35
  （最高 0.142）、自在 0.5（最高 0.099）、信任 0.111（最高 0.015）。她提示词里唯一还会
  出现的关系句是"和对方还不熟，保持礼貌"。
- 现场证据（09-28 22:16，群 641996763）：有人当着她说"你能不能把好感度降一降😡"
  "怎么降低好感度"，她只能答"降不了呀，这东西我自己也拧不动"。

根因是**刻度**，不是通道：宿主判定的强度落在 0.045~0.15（恶意）与 0.012~0.05（善意），
而道谢通道是 0.49——两头差 **40 倍**，却由同一个线性混合率相乘，于是要么日常善意看不见
（+0.0007），要么一句谢谢吃掉 0.39。

重定后的刻度表（`crates/yunxi-core/src/state/relation.rs`，只动长期维度；张力与群静默
门控没碰）：

| 一次事件 | 强度 | 好感 | 信任 |
| --- | --- | --- | --- |
| 日常善意判定 | 0.012 | +0.010 | +0.005 |
| 明确道谢/道歉/关心 | 0.49 → 封顶 0.05 | +0.040 | +0.020 |
| 轻度恶意 | 0.045 | −0.011 | −0.006 |
| 典型恶意 | 0.13 | −0.033 | −0.016 |

→ **约 30 次日常善意或 8 次道谢**到 0.25；**约 9 次典型恶意**到 −0.25；信任 0.111（legacy
level 2 那道门）约 25 次日常善意。单条证据上限 ≤0.05（一句话既不能刷分也不能翻脸），
衰减不变（好感 365 天 / 信任 730 天）。

判据与验证：三条新用例把"刻度表"与"**够不够得着读点**"钉住（后者才是目的——值可以调，
够不着就是死线）；四个变异全红（去掉两侧封顶、两条速率各自退回旧值），基准跑前跑后
逐字节一致；`ci-local` 13 组全绿。

**没验到的**：真实涨落要等线上跑几天。判读用两处：`[RELATION] 相处证据已记账 ... affinity=`
（每次证据后的值）与面板上的好感条；预期是"常跟她说话的人一周内动 +0.05 量级、反复骂她
的那个人几天内进 −0.25 档（语气档换成'提不起劲，礼貌但不热络'）"。

**这次没动的**（留着）：张力刻度与静默门控、`familiar_admit_enabled` 仍是默认关
（所以"自己人放行"不会因为好感涨上去就自动打开）、以及生产 SQL 路径不做"底子折算"
（`RelationConfidence::push`）那处文档/实现不一致。

## 相关材料

- NeoBot 侧分析快照与完整报告在 `/tmp/neobot-analysis/`（临时目录，不随仓库走）；
- 第一批每个提交的信息里都写了**验证清单**与**变异验证结论**，包括"哪一格没有自动化覆盖"
  的如实声明（usage 的接线、工具历史预算的接线），需要时按那里补接缝用例；
- 第二批的变异脚本按 AGENTS.md §1.2 的形状写（基准存 `/tmp/good/`、每次从基准出发改一处、
  还原用 `write_bytes` + `os.utime` 并 `diff -q` 复核）。
