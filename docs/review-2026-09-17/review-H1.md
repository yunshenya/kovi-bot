# 分片 H1 评审报告：core ↔ 宿主 的适配层

**基线**：工作区 HEAD `664bcdb`（`664bcdbee5079620e448a8fc12840416782f6236`，工作树干净）。
**逐行读过的文件**：`plugins/model/src/yunxi/bridge.rs`（7261 行，含 4733-7261 的测试段）、
`yunxi/mod.rs`（2383）、`yunxi/delivery.rs`（2667，含测试）、`yunxi/host_mediums.rs`（134）、
`yunxi/autonomous.rs`（1195，含测试）。为判断第一判据还读了 core 侧的
`crates/yunxi-core/src/{event,action,proactive}.rs` 与 `apps/yunxi-cli/src/lib.rs` 的相关段。
**工具层**：`cargo fmt`/`clippy` 由父 agent 跑过，本文不报格式/lint。

---

## 1. 第一判据：core 纯度

### [high] `SpeakMedium::HostDeclared` 这个通用抽象被 QQ 的语音/唱歌/表情包整条绕过；主路径是 `MessageContent` 的硬编码字段（判据 P4）
- 位置：`plugins/model/src/yunxi/host_mediums.rs:25-44`、`plugins/model/src/yunxi/delivery.rs:1601`、`plugins/model/src/proactive_chat/mod.rs:541-562`；对照 core 的抽象定义 `crates/yunxi-core/src/action.rs:264-311`
- 判据：P4
- 证据链：
  1) core 提供的通用媒介抽象只有两个变体：`SpeakMedium::Message`（默认）与 `SpeakMedium::HostDeclared(HostMedium{name, rings_peer, speech_only})`（`crates/yunxi-core/src/action.rs:264-311`，`HostMedium` 定义在 `:322-379`）。
  2) 宿主侧**唯一**的 `HostDeclared` 使用者是"打电话"：`host_mediums.rs:25` 定义 `QQ_CALL_MEDIUM_NAME = "qq.call"`，`:32-36` 用 `HostMedium::new("qq.call", true, true)` 构造；生产构造点只有 `proactive_chat/mod.rs:561`（`reach_out_medium()` 在"该打且能打"时返回它，`mod.rs:541-562`），生产分派点只有 `delivery.rs:1601`（`host_mediums::is_call(&speak.medium)` → `place_reach_out_call`）。全仓 `qq_call_medium()` 的调用者只有 `proactive_chat/mod.rs:561` 与 `host_mediums.rs` 自己的单测（`grep -rn "qq_call_medium"`）。
  3) 而 QQ 的**语音/唱歌/表情包**完全不走这条轴：`[[VOICE]]`/`[[SING x]]`/`[[STICKER x]]` 由宿主提示词教模型写（`yunxi/core_model.rs:186-187` 的 `CORE_SING_INSTRUCTION`/`CORE_VOICE_INSTRUCTION`、`:142-146` 的常量），由 `core_model.rs:1687-1724 split_core_delivery_markers` 解析成 `CoreDeliveryMarkers{voice,sing,sticker}`（`:1674-1679`），再在 `:5067-5074` 直接构造成 `MessageContent::{sing,voice,sticker}`，最后在 `delivery.rs:693-732 / 1657-1693 / 1724-1758` 消费。整条链路里 `SpeakMedium` 始终是默认的 `Message`（core_model.rs 里 `SpeakMedium::Message` 只有两处显式出现：`:5092` 的主动触达、`proactive_chat/mod.rs:548/559` 的回退）。
  4) 所以**主路径是 `MessageContent` 的三个硬编码字段**；`HostDeclared` 只覆盖"会响的通话"这一件事。抽象在 core 里存在且有自己的判据测试（`host_mediums.rs:56-133`），但最常用的三个宿主通道没有接进去。
- 触发条件：任何一次"她发语音/唱歌/贴表情包"的回合（生产默认开启，配置 `[qq_voice]`/`[qq_sing]`/素材库决定可达性）。与通话无关。
- 后果：core 的公共 API 继续为"素材库按 label 取图""旋律模板目录"这两个只有 QQ 才有的东西开字段（见下一条），而 core 已有的通用媒介轴只被一条能力用到；第二个宿主（`apps/yunxi-cli`）要么照抄一套 QQ 语义的字段，要么像现在这样整段忽略——这正是"core 里含单个 host 的兼容"的直接后果。
- 建议修法：把语音/唱歌/表情包改成宿主声明的媒介（或把它们降为宿主侧的 `Act` 工具/投递提示），`MessageContent` 只保留 core 真正理解的正文与附件；`HostMedium` 的属性据此扩展（如"可承载素材引用"），宿主声明通道与选材方式。
- 置信度：已复核

