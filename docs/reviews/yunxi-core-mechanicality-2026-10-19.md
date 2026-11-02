# 芸汐决策 / 表达 / 节奏的机械感审查

> **状态：** 评审记录 · 2026-10-19 · 决策、表达与节奏的机械感审查；只记录当时的现状和建议，不含补丁

日期：2026-10-19  
范围：`crates/yunxi-core` 的公开面，以及宿主里**会在 Core / Mind 已经决定开口之后把回复否决掉**的那一层（主要是 `plugins/model` 的群回复配速、安静承诺、入站采样）。  
本文只记录现状和建议方向，不包含补丁。

生产数字来自仓库里的 `bot.conf.toml`。结构体默认值写在 `GroupInterjectionConfig::default()`，和线上不一致的地方单独标出。

## 假设核对

任务里的假设成立，而且可以分出轻重。

最伤体验的是**意图已经成立之后的宿主时钟**。`@` / 引用会让注意走到 `MustHandle`、基线走到 `Reply`、Mind 对点名提前返回并保持 `Reply`，日志先打出 `Yunxi Mind decision`。随后 `KoviModelBackend::plan` 在调用聊天模型之前用群可见回复间隔把整轮收成 `DecisionPlan::silent()`。点名档生产值是 60 秒，延迟等待上限写死 25 秒，而且注释仍写着「点名档是 20 秒」。剩余约 42 秒正好落在 `(25s, 60s]`：等不了，也不生成正文，用户看到的是被点名之后没有人。

私聊的一问一答是真的，但比群里的硬静默轻一档。私聊每条消息都会进决策并得到回复；机械感来自**说完就停**被写进三层提示词，外加可见回复之后默认 `Wait`、续聊要等 30 秒空闲、一轮最多再补 2 次。她答得上，接不住自己的下一句。

## 执行摘要

用户能感觉到的机械，按影响排序：

1. **点名 / 引用已经判要回，仍被回复间隔扔掉。** 等待上限不随 `addressed_reply_gap_secs` 变。60 秒档里，只要还差 26–60 秒，就是硬静默，不是晚一点再答。
2. **「正在跟这个人说话」和「现在不许开口」用的不是同一只钟，而且窗口套反了。** 焦点和接续窗口各 60 秒；接续间隔 120 秒；未点名防刷屏间隔 150 秒。采样器在接续豁免之前就用 150 秒判 `budget_exhausted`。焦点活着的整段时间，未点名的下一句进不了规划器。
3. **私聊被收成一轮一条。** 入站永远是 `addressed_to_agent + explicit_request`。提示词反复要求「默认一条、说完就停、陈述句」。第二句不在同一次生成里，而要等空闲计时器。
4. **群里的第二拍在结构上是关的。** `autonomous_conversation_group_max_turns = 0`。群续聊还要求句尾像问句。自主回合占的是 150 秒的未点名间隔，不是接续档。短促连发没有落点。
5. **开口权被拆成多套法官，配置注释和热路径不一致。** Mind 的未点名否决、关系张力硬静默，在入站热路径上因为「已经有表达提案」直接返回。真正挡住旁听的是宿主采样器；真正扔掉点名回复的是规划器后部的间隔。安静承诺是另一条会在计划之后拆掉 `Speak` 的闸。

下面这张表是全文的索引。事故复盘和宿主否决清单在表后面。

## 发现

严重度：P0 用户会当成「她不理人」；P1 她在，但像客服或节拍器；P2 偶发、或主要是维护成本；P3 死配置、注释漂移、两条路径不一致。