### [high] core 的 `MessageContent` 为宿主 marker 协议专门开了 `voice`/`sing`/`sticker` 三个字段，字段文档本身就是 P3 式"兼容单个宿主"的措辞（判据 P1 + P3）
- 位置：`crates/yunxi-core/src/event.rs:263-294`（字段与文档）、`:20` + `:602-617`（标签校验）、`:383-409`（`history_text`）、`:432-435`（校验入口）；`crates/yunxi-core/src/action.rs:245-263`（为这套做法写的理由）、`:1003`（错误文案）、`crates/yunxi-core/src/proactive.rs:770-792`（core 按这两个字段做判断）
- 判据：P3（并含 P1 词汇泄漏）
- 证据链：
  1) `event.rs:263-294`：`MessageContent` 除 `text`/`attachments` 外有 `voice: bool`、`sing: Option<String>`、`sticker: Option<String>`。字段文档逐句是"单个宿主兼容"的形态：
     - `voice` 的 `:269-273`："A host **without a voice channel** simply ignores the hint and sends `text`, so the flag stays optional and **backwards compatible**"；
     - `sing` 的 `:276-280`："Only set when the host has a singing channel *and* advertised the template"；
     - `sticker` 的 `:283-291`："attach a sticker from the host's **own asset library**, identified by its **label**"…"A host without a sticker library ignores the hint…so the field stays optional and **backwards compatible**"。
     `sing`/`sticker` 的语义（旋律模板目录、按 label 取图的素材库）换一个宿主**不成立**：`apps/yunxi-cli` 既没有模板目录也没有标签素材库（全仓 `MessageContent::text` 之外 CLI 一次都没碰过这三个字段，`apps/yunxi-cli/src/lib.rs:90/158/177/204/569/1031`）。
  2) core 把这两个字段当自己的领域知识用，不只是透传：`:383-409 history_text()` 为它们产出 `[唱歌]`/`[语音]`/`[表情包]` 前缀并写进核心历史与长期记忆（消费点 `working_state.rs:129-133`、`driver.rs:154`）；`:602-617 validate_sticker_label` + `:20 MAX_STICKER_LABEL_CHARS = 64` 为"标签"定形状；`proactive.rs:785-792` 用 `message.sticker_label().is_some() || message.is_sing()` 做媒介与内容的配合判断，错误变体还叫 `CallRequiresSpeech`（见下一条）。
  3) `action.rs:245-263` 是把这个决定写成理由的地方："A voice message, a sticker or a song are not different *media* at this layer: they ride inside `MessageContent` as the marker protocol the host already parses (`[[VOICE]]` / `[[SING]]` / `[[STICKER]]`, 台账 §6.6)"。**理由本身承认这套字段是为宿主已有的 marker 协议保留的载体**；台账 §1.2.2（`docs/core-abstractions-ledger.md:149-151`）也把它们列为"Core 有全套 typed 知识"的论据，而 §15.2（`:1436-1438`）把它们归入"保留的 `#[serde(default)]`"。同一份台账 §1.2.2 用**相反**的论证把 `Call` 从 `SpeakMedium` 里删掉（"Core 生产代码从不构造它"）：这三条同样从不被 Core 构造（`grep SpeakMedium::` 与 `MessageContent::` 的生产构造点全在宿主），判据应用得不一致。
  4) 代价已经出现：同一条标签规则写了两遍——宿主解析侧 `core_model.rs:1727-1736 normalize_core_sticker_label`（非空、单行、≤`MAX_STICKER_LABEL_CHARS`、无控制字符）与 core 校验侧 `event.rs:602-617`（同一组判据）各一份；同一份宿主语法还被解析两次（`core_model.rs:1687-1724` 只认前导标记 vs `:1742-1769` 删除任意位置标记，模板字符集/标签规则各写一遍）。
- 触发条件：任何一次 `[[SING x]]`/`[[STICKER x]]`/`[[VOICE]]` 回合；以及任何新宿主接入 core 时（必须自己决定这三个字段怎么处理）。
- 后果：core 的公共领域类型带着 QQ 的通道语义与一个文本 marker 协议的形状；第二个宿主行为必然与第一个不同（忽略 or 误发），且 core 侧新增/修订这条语音-唱歌-表情规则时必须同时改宿主解析器（两处 spelling 会漂移——`sticker` 那条已经在两处各写了一份边界）。
- 建议修法：把三个字段从 core 的 `MessageContent` 移出（宿主侧承载"怎么投递"的提示，或走宿主声明的媒介/工具）；core 若要保留"这条内容带/不带可发声素材"的抽象，用属性而不是 `sing`/`sticker` 这种渠道名。
- 置信度：已复核

### [low] core 公开错误变体以宿主媒介"Call"命名，与同一条件的兄弟变体不同名（判据 P1）
- 位置：`crates/yunxi-core/src/proactive.rs:770-771`（`CallRequiresSpeech`）、`:783-793`（按 `medium.is_speech_only()` 判，函数自己的文档说"Core 不认识'电话'"）；对照 `crates/yunxi-core/src/action.rs:1003`（同一条件的兄弟变体叫 `SpeechOnlyMediumRequiresSpeech`，`crates/yunxi-core/src/action.rs:1000-1003`）
- 判据：P1
- 证据链：
  1) `proactive.rs:783-793` 的判据完全按宿主声明的**属性**（`medium.is_speech_only()` + `sticker_label`/`is_sing`），注释（`:781-784`）明确写"Core 不认识'电话'"。
  2) 但它返回的错误变体名是 `CallRequiresSpeech`（`:770-771`），消息文案是 "a speech-only medium cannot carry attachments, **stickers or singing**"；同一条件在动作路径上是 `ActionValidationError::SpeechOnlyMediumRequiresSpeech`（`action.rs:1003`）。一个概念两个拼写，且其中一个拼的是宿主概念。
  3) 生产使用点：`proactive.rs:792`（构造）+ `action.rs:1161/1418`（测试断言），即它是对外可见的错误分类。
- 触发条件：任何"只能出声的媒介 + 图/表情/唱歌"的动作被拒时，调用方从错误分类里看到宿主词汇。
- 后果：换宿主后这个变体名不再成立（没有"Call"）；错误分类是 core 的公共 API，按 `CallRequiresSpeech` 分支的下游代码与 core 的"媒介属性"模型对不上。
- 建议修法：改名为 `SpeechOnlyMediumRequiresSpeech` 一类的属性名，与 `action.rs:1003` 收敛成一个拼写。
- 置信度：已复核

---

## 2. 真实缺陷

### [critical] 重报（仍存在，已验证）群级擦除的"相处结论"清理仍是 no-op，并把刚删掉的群会话行重建
- 位置：`plugins/model/src/yunxi/mod.rs:1608-1632`（`delete_qq_group_domain_data`）、`:1591-1604`（`conversation_ids_for_group`）、`plugins/model/src/yunxi/identity_store.rs:2167-2191` → `:2009-2054`（`resolve_conversation` 在映射缺失时 INSERT 新行）
- 判据：BUG
- 证据链（对照上一轮 `docs/code-review-2026-09-16-full-tree.md` C5，逐行重读当前 HEAD）：
  1) `mod.rs:1613-1616` **先**调 `store.delete_qq_group_domain_data(group_id)`（`identity_store.rs:1144` 起，硬删该群的 `yunxi_external_conversations` 与 `yunxi_conversations` 行）。
  2) `mod.rs:1619-1621` **之后**才调 `conversation_ids_for_group(group_id)`；该函数（`:1594-1604`）走 `store.resolve_conversation(&external)`。
  3) `identity_store.rs:2167-2191 resolve_conversation` → `:2017-2047` 查不到映射后，`:2049-2054` `INSERT INTO yunxi_conversations` + 插入新 external mapping，返回**新 UUID**（不是报错）。
  4) 于是 `notes.delete_conversations(&[新 UUID])`（`relation_note_store.rs:388-401`，键 `conversation:<uuid>`）**一条也删不到**——旧作用域下的群相处结论全部留在库里；失败分支仍是空 `Ok(_) => {}`（`mod.rs:1627`），无日志。
  5) 顺序与现成的正确值都在手边却没接上：`plugins/model/src/model/group.rs:1598-1614` 建立屏障后已经把**正确的** `collision`/会话 id 取出来了（`core_erasure.conversation_ids()`，`:1614`），`mod.rs` 却重新去解析一次。