| ID | 严重度 | 区域 | 位置 | 当前行为 | 为什么像机器 | 建议方向 |
| --- | --- | --- | --- | --- | --- | --- |
| F1 | P0 | 点名后的时钟否决 | `plugins/model/src/yunxi/core_model.rs` `group_reply_gap_secs_for`、`addressed_gap_wait_ms`、`CORE_ADDRESSED_GAP_MAX_WAIT_MS`；调用点约 8358–8441 行 | `@` 或引用走 `addressed_reply_gap_secs`（生产 60，结构体默认也是 60）。间隔没到就看剩余毫秒。`≤ 25000` 且频率未满才 `sleep` 再占位；否则打 `group reply paced … action=silent`，返回 `DecisionPlan::silent()`，聊天模型不跑 | 注释写「点名档是 20 秒，所以 25 秒盖得住」。生产档是 60 秒，25 秒只盖住尾部。差 42 秒的「你猜」被丢掉，而不是晚 42 秒再答。Core 的 `Protected`（必须进模型复核）在宿主适配器里失效 | 频率上限仍拒绝。只差间隔、且是点名 / 引用时，把这一轮记成到期再答，等待上限等于配置的点名档，不要用写死的 25 秒。延长进程内 `sleep` 之前，醒后要再查租约是否仍是当前回合 |
| F2 | P0 | 焦点和三只间隔互相打架 | `bot.conf.toml`：`continuation_focus_ttl_secs=60`、`continuation_window_secs=60`、`continuation_reply_gap_secs=120`、`reply_gap_secs=150`、`addressed_reply_gap_secs=60`。采样：`bridge.rs` `AmbientAttentionRegistry::should_request` 先调 `group_reply_budget_available_now`（`model/group.rs`，用的是 `reply_gap_secs` 和 `reply_rate_limit`）。规划器里接续才用 `effective_continuation_reply_gap_secs` | 她刚说完的 150 秒内，未点名消息（含焦点里的下一句）在采样器得到 `budget_exhausted`，接续豁免代码在这次返回之后。焦点 60 秒整段落在 150 秒禁言里面。即便有消息绕进规划器，接续档仍要等 120 秒，焦点那时已经关了 | 「正在对话」是一只 60 秒的表，「可以再说一句」是 120/150 秒的表。2026-09-14 的注释已经写过这个形状：窗口在她能开口之前关掉。2026-09-27 把接续间隔从 0 抬到 120、焦点从 120 收到 60，把这个形状又装了回去 | 采样预检要用这条消息真正会走的那一档（点名 / 接续 / 旁听），不要一律用 150 秒。焦点寿命要长于「这段对话里不许说」的间隔，或者焦点内的间隔改成短的人声停顿。不要把接续间隔调回 0 而不保留频率上限：当时调到 120 就是因为 0 会逐条接 |
| F3 | P1 | 私聊一轮一条 | `bridge.rs` `InboundMessage::from_private`（`addressed_to_agent=true`，`explicit_request=true`）。`core_model.rs` `default_autonomous_directive`、`visible_reply_invites_continuation`、`CORE_PRIVATE_CONTINUATION_MAX_CHARS=160`。`bot.conf.toml`：空闲 30 秒、冷却 8 秒、`autonomous_conversation_max_turns=2`。提示词见 F6 | 每条私聊都是必须处理。可见回复之后指令默认 `Wait`。只有回复读起来完整、且总长 ≤ 160 字，才有资格在 30 秒没人说话之后再开一轮，这一串入站最多再开 2 次。群聊续聊仍要 `reply_asks_something` | 同一次想说的两句被拆成「答完 → 计时器 → 也许再叫一次模型」。提示词又要求默认一条、说完就停。短促连发没有状态，只有续聊许可证 | 同一次模型回合里允许两三个短气泡（`[[BUBBLE]]` 和两行短句拆分已经存在）。续聊计时器留给「隔一会儿还想补一句」，不要承担「这句话还没说完」。保留「不要为了留人而追问」 |
| F4 | P1 | 群里没有自己的第二拍 | `bot.conf.toml` `autonomous_conversation_group_max_turns=0`。`core_model.rs` 约 8452–8486 行：自主群回合占位用 `reply_gap_secs`（150）和 `ReplyBudgetClass::Ambient`。`visible_reply_invites_continuation` 对群要求问号或句尾「吗 / 呢 / 吧」 | 她在群里说完一句，默认不再为自己排下一拍。真排上了，也要等满未点名的 150 秒，并且正文得像在提问 | 节奏被做成「人一句、她一句、然后等表」。想补半句和想插话用同一只防刷屏钟 | 群内「刚说完还想补一句」用短间隔和很小的条数（1 就够），和「没人点名、过两分钟插一句」分开记账。问号不要当第二拍的门票；那是标点，不是意愿 |
| F5 | P1 | 法官互相看不见 | 见下文「宿主否决清单」 | 点名：注意 `MustHandle` → 表达权威 `Protected` → Mind 保持 `Reply` → 宿主在生成前改成沉默。旁听：宿主采样器先斩；Mind 未点名否决和张力硬静默在有表达提案时不跑；模型仍可能改判开口；开口之后又可能被安静闸拆掉 | 日志里 Mind 写着 Reply，用户侧是沉默。调 `ambient_requires_mind_intent` 或张力阈值，热路径上的入站不会跟着变 | 先让配置注释和热路径一致：写明未点名硬否决让位于表达提案。点名回合若被间隔挡住，决策记录的理由应是「间隔未到、已改期」，而不是一份看起来像她选择沉默的 `Silent` |
| F6 | P1 | 提示词把语气压平 | `plugins/model/src/config/prompt.rs` 默认 `persona` / `system_prompt` / `private_prompt`。`plugins/model/src/model/chat_style.rs` `HUMAN_CHAT_STYLE`、`GROUP_CHAT_STYLE`。`core_model.rs` `CORE_PLAIN_TURN_INSTRUCTION`。生产 `group_max_output_tokens=60` | 人格、场景、回合契约、口气四层都要求温柔、真诚、有分寸、陈述句、说完就停、默认一条。群系统提示还要求点名后的「oi / hi / 在吗」必须接一句。群输出预算 60 token，超长会被掐断；续聊又用句尾标点判断「说完没有」（`finish_reason` 在这一层拿不到） | 她的长短和收尾方式是提示词和 token 上限的交集，不是这一轮想说多少。60 token 掐在半句上时，续聊判据会把截断当成「没说完」从而不给下一拍，或者把带句号的短句当成可以结束 | 口气留一处（群和私聊已经分开，这个方向对）。回合契约只保留气泡协议和「不要写控制词」。群 token 上限要和 `group_reply_shape` 的整句裁切一起看，避免半句被当成她的收尾 |
| F7 | P2 | 残留的字面判据 | `bridge.rs` `text_mentions_agent`（「芸汐」「云汐」）。`core_model.rs` `looks_like_question`（只有 `?` / `？`）、`reply_asks_something`。`crates/yunxi-core/src/pre_decision.rs` `message_has_question` 同样只认问号。`mind/relevance.rs` `explicitly_opposes` 恒为 false | 正文点名是因为 kovi 会把 `@` 段从 `text` 里丢掉，宿主用名字子串补 `addressed_to_agent`。Mind 若给出 `AskQuestion` 而正文没有问号，`active_visible_disposition` 把它降成 `Reply` | 点名子串是寻址补丁，不是意图分类，可留，但误伤「讨论芸汐」这种句子。问号降级会把 Mind 的「想问」改成普通陈述回复 | 寻址继续以结构化 `@` 和引用解析为准；名字子串保持窄、并打在证据字段上。问句形状交给已经生成的正文，不要用标点改 Mind 的处置 |
| F8 | P2 | 主动开口像抽签 | `bot.conf.toml` `[proactive]`：检查间隔 300 秒，不活跃 7200 秒，冷却 7200 秒，概率 35%，每日 4 条，同一对象 21600 秒。`crates/yunxi-core` 主动回合还有冲动阈值 0.35、宿主显著度 38、社交电量。群自主回合数是 0 | 私聊主动找人要同时过长时间、骰子、日上限和表达闸。群里她自己的下一句默认不排 | 开口时刻是冷却加随机数，不是「我还惦记这件事」。动机摘要在主动信号里常常是 `follow_up` 这种枚举名，不是她正在做的事 | 先别加新的定时器。把已经存在的到期承诺、未闭合线索、唤醒请求当成少数几条能穿透冷却的通道，并让文案来自那条线索，而不是再掷一次 35% |
| F9 | P2 | 没有「我自己正在做的事」 | `conversation.rs` 的生命周期锚在 `last_inbound_at`。`motivation/open_loop`、`behavioral` 的承诺 / 线索、`runtime/wake.rs` 的离线念头是平行账本。`task_entry` 不在闲聊热路径上 | 她可以等用户、等承诺到期、或因念头压力超过 0.70 被唤醒。没有一个跨这些账本的「此刻我在做 X，所以先不接这句 / 所以过会儿要回来」 | 沉默和插话都缺少一个她自己的活动可被引用。焦点只表示「刚回复过谁」，而且 60 秒就过期 | 先不要新子系统。挑一个已有账本当「当前活动」（例如未闭合的自己的线索），让点名仍打断它，让旁听和主动开口能读到它。和 F2 的焦点寿命一起做，避免又加一只独立的钟 |
| F10 | P2 | 点名回合在被扔掉之前做了重活 | `core_model.rs` `plan`：Mind 投影和 `context()` 在占位之前；识图解析也在占位之前（约 8289 行，占位约 8358 行） | 间隔否决发生在路由、上下文、可能的识图之后、聊天生成之前 | 用户等完这些，仍然没有一句。工人被占着，回复却是静默 | F1 若改成改期，占位检查要挪到上下文和识图之前。改期成功再装配上下文 |
| F11 | P2 | 每轮额外的模型调用 | `plugins/model/src/quiet_judge.rs`（生产：开，超时 1500 毫秒，置信度 0.7，fast 档）。`plugins/model/src/own_promise.rs` 在可见回复之后 `judge_turn` | 安静与否由一次小 JSON 分类决定，失败则放行。承诺 / 线索是否被这句话了结，另一次调用 | 分类本身是对的（不再用词表）。它串在入站前面，点名回合要先等这次判断，然后还可能在后面被间隔扔掉 | 保持模型判断、失败放行。点名且间隔明显未到时，不要为了一次注定改期的回合先跑安静分类和识图 |
| F12 | P3 | 两条群配速路径的间隔档不同 | 规划器：`group_reply_gap_secs_for` 三点名 / 接续 / 普通。Host 旧路径：`model/group.rs` `paced_group_reply_gap_secs` 只有点名和普通，接续用满 `reply_gap_secs`。账本是同一套 `reserve_group_chat_reply_slot` | Core 群切换默认开（`YUNXI_CORE_GROUP_CUTOVER` 默认 true）。群暂停、命令、不支持的消息仍走 Host | 同一条「接着说」在两条路径上要等的秒数不同 | 旧路径若还发送可见回复，间隔函数应调用和规划器相同的三档选择。否则在注释里写明 Host 路径不存在接续档 |
| F13 | P3 | 注释和热路径脱节 | `ambient_group_interjection_veto`、`silence_gate_plan`、`active_mind_no_output_plan` 在 `expression_proposal.is_some()` 时直接返回。`runtime/mod.rs` `appraise_expression` 对每条 `MessageReceived` 都给出 `Assessed`，并在 `plan` 之前挂上提案。测试 `ambient_group_turn_without_mind_intent_stays_observing` 明确要求提案越过这道否决。`GroupInterjectionConfig` 和 `bot.conf.toml` 仍写「Mind 判 silent 就只观察」 | 热路径上，未点名硬否决和张力硬静默不作用于已经进规划器的入站。旁听靠采样器；张力靠 `interjection_tension_*` 去缩采样概率 | 改配置的人会以为 Mind 或张力能拦住一句已经放进 Core 的话 | 改注释和配置说明，或者让否决真的发生在提案之前并删掉「提案越过否决」的测试。两套说法留一套 |