- 触发条件：任何一次 `#删除本群数据`（`model/group.rs:1643` 是唯一调用点，生产可达）。
- 后果：① 隐私——群级"她怎么看这个群/这些人"的结论在用户收到"已删除"回执之后仍留在库里（且不会被新会话读到，等于既没删也没人再清理）；② 回执（`group.rs:1656-1662`）与实际不符；③ 刚被删除的 canonical conversation 被重建，抵消 `identity_store.rs:1141-1143` 注释声明的安全前提（"删掉 canonical conversation 才能让跨进程在途发送的 existence revalidation 失败"）。
- 建议修法：把 `relation_note_store` 的群级删除改用屏障已返回的 `GroupDataErasure::conversation_ids()`（或把 `conversation_ids_for_group` 换成只读不建的 `qq_group_conversation_id`，`identity_store.rs:1116-1139`），并在删不到时按"擦除未完成"返回 Err 或至少 WARN。
- 置信度：已复核

### [high] 重报（仍存在，已验证）人级擦除不清进程内熟悉度/好感缓存，也不清该人所在群的近因窗口；缓存读路径又不校验 TTL
- 位置：`plugins/model/src/yunxi/bridge.rs:343-364`（`FamiliarityCache`，无 remove/clear API；`warmth()` 不看时间戳）、`:371-381`（`admits_sampling`）、`:1685-1692`（消费点）、`:1820-1881`（`begin_user_data_erasure`）、`:2996-3015`（擦除清理点，清 references/routes/私聊上下文/executive，**不碰** `self.familiarity`）、`:1929-1931`（只有群擦除会 `ambient_attention.clear`）
- 判据：BUG
- 证据链：
  1) `bridge.rs:343-360 record()` 是唯一写入口（由 ingress worker 按 TTL 异步刷新，`:4029-4054`）；`FamiliarityCache` 没有 `remove`/`clear`/`forget`（全文件 grep：`familiarity` 只出现在定义、`record`、`warmth`、`admits_sampling`、构造、消费）。
  2) `warmth()`（`:362-364`）直接返回 `entries` 里的值，**不比较** `Instant`；`FAMILIARITY_CACHE_TTL`（`:92`）只在 `should_refresh()`（`:344-348`）里用于决定"要不要重查"。所以被删者的条目可以永久留存，且在没有新消息触发刷新的情况下一直生效。
  3) 消费点 `should_request_ambient_attention`（`:1685-1706`）在 `familiar_admit_enabled` 且 `admits_sampling` 为真时，让该 QQ 号的未点名群消息**确定性**进入语义评估（绕开随机采样与长度门槛）；`classify_group`（`:1562-1603`）在 `enqueue` 之前就跑，`blocked_users` 的门（`:1448`、`:1710`）在它之后。
  4) 擦除路径 `begin_data_erasure_at_ingress_barrier`（`:2933-3052`）清了 `references`（`:3001`）、私聊上下文与路由（`:3002-3015`）、executive scopes（`:3016-3035`）、`routes`（`:3036-3040`），唯独没有 familiarity；`CoreBridge.familiarity` 在 `begin_user_data_erasure`（`:1820-1881`）里也没被碰。
  5) 同一缺口还有半边：`AmbientAttentionRegistry.recent_messages`（每群 ≤12 条未点名消息**原文**，`:105-119`）只在群擦除时 `clear(group_id)`（`:1929-1931`）；人级擦除后，该人最近的发言仍留在相关群的 gate 里参与软注意力相关度计算（`:266-272`）。
- 触发条件：对某人执行 `#删除我的数据` 之后，该 QQ 号（或换号后仍映到同一 person）在群里发未点名消息；或群擦除后其他群成员的原文仍在 gate 中。
- 后果：擦除后的未点名放行判据仍读被删者的旧值（绕开随机采样与长度门槛，等于多说话/多烧模型额度）；群近因窗口里残留被删者原文文本，属擦除不彻底（`docs/privacy.md` 的删除承诺与实际不符）。
- 建议修法：给 `FamiliarityCache` 加 `forget(&[i64])` 并在人级擦除里按 `blocked_user_ids` 调用；`warmth`/`admits_sampling` 读时校验 TTL；人级擦除时清相关群的 gate（或把 gate 的键改为 person_id）。
- 置信度：已复核

### [medium] 重报（仍存在，已验证）`autonomous.rs` 在持有 `REGISTRY`（std Mutex）时读全局配置，配置缺失即 panic → 锁毒化后自主续聊与 claim fencing 全部静默停摆
- 位置：`plugins/model/src/yunxi/autonomous.rs:274-277`（持锁）→ `:481-507 autonomy_policy()` → `:486 crate::config::get()`（`plugins/model/src/config/mod.rs:851-853` 的 `.expect("Failed to get current config")`）；同一路径还有 `:445-449 finish_claim`、`:472-476 finish_claim_token`、`:585-589`（测试）；12 处把锁失败静默吞掉的生产点：`:166/:210/:242/:274/:362/:375/:389/:405/:417/:437/:463/:528`
- 判据：BUG
- 证据链：
  1) 上一轮 finding 的前半已修：`claim_due_with_context` 现在**先**算 `in_flight_timeout`（`:271-273`，注释也写明"Compute this before taking the registry lock"），再取锁（`:274`）。这一半进"已确认不是问题"。
  2) 但 `:277 let policy = autonomy_policy(config);` 仍在锁内，而 `autonomy_policy`（`:481-507`）第一句就 `crate::config::get().group_interjection().reply_gap_secs()`（`:486`）；`finish_claim`/`finish_claim_token` 同样在锁内调用它（`:445-449`、`:472-476`）。`config::get()` 走 `ModelConfig::get_current().expect(...)`（`config/mod.rs:851-853`），配置尚不可用时 panic。
  3) 在 std `Mutex` 持有期间 panic = 锁毒化。此后全部 12 个生产调用点都是 `let Ok(...) = REGISTRY.lock() else { return ... }` / `.ok()`（`:166/:210/:242/:274/:362/:375/:389/:405/:417/:437/:463/:528`），一律静默返回：`observe_inbound_from_person`（`:140-204`）不再登记、`claim_due_with_context`（`:263-351`）不再发放、`claim_is_current`（`:388-399`）恒 false（`should_process` 因此对自主 tick 恒 false，`bridge.rs:3540-3544`）。
  4) 这些路径都不写日志、不进健康检查（对比 `:1059-1062` 上一轮已记录同一族问题：`observe_inbound`/`claim_due`/`claim_is_current` 全变 no-op）。
- 触发条件：`REGISTRY` 被毒化（配置在首次 `config::get()` 时不可用，或任何在锁内 panic 的路径），此后进程继续运行。
- 后果：自主续聊整条链路永久静默停摆，token fencing 失效（旧 tick 可能被当成当前），而外部只看到"她不再续聊"，没有任何告警。
- 建议修法：把 `autonomy_policy` 的配置读取移到取锁之前（`config` 已经是参数，缺的只是 `group_interjection().reply_gap_secs()`，可作为入参传入），锁内只做纯计算；把 12 处静默 `lock()` 失败改成至少一次 WARN + 计数。
- 置信度：已复核

### [low] Kovi 宿主的"无 claim token"兼容分支在 Kovi 进程内不可达（死代码/兼容垫片）；core 的字段文档把"第二种宿主"写成了"旧宿主"
- 位置：`plugins/model/src/yunxi/bridge.rs:3398-3409`（`release_autonomous_claim_for_event` 的 else 分支）、`:3411-3420`（`retry_...`）、`:3422-3432`（`autonomous_claim_is_current_for_event` 的不校验分支）、`:3757-3789`（两处 `else`），以及 `plugins/model/src/yunxi/autonomous.rs:359-369 release_claim`、`:401-413 retry_claim`、`:428-452 finish_claim`（注释自称 "Compatibility wrapper for callers that only need the conversation ID"）；对照 `crates/yunxi-core/src/event.rs:840-849`（`claim_token: Option<u64>` + 文档 "Older hosts may omit it"）与 `:1415-1428`、`:1859-1863`
- 判据：BUG（死代码/兼容垫片；**不是** P3，理由见证据链 3）
- 证据链：
  1) Kovi 侧**唯一**的 tick 构造点是 `bridge.rs:1275-1296 submit_autonomous_conversation_tick`，它恒定 `claim_token: Some(claim_token)`（`:1291`）；`AutonomousConversationTick` 在 core 里没有任何生产构造点（core 内只有 `attention.rs`/`driver.rs` 的匹配与测试），tick 也不落盘（上一轮 §15.1 已核过：唯一持久化 `EventType` 的列是 `yunxi_expectations.expected_event`，不含载荷）。所以 `bridge.rs` 里"token 为 None"的四条 else 分支与 `autonomous.rs` 的三个非 token 包装函数在 Kovi 进程内不可达（生产调用者只有这四处，`grep` 已核）。
  2) `#[allow(dead_code)]` 挂在 `autonomous.rs:354`（`claim_due`）等处，说明作者知道它们只有测试用；但 `release_claim`/`retry_claim`/`finish_claim` 没有该注解，靠这几条不可达分支"保命"。
  3) **判据澄清（避免误报 P3）**：core 的 `claim_token: Option<u64>` 本身不是"单个 host 的兼容"——第二个宿主 `apps/yunxi-cli` 确实传 `None`（`apps/yunxi-cli/src/lib.rs:651-655`），该字段对它是活的。可报的是 core 的文档把它描述成"Older hosts may omit it"（`event.rs:845`，实际是"没有 token fencing 的宿主可以不传"），以及 Kovi 死掉的兼容分支。core 的校验（`event.rs:1415-1428`）与测试 `autonomous_tick_routing_context_is_backward_compatible_and_bounded`（`:1860-1863`，断言空载荷 `{}` 可反序列化）把这种模糊固化了。