## 事故路径：「你猜」

生产配置：`addressed_reply_gap_secs = 60`，`reply_gap_secs = 150`。等待常量：

```7141:7163:plugins/model/src/yunxi/core_model.rs
/// 点名消息被回复间隔挡下时，最多等多久再答。
///
/// 只等"还差一点"的情况：点名档是 20 秒，所以 25 秒足够覆盖它加一点余量；
const CORE_ADDRESSED_GAP_MAX_WAIT_MS: u64 = 25_000;
fn addressed_gap_wait_ms(...) -> Option<u64> {
    if snapshot.replies_in_window >= snapshot.rate_limit {
        return None;
    }
    let remaining = snapshot.gap_remaining_ms?;
    (remaining > 0 && remaining <= max_wait_ms).then_some(remaining)
}
```

一条 `@` 或引用她的群消息（「你猜」属于这一类）实际顺序是：

1. `classify_group`：结构化 `@`、正文含「芸汐 / 云汐」、或带引用段，都不进旁听采样，直接 `Decide`。引用段在这里还没解析是不是回她；解析之后 `replies_to_agent` 同样算明确点名（`explicitly_addressed_group_message`）。
2. 注意：私聊、`replies_to_agent`、`addressed_to_agent` 都是 `MustHandle`（`crates/yunxi-core/src/perception/attention.rs`）。
3. 表达：`expression_authority` 对 `MustHandle` 给 `Protected`。含义是局部沉默也不能跳过模型复核（`crates/yunxi-core/src/executive/decision.rs`）。运行时把提案挂上 `PlannerInput`。
4. 基线：点名且允许可见回复时，`WorldEvent::baseline_disposition` 是 `Reply`（`executive/plan.rs`）。Mind 见到 `addressed_to_agent || replies_to_agent || explicit_request` 就带着这个基线返回，不去改成沉默（`mind/decision.rs`）。
5. `observe_mind_projection` 打 `Yunxi Mind decision`，此时处置仍是 `Reply`。
6. 未点名否决不适用。关系张力硬静默因已有提案也不跑。
7. 路由和可能的识图之后，`reserve_group_chat_reply_slot(gap=60)` 失败。剩余 42000 毫秒大于 25000，`addressed_gap_wait_ms` 得到 `None`。日志是 `Yunxi Core group reply paced … addressed=true gap_secs=60 gap_remaining_ms=… action=silent`，函数返回 `DecisionPlan::silent()`。