- 触发条件：不触发（正是问题）；只有在有人给 Kovi 的 tick 去掉 token 时才会走到。
- 后果：`bridge.rs`/`autonomous.rs` 各留一份永不执行的兼容路径与措辞错误的文档，读者会以为存在"旧宿主"这一部署形态（本仓宿主与 core 同二进制同发）。
- 建议修法：删掉 Kovi 侧的非 token 分支与包装函数（测试改用 token 版本），把 core 的字段文档改成"没有自身 fencing 的宿主可以不传"。
- 置信度：已复核

### [low] 重报（仍存在，已验证）"确定被平台拒绝"的两条早退不给投递台账做终态迁移（原 §14.4）
- 位置：`plugins/model/src/yunxi/delivery.rs:1002-1020`（`is_group_send_denied` 与 `qq_rejection_looks_muted` 两条 `return Err`），兜底见 `plugins/model/src/yunxi/delivery_ledger.rs` 的 `status='unknown'` 回写
- 判据：BUG
- 证据链：`:1003-1009` 与 `:1010-1020` 两条分支都直接 `return Err(...)`，既没有 `durable_committed.mark_failed()`（对照同一函数里 `:1034-1043` 的确定失败分支，两者都调），也没有 `committed.mark_failed()`；于是该幂等键在台账里停在 `Committed`，被兜底任务记成 `unknown`（上一轮 `docs/code-review-2026-09-16-full-tree.md:1446-1448` 已报同一形态）。
- 触发条件：一次真实发送被 QQ 侧判为禁言/风控（`retcode=1200`、`EventChecker Failed`、`sendMsg status=failed`）或被本地 `send_guard` 退避跳过。
- 后果：审计语义错（"确定被拒"记成"结果未知"），且该行成为永久重放屏障；同一键的后续尝试只能拿到 `DeliveryIndeterminate`。
- 建议修法：这两条早退补 `mark_failed`（本地退避跳过那条按"未发出"记 Failed；QQ 拒绝那条记为平台拒绝的具体类别）。
- 置信度：已复核

---

## 3. 已复核仍在、但上一轮已报过（不重复展开，仅给当前行号）

- `bridge.rs:4382-4448 submit_message_collisions` 取消不安全：`take_message_collisions`（`:4387`）是破坏性 drain，只在显式错误分支 restore（`:4428-4437`）；它在 `resolve_and_submit_inner` 内被调用（`:4311`），而整个 `resolve_and_submit_inner` 被 `CORE_INGRESS_PROCESSING_TIMEOUT`（`:2571-2584`）包裹，超时 drop future 即永久丢失 `MessageCollisionDetected`。原 §12.1 medium。
- 死代码（原 §8）：`bridge.rs:999 start_with_open_loops`、`:1325 enqueue_group`、`:1367 enqueue_private` 仍带 `#[allow(dead_code)]` 且无生产调用者（生产走 `:1342/1382/1402` 的 reliably/continuation 版本，`lib.rs:562` 用 `start_with_open_loops_and_actions`）；`bridge.rs:3872 resolve_and_submit` 仍只被测试调用（生产直接调 `resolve_and_submit_inner`）。
- `bridge.rs:4645-4647 text_mentions_agent` 仍是纯子串 `contains("芸汐"/"云汐")`（原 §4 low 与 `group.rs` 同口径两处要一起改）。
- `yunxi/mod.rs:2243-2254` 的测试文档注释仍描述旧实现（"`if world_model_store().is_some() && let Ok(rows) = ...`"），而实现已改成独立事务 + 显式错误分支（原 §7.8，含"CI 在跑它"的错误说法）。