所以 Mind 的 Reply 是投影，不是已经写好的句子。聊天模型没有机会说「你猜」的下一句。频率未满时也一样扔：25 秒上限不看频率，只看剩余时间。频率满了同样扔，而且连 25 秒内的等待都不给。管理员点名是例外：间隔按 0，额度类是 `AddressedUncapped`。

被拒绝的占位不写时间戳（`model/group.rs` 约 2237 行）。这是该留的：否则一次拒绝会把「上次回复」刷成现在，后面的重试永远差 0 秒。

## 宿主否决 Core / Mind 的位置

这些都在 `yunxi-core` 外面，或者在宿主实现的 `ModelBackend::plan` 里面。Core 的类型系统把后者看成「模型返回了沉默」。

| 顺序 | 谁 | 作用在 | 点名 / 引用能否绕过 | 结果 |
| --- | --- | --- | --- | --- |
| 入站前 | `quiet_judge::judge_inbound_text` | 小模型判断是不是在让她别说 | 不能。判断的是这句话本身 | 高置信才写 overlay；超时和错误放行 |
| 入站 | `quiet_commitment::observe_inbound_text` | 已有安静账 | 提出请求的那一轮在 `acknowledge_once` 时可以回一句 | `stop_requested` → 基线 `Silent`，表达侧硬沉默 |
| 入站 | `classify_group` + `AmbientDecision` | 未点名 | 能。`@`、名字、引用段、显式条数不采样 | `budget_exhausted`、`decision_rate_limited`、`continuation_rate_limited`、`familiar_rate_limited`、`candidate_cooldown`、`not_sampled` 时整轮只观察，Mind 不跑 |
| 入站 | `model/group.rs` `suppress_repeat_direct_trigger`（`direct_rate_limit=6/60s`，冷却 120 秒） | 连发点名 | 这就是打在点名上的 | 消息在进 Core 前被丢掉 |
| 规划器内、生成前 | `reserve_group_chat_reply_slot` | 已经是 Reply / MustHandle 的群回合 | 不能。只是间隔从 150 换成 60；剩余大于 25 秒仍静默 | `DecisionPlan::silent()`，即本次事故 |
| 规划器内、生成前 | 同一函数，自主群 tick | 她自己的第二拍 | 不适用 | 用 150 秒档；失败时指令记 `Continue`，但群自主回合上限是 0，重试基本排不上 |
| 规划器内、生成前 | 租约 `ticket_superseded` | 任何正在规划的回合 | 不能 | 新消息顶掉旧回合，旧的沉默收尾 |
| 计划之后 | `apply_neuro_speak_gate` | 已经写出的 `Speak` | 视顾问规则 | 可拆掉发言 |
| 计划之后 | `apply_quiet_speak_gate` → `quiet_speak::apply_quiet_consult` | 已经写出的 `Speak` 和 `Continue` | 确认那一轮可以留一句；之后的人和群被静默 | 处置改成 `Silent`，`Continue` 降成 `Wait`。理由会盖过神经顾问 |