## 已确认不是问题

- **C5 之外，群擦除的主体路径本身是完整的**：`model/group.rs:1598-1690` 的屏障 → Mind 删除 → sticker/reminder/agent_goal → Core 身份/路由删除 → `core_erasure.finish()` 顺序正确，且屏障 id 在 `group.rs:1614` 已取到（这正是 C5 的修法入口，价值确认）。
- **`user_data_erasure`/`group_data_erasure` 的 fail-closed 语义**：ack 丢失 / Core 屏障已建立后失败都保持两侧入口关闭（`bridge.rs:1864-1871`、`:1952-1956`、`:2792-2798`、`:2872-2875`、`:2997-3000`），并有测试钉住（`:6194-6263`）。不是静默失败。
- **`MessageReferenceCache` / `IngressRouteTracker` / `AmbientAttentionRegistry` / `FamiliarityCache` 的容量与淘汰**：都有上限与淘汰（`bridge.rs:2401-2451`、`:2467-2530`、`:156-178`、`:343-360`），且 `FamiliarityCache` 的容量测试在位（`:5663-5701`）。**唯一的缺口是擦除**（见上），不是无界增长。
- **`ActionCommandControl` 的取消协议**：`claim/cancel_pending/finish` 的 CAS 语义与"命令已入 FIFO → 取消只能报 indeterminate"的判据自洽（`bridge.rs:436-494`、`:622-682`），`dispatch_action_with_timeout` 依赖 arbiter 保留幂等预留，重放会拿到 `Duplicate`（测试 `:5038-5088`）。不是重复发送面。
- **`resolve_and_submit_inner` 的 admission 所有权**：`IngressAdmissionGuard`（`:3334-3383`）在注册上下文/提交被接受时 `disarm`，其余路径 drop 时 spawn `discard_incoming` + `abandon_incoming`（`:4087-4092`、`:4193-4232`、`:4296-4310`），覆盖错误与超时两条路。未发现双释放/漏释放。
- **`ChannelAdapter::capabilities` 里 `ActionCapability::Speak` 声明了两次**（`delivery.rs:1523-1527`）：是复制粘贴痕迹，但 `EnvironmentCapabilities::new`（`crates/yunxi-core/src/arbiter.rs:305-312`）只做 collect，消费者 `supports`/`effect_of` 是存在性查询，重复不影响授权、序列化或去重判定（`with_action` 才去重，此处没走它）。属无害笔误，不升级为 finding。
- **`sticker_segment_for` / `speech_message_for` / `missing_sticker_fallback` 的降级方向**（`delivery.rs:693-732`、`:1657-1758`）：语音/唱歌/表情任一不可用都退回文字或"只发表情时补一句兜底"，不会把整条回复丢掉；有测试（`:2024-2060`、`:2306-2461`）。这是正确的失败方向，不是缺陷（缺陷在于这些字段为什么在 core，见 §1）。
- **`host_mediums.rs:42-44 is_call` 按宿主自己的媒介名分派**（而不是按 core 的 `rings_peer`，`delivery.rs:1591-1603`）：与台账 §1.2.2 的判断一致，避免新增"会响但走另一条路"的媒介误入拨号通道。不是问题。
- **`core_model.rs:1727-1736` 与 core `event.rs:602-617` 的标签规则当前逐条等价**（非空、无控制字符、≤64 字符）：当前**实现相同**，所以不是"已经在漂移"，而是"同一规则两份 spelling"的结构风险（已在 §1 记入证据链 4，未另开 finding）。
- **CLI 的 `MessageContent::text` 用法**（`apps/yunxi-cli/src/lib.rs:90/158/177/204/569/1031`）：离线宿主只用纯文本是它的选择，不构成 P6（没有"做不到"的硬证据），但它正是 §1 第 2 条"hosts without X ignore the hint"的活样本。