`budget_exhausted` 和点名间隔不是同一只钟。预检查看 `reply_gap_secs`（150）和未点名额度 `reply_rate_limit`（10 / 600 秒），不看点名档 60 秒，也不看点名额度 30。点名消息不走这个预检查，所以事故日志是 `group reply paced` 而不是 `budget_exhausted`。未点名的「接着说」则会在 150 秒内一直 `budget_exhausted`，接续豁免到不了。

Core 内部还有时钟，但入站点名大多不吃它们：执行器的表达冷却默认 15 分钟，注释写明入站不走冷却和负载，只留配额和落点。主动开口才叠宿主全局冷却、日上限和 `minimum_salience`。未闭合事项最多把注意抬到 `Attend`，不会抬到 `MustHandle`。这是边界，应该留。

## 已经做对、应该留的

- **点名和旁听分开。** `MustHandle` 只给私聊、点名、引用、明确请求、纠正、停止。未闭合和念头不能把自己抬成必须回复。这避免「脑子里有事就每句都回」。
- **接续不是「必须回」。** `reply_expected_for_incoming` 排除 `continuation_to_agent`，避免她对「好」也回「嗯，那就好」。事故不在这条，在点名那条被间隔扔掉。
- **表达提案越过宿主的未点名硬否决是有意的。** 测试写明：有提案就要进一次模型复核。旁听不该再加一道 Mind 词表。要收的是采样器和间隔，不是把这道越过删掉。
- **拒绝占位不刷新时间戳。** 否则点名重试会永久差 0 秒。
- **管理员点名不等间隔、不占普通额度。** 防刷屏靠未点名额度和采样，不靠丢掉明确指令。
- **安静不用词表。** `quiet_judge` 失败放行；`acknowledge_once` 允许把「好，那我先不说」说完。这是用户要求的边界，不是节奏钟。
- **立场冲突的词表已撤。** `explicitly_opposes` 恒为 false。工具是否需要，走 `MessageUnderstanding`，不走旧的词表闸。
- **私聊续聊不再要求句尾是问句**（2026-09-27）。群聊还要求，而且群自主回合数是 0，所以这条放开在群里没有出口。
- **群口气和私聊陪伴人格分开。** `GROUP_CHAT_IDENTITY` 写明不是客服。问题是私聊和 Core 回合契约仍把「说完就停、默认一条」叠了三遍。
- **气泡协议在。** `[[BUBBLE]]`、最多 3 条、两行短句可拆。缺的是提示词和 `Wait` 允许她用，不是再发明一种分条格式。
- **回复前的读和打字延迟**（`model/reply_pacing.rs`）是发出去之后的停顿，带抖动，关掉就是 0。它不丢弃已经决定的回复。和 `group reply paced` 的硬静默不是一类东西，不要为了「去时钟」把它删掉。

## 建议的改动顺序

每一步都应该能单独上线，并且不把「每句都接」放回来。

1. **只修点名 / 引用的丢弃（F1）。** 频率未满且只差间隔时，改期到点名档结束，而不是 `action=silent`。上限用 `effective_addressed_reply_gap_secs`，删掉「20 秒」注释。改期若仍 `sleep` 在规划器里，醒来先查租约；更稳的是记下这条入站，到点再开一轮，避免工人空等、也避免旧回合在新消息之后发出去。不要放宽 `reply_rate_limit` / `addressed_reply_rate_limit`。
2. **占位检查前移（F10）。** 已经知道要改期或拒绝时，跳过上下文和识图。和上一步同一块代码，但可以后提交。
3. **把四只钟对齐（F2、F4），先改预检查的比较对象，再动配置数字。** `group_reply_budget_available_now` 对「焦点内的下一条」不要用 150 秒。焦点寿命、接续窗口、接续间隔三者要满足：窗口开着时她至少有机会说一句。未点名、无焦点的插话继续用 150 秒和 15% 采样。群里的补句用单独的短档和 `group_max_turns` 至少为 1，不要和插话共用水位。
4. **私聊同轮短气泡（F3、F6）。** 从提示词里撤掉重复的「默认一条、说完就停」，留下气泡规则和「不要为了留人而追问」。`Wait` 仍是默认，避免自言自语；同轮的第二条不算自主回合，不吃 30 秒空闲。
5. **让注释和热路径一致（F5、F13）。** 在 `ambient_requires_mind_intent` 和张力硬静默的说明里写上：入站一旦带了表达提案，这两道不运行；旁听由采样器收。决策账本里给 F1 的静默一个专门理由，方便和「她选择不说」分开。
6. **再考虑自己的活动（F8、F9）。** 用现有未闭合线索或承诺当「我还在做这件事」，只让它影响旁听和主动开口，不让它压过点名。这一步依赖前面的钟已经不再互相否定，否则新状态会被 150 秒间隔吃掉。

不建议的第一步：把 `continuation_reply_gap_secs` 调回 0、把 `response_probability_percent` 拉高、或关掉 `ambient_requires_mind_intent`。前者会回到逐条接；后两者在热路径上要么打在采样器外面、要么根本不运行。

## 决策链路（入站群消息）

```text
QQ 入站
  → quiet_judge（可写安静 overlay）
  → classify_group
       点名 / 引用 / 显式条数 → Decide
       否则 → 采样（先 150 秒 budget，再接续 / 骰子 / 冷却）
            不放行 → 只观察，Core 规划器不跑
  → Attention（点名 = MustHandle）
  → Expression 提案（入站必挂）+ Protected / Ordinary
  → Mind 投影并打日志（点名保持 Reply）
  → 未点名硬否决、张力硬静默：有提案则跳过
  → 上下文、识图
  → reserve_group_chat_reply_slot
       失败且点名剩余 ≤ 25 秒 → sleep 再试
       否则 → DecisionPlan::silent（group reply paced）
       成功 → 聊天模型 → 气泡
  → neuro 闸 → quiet_speak 闸 → 投递
  → 可见回复之后默认 Wait；私聊短且完整才可能 30 秒后续聊
```

## 复杂度，不是文风

- 点名回合在被间隔否决前串行做了：安静分类、Mind 快照、会话路由、上下文、有时还有识图。否决与这些无关，只依赖群 id 和上次可见回复的时间，本可以更早。
- `ambient_requires_mind_intent`、`silence_gate_plan` 在热路径上是死的，测试却仍描述它们会静默未点名入站（在没有提案的夹具里为真，在运行时为假）。读代码的人会以为有两道安全闸。
- 间隔的有效值有三套：结构体默认（普通 90、点名 60、接续 0）、生产 TOML（150 / 60 / 120）、以及 Host 旧路径（没有接续档）。`effective_*` 在「接续大于普通」或「点名为 0 或大于普通」时退回普通档。生产 120 ≤ 150、60 ≤ 150，所以退回没发生；套反来自数字本身的大小关系，不是 `effective_*` 的钳制。
- 群 60 token、私聊续聊 160 字、气泡上限 3、口气要求 5–25 字，四套长度同时生效。没有一处回答「这一轮她想说几句」。
