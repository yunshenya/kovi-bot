# 分片：world-model

**覆盖**（逐文件读全文，行段为当前 HEAD `536ee99`）：

- `crates/yunxi-core/src/world_model/mod.rs` 1–1046（生产码全文）+ 1048–1900（测试全文）
- `crates/yunxi-core/src/world_model/snapshot.rs` 1–1209（全文）
- `crates/yunxi-core/src/world_model/observation.rs` 1–1023（全文）
- `crates/yunxi-core/src/world_model/entity.rs` 1–776（全文）
- `crates/yunxi-core/src/world_model/situation.rs` 1–895（全文）
- `crates/yunxi-core/src/world_model/environment.rs` 1–720（全文）
- `crates/yunxi-core/src/world_model/causal.rs` 1–679（全文）
- `crates/yunxi-core/src/world_model/prediction.rs` 1–562（全文）
- `crates/yunxi-core/src/world_model/expectation.rs` 1–512（全文）
- `crates/yunxi-core/src/world_model/social_scene.rs` 1–477（全文）
- `crates/yunxi-core/src/world_model/temporal.rs` 1–458（全文）
- `crates/yunxi-core/src/world_model/update.rs` 1–169（全文）
- `crates/yunxi-core/src/world_model/ids.rs` 1–12（全文）
- `crates/yunxi-core/src/world_model/common.rs` 1–197（全文）
- `crates/yunxi-core/src/world_model/simulation.rs` 1–559（全文；分片清单写成 15 个文件但目录里是 16 个，这个未在清单里，一并读了）
- 交叉取证（只读，用于判定生产可达性）：`plugins/model/src/yunxi/world_model.rs`（全文扫过，重点 60–232、266–420、600–830、1320–1400）、`world_model_store.rs:369–640、660–800、920–1020`、`plugins/model/src/config/world_model.rs`、`plugins/model/src/model/group.rs:640–680`、`crates/yunxi-core/src/runtime/mod.rs:2640–2780`、`crates/yunxi-core/src/executive/mod.rs:87–90、405–470、480–570`、`scripts/wired-baseline.txt` + `scripts/ci-check-wired.sh`（头部说明）

**基线**：536ee99349241e82de7a445534c7710df07f92b3

> 环境前提（影响本片全部"生产可达"判断）：`WorldModelConfig::default()` 是 `enabled: false`
> （`plugins/model/src/config/world_model.rs:47`），跟踪的 `bot.conf.toml` 里**没有** `[world_model]` 段
> （`grep "\[world_model\]" bot.conf.toml` 无命中），`bot.conf.example.toml:671` 才是 `enabled = true`。
> 下面凡写"生产路径"的，都以"部署里开了 `[world_model]`"为前提。

---

## 1. findings

### [high] `expire_stale_situations` 的候选集仍把真正会卡住的状态排除在外；生产上被置成 `OutcomeUnknown` 的会话情境**永久 Active**，宿主因此永久不再记新情境、且它一直进提示词 —— （重报，已验证）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:875-896`、`crates/yunxi-core/src/world_model/situation.rs:82-96`、`situation.rs:437-443`
- **原文**：

  ```rust
  // mod.rs:878-888 —— 候选集：Planned | Unknown
  .filter(|situation| {
      situation.kind() == kind
          && situation.is_active()
          && matches!(
              situation.state(),
              situation::SituationState::Planned | situation::SituationState::Unknown
          )
          && now - situation.updated_at() > max_age
  })
  ```
  ```rust
  // situation.rs:82-96 —— 转换表里根本没有 (Unknown, Expired)
  matches!(
      (from, to),
      (Planned, InProgress) | (Planned, OutcomeUnknown) | (Planned, Failed) | (Planned, Expired)
          | (InProgress, OutcomeUnknown) | (InProgress, Completed) | (InProgress, Failed)
          | (OutcomeUnknown, Completed) | (OutcomeUnknown, Failed) | (OutcomeUnknown, Expired)
          | (Unknown, Planned) | (Unknown, OutcomeUnknown)
  )
  ```
  ```rust
  // mod.rs:890-896 —— 失败被 `.is_ok()` 吞掉，计数不动，调用方无从知道
  if let Some(situation) = self.situations.iter_mut().find(|s| s.id() == id)
      && situation.expire(now).is_ok()
  {
      expired += 1;
  }
  ```

- **因果链**（每一步都在当前 HEAD 上走过）：
  1. 私聊/群消息进来 → 宿主 `apply_scene_derivation` 建 `ConversationState / InProgress` 情境（`plugins/model/src/yunxi/world_model.rs:732-751`）。
  2. 同一会话闲置 > 10 分钟后再来一条消息 → 宿主的维护段把它转成 `OutcomeUnknown`（`world_model.rs:763-788`，`InProgress → OutcomeUnknown`）。
  3. `expire_stale_situations` 是这一域唯一的过期入口，候选集只认 `Planned | Unknown`；`OutcomeUnknown` **永远不会被选中**（`mod.rs:881-884`）。同时宿主的唯一调用点只问一种 kind：`world.expire_stale_situations(SituationKind::FutureEvent, 24h, now)`（`world_model.rs:661`），而卡住的那些是 `ConversationState` —— 就算把候选集改对，这条 kind 过滤还是够不着。
  4. `OutcomeUnknown` 不是终态、`ended_at` 为空 ⇒ `is_active()` 为真（`situation.rs:376-378`）、`status()` 是 `Active`（`situation.rs:363-374`），于是 `prune_expired` 的 `if situation.is_active() { return true; }`（`mod.rs:925-928`）也留它。
  5. 后果一（计数）：它永久占着该会话的一个活跃名额（`add_situation` 按作用域数，`mod.rs:694-706`）——但更硬的是宿主的去重闩锁：`already = ... status() == Active`（`world_model.rs:732-736`），于是**该会话再也不会记录任何新的 `ConversationState` 情境**（第二次进来时 `already` 恒真）。这是一个不可逆闩锁，重启也一样（终态记录本来会被持久化）。
  6. 后果二（进提示词）：`render_world_context` 取 `status() == Active` 的情境 detail 原样入提示（`world_model.rs:1387-1399`），`"私聊进行中"→"单聊正好聊着"`、`"群讨论中"→"当前是有来有回的群讨论"`。会话早就散了，世界却一直这么告诉她。
- **为什么算问题**：`Situation::expire` 的文档注释（`situation.rs:429-436`）与回归用例（`situation.rs:744-784`）都声称"守卫改成用转换表之后两边就不会再各说各话"——**守卫确实改对了，被漏掉的是候选集**，而那条用例直接调 `expire()`，从不经过 `expire_stale_situations`（全仓 `grep expire_stale_situations` = 定义处 + 宿主 1 处调用，**零测试**）。`expire_stale_situations` 候选集里的 `Unknown` 分支是死代码：`can_transition(Unknown, Expired) == false`，`expire()` 必返回 `Err`，错误又被 `.is_ok()` 吞掉。这同时是 brief §3 点名的"假测试"形态：把候选集改错，`situation.rs` 那条用例照样绿。
- **建议**：候选集与守卫共用同一判据——`filter(|s| can_transition(s.state(), Expired) && ...)`（即 `Planned | OutcomeUnknown`，去掉 `Unknown`）；并且要么让宿主对 `ConversationState` 也调用一次过期维护，要么在 core 里给一个不按 kind 分派的维护入口（否则 `ConversationState` 永远没有过期路径）。产品口径（`OutcomeUnknown` 该不该自动过期）需要拍板。

### [medium] `restore_from_parts` 把 `confidence_tuning` 重置成默认值：重启后宿主配置的判据表被静默换掉，且"空库启动"与"有库启动"行为不一致 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:455-461`（重置处）；`plugins/model/src/yunxi/world_model.rs:82-87`（唯一注入点）、`:149-154`（唯一覆盖点）
- **原文**：

  ```rust
  // mod.rs:455-461
  causal: CausalKnowledge::default(),
  predictions: Vec::new(),
  prediction_errors: Vec::new(),
  // 判据表不是世界状态的一部分：它由进程自己的配置决定，不从快照里
  // 恢复（否则"上一版进程的调参"会盖掉这一版的配置）。
  confidence_tuning: crate::ConfidenceTuning::default(),
  ```
  ```rust
  // plugins/model/src/yunxi/world_model.rs:85-87（每次**新建**世界时按配置注入）
  world: WorldModel::new()
      .with_confidence_tuning(crate::config::get().cognition().confidence_tuning()),
  ```

- **因果链**：`with_world` 用 `guard.get_or_insert_with(...)` 建世界——配置只在**第一次创建**时被读进去（`world_model.rs:82-87`）。而 `restore_from_store()` 在装载成功时执行 `*guard = Some(WorldRuntime { world })`（`world_model.rs:149-154`），那个 `world` 来自 `store.load_world()` → `WorldModel::restore_from_parts(...)` → 判据表被写成 `ConfidenceTuning::default()`。之后 `get_or_insert_with` 再也不会触发（guard 已是 `Some`），**配置再也回不到这个世界**。`with_confidence_tuning` 全仓只有那一处调用点（`grep` 过）。
- **后果**：`Observation::reaffirm` 的修订强度（`observation.rs:481-524`，用 `self.confidence_tuning`）在**库里没有世界行**时按 `[cognition.evidence]` 走，在**库里有行**时按硬编码默认值走——同一份部署、同一份配置，两种行为，且没有任何日志或断言能看出来。注释写的意图是"由进程自己的配置决定"，实现的效果恰好相反：它由**上一版进程是否写过盘**决定。
- **为什么算问题**：契约 6（参数集中在一个参数表里，不在别处散落）与契约 4（判据共用）都靠"配置真的生效"成立；这里是配置生效与否取决于启动时库里的行数。宿主侧的修法只有一行，但根因在 core：`restore_from_parts` 没有接受 tuning 的入口，调用方无法在不重建世界的前提下恢复它。
- **建议**：给 `restore_from_parts` 加一个 `confidence_tuning` 参数（或在调用后补一个 `WorldModel::set_confidence_tuning`），宿主在 `restore_from_store` 里照 `with_world` 同源注入；注释同步改成"由**当前**进程的配置决定，因此恢复时必须重新注入"。

### [medium] 观察账本满了既不会腾空、也拒收新的：唯一的排空路径挂在持久化上，`persist=false` 时它永远不运行 —— （重报 + 新证据，已验证）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:630-636`（满时拒新）、`mod.rs:915-918`（唯一清理）、`observation.rs:23`（上限）；宿主 `plugins/model/src/yunxi/world_model.rs:181-183、226、312`
- **原文**：

  ```rust
  // mod.rs:630-636 —— 与同文件其它集合相反：情境/不确定/场景/预测都是"淘汰最旧、收下新的"
  if self.observations.len() >= observation::MAX_RUNTIME_OBSERVATIONS {
      return Err(WorldValidationError::TooManyItems {
          field: "observations",
          length: self.observations.len(),
          maximum: observation::MAX_RUNTIME_OBSERVATIONS,
      });
  }
  ```
  ```rust
  // plugins/model/src/yunxi/world_model.rs:226 —— prune_expired 全仓唯一调用点
  runtime.world.prune_expired(chrono::Utc::now());
  ```
  ```rust
  // plugins/model/src/yunxi/world_model.rs:181-183 —— 而它只在持久化循环里
  pub(crate) async fn persistence_loop() {
      if !world_config().enabled() || !world_config().persist() {
          return;
  ```

- **因果链**：`prune_expired` 是本域**唯一**的 TTL 清理入口（`mod.rs:915-942`，同时是 `evict_excess_situations` 的唯一调用者），仓内只有一个调用点：`persist_if_dirty()`（宿主 `world_model.rs:207-228`）。而 `persist_if_dirty` 只由 `persistence_loop` 每 `persist_interval_secs` 调一次，且 `persistence_loop` 在 `!persist()` 时**直接 return**。`persist` 是 `WorldModelConfig` 的一个受校验字段（`config/world_model.rs:25、49、100-101`，默认 `true`），即 `enabled=true, persist=false` 是受支持的配置。在这种配置下：过期观察永不清理 → 账本单调涨到 `MAX_RUNTIME_OBSERVATIONS = 4096`（`observation.rs:23`）→ 之后每一条新观察都走 `Err` 分支 → 宿主只是 `eprintln!("... observe failed: {error}")`（`world_model.rs:312`）继续跑。"她刚看到的"这一整条链（`snapshot.rs:1081-1106` 的 `recent_observations`）就此永久冻结在**最旧**的那 4096 条上，没有任何东西能再腾空（除了重启 + 清库）。
- **为什么算问题**：观察是本片唯一"满了拒收新的"的集合，而它的排空又依赖另一个与时间无关的外部开关——两者叠加就是静默、不可自愈的停更。默认配置下（`persist=true`、TTL 24h）触发需要一天内累积 4096 条，量级判断为"偶发但真实"；`persist=false` 下则是必然。`MAX_RUNTIME_OBSERVATIONS` 全仓**没有一条测试**会走到这个分支（`grep MAX_RUNTIME_OBSERVATIONS` 只有定义与实现）。
- **建议**：(a) 与其它集合统一——到上限时按 `observed_at`（或 `effective_confidence × 新鲜度`）淘汰最旧的一条再收下新的；同时保证 `reaffirm` 命中的重复不计入容量（现在确实不计）；(b) 把 TTL 维护从 `persist_if_dirty` 里摘出来，挂到一条独立的时间驱动路径上（哪怕就放在 `with_world` 的入口做"距上次维护超过 N 秒就跑一次"）。

### [medium] `WorldModel::erase_person/erase_conversation` 在生产上**零调用**，"Every is the contract" 由一条不在生产路径上的实现承担；且该实现漏了 `timeline` 与 `social_scene.recent_speaking_order` —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:984-1033`（两个擦除函数，无一处触及 `self.timeline`）、`mod.rs:1006-1007`（场景判据只看 `active_participants`）；对照 `temporal.rs:200-214`、`social_scene.rs:229-235`
- **原文**：

  ```rust
  // mod.rs:1006-1007 —— 场景只按 active_participants 判，recent_speaking_order 不在判据里
  self.social_scene
      .retain(|scene| !scene.active_participants().contains(&person_id));
  ```
  ```rust
  // temporal.rs:202-205 —— timeline 按派生 id 指向被删掉的实体/情境
  pub enum WorldRef {
      Entity(super::EntityId),
      Situation(super::SituationId),
  }
  ```
- **因果链**：
  1. **零生产调用**：全仓 `grep "\.erase_person(\|\.erase_conversation("` 在 `plugins/`、`apps/` 下**无命中**——命中的全是 `mind::MindDataErasure`（另一条链）。宿主的"删掉这个人/这个会话"走的是 `world_model_store.rs::delete_person_domain_rows` / `delete_conversation_domain_rows`（`world_model_store.rs:647-729` / `:731-780`，六张表的 SQL）+ `restore_from_store()`。也就是说：`mod.rs:984-1033` 那份"清干净这一域"的实现、以及它引以为据的那两条测试（`mod.rs:1241-1288`、`1291-1314`），守的是一条生产上从不执行的代码。
  2. **漏 timeline**：`erase_person` 清了 entities / situations / observations / uncertainties / predictions / prediction_errors / causal / social_scene，**唯独没有 `self.timeline`**（`erase_conversation` 同样）。而 timeline 项通过 `WorldRef` 指向的正是刚被清掉的 entity/situation id ⇒ 擦除后留下一批指向不存在对象的行，正文与 `observed_at` 还在（`temporal.rs:208-214`）。同理，`SocialSceneState.recent_speaking_order` 不在场景的擦除判据里（`social_scene.rs` 只强制 `floor ⊆ active_participants`，**不强制** `recent_speakers ⊆ participants`），所以"只在 recent 里、不在 active 里"的人，其 `PersonId` 会留在场景中并随 `save_world` 落盘。
  3. **今天不可达的边界**：timeline 目前零生产者（见下一条 finding），场景的 `recent_speaking_order` 在生产上恒等于参与者（宿主 `group.rs:658-663` 传的是 `vec![shadow_member]` 三处同值），所以这两处**今天都够不着**——这正是我给 medium 而不是 critical 的原因：它是契约漏洞而不是正在发生的泄漏。
  4. 还有一处测试盲区：`mod.rs:1285-1286` 的 `world.erase_conversation(...); assert!(world.social_scenes().is_empty())` 是**空断言**——场景在前一行 `erase_person` 里就已经被删掉了，把 `erase_conversation` 的场景那段删掉这条用例照样绿。
- **为什么算问题**：函数自己的文档写着 *"**"Every" is the contract, and a test asserts it.** … Anything linked to a person belongs in this list"*（`mod.rs:987-992`）。timeline 与 scene 的 recent 列表都是"linked to a person"的东西。要么把这两处补进擦除判据，要么把契约缩到"只清显式作用域字段"并改掉文档——但不能停在"文档说 Every、实现说不全、测试又盖不到"。
- **建议**：`erase_person/erase_conversation` 里补 `self.timeline` 的清理（按擦除前后尚存的 entity/situation id 过滤悬空项）；场景判据改成 `active_participants ∪ recent_speaking_order`（并在 `SocialSceneUpdate::validate` 里补上 `recent_speakers ⊆ active_participants` 的不变量）；同时确认产品口径：这条 core API 到底是"给宿主用的擦除入口"（那就该接线并让 SQL 路径也调它）还是"契约文档 + 测试夹具"（那就该撤成 `pub(crate)` 并说明生产擦除在 store 里）。

### [low] `update.rs` 的"提案 → 校验 → 合并"管道在生产上零生产者、零读者，而它不在未接线基线里 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/update.rs:18-46`（`WorldReasonTag` 11 变体、`WorldUpdate` 8 变体）、`update.rs:65-70、139-144`；契约文档 `mod.rs:17-18`、`update.rs:1-4`；消费端 `mod.rs:809-852`
- **原文**：

  ```rust
  // update.rs:1-4 —— 文档承诺
  //! Update pipeline: proposal → validation → merge → store (v4 §84–88).
  //!
  //! Models never write the World Model directly. Every mutation flows through
  //! a [`WorldUpdateProposal`] that Rust validates as a whole before applying.
  ```
  ```rust
  // mod.rs:17-18 —— 同一句承诺在 crate 文档里
  //! Models never write state directly. They emit proposals ([`update`] module)
  //! which Rust validates and merges through [`WorldModel::apply`].
  ```

- **因果链**：全仓 `grep "WorldUpdateProposal\|WorldReasonTag\|WorldUpdateState"`（排除 `crates/yunxi-core/src/world_model/`）⇒ **零命中**；在 `world_model/` 内，`WorldUpdateProposal::new` 只出现在 `mod.rs:1198/1216`（两条测试），`WorldUpdateState` 只在 `apply` 的返回值里被构造、从没有读者。`world.apply(` 在 `plugins/` 下零命中。也就是说：11 个 `WorldReasonTag` 变体一个都没被构造过、`MAX_UPDATES_PER_BATCH`（≤4）与 `MAX_REASON_TAGS_PER_BATCH`（≤8）在生产上从不执行、`WorldModel::apply` 的"整批先校验再变更"语义只有测试见证。这个文件**不在** `scripts/wired-baseline.txt` 里（`grep -c WorldUpdate scripts/wired-baseline.txt` = 0）：门禁按"定义文件之外引用计数"判，而 `mod.rs` 的 `pub use` 与 `apply` 本身就是引用——正是 `ci-check-wired.sh` 头部自述的盲区（"不抓：被引用了但没被消费"）。
- **为什么算问题**：这是 brief §3 点名的形态，而且比一般的死类型更值钱——它承载的是**写侧唯一入口的契约**（"模型不直接写状态"）。今天生产上所有写入都是宿主直接调单个 mutator（`observe` / `apply_entity_update` / `add_situation` / `update_social_scene` / `update_environment` / `add_causal_relation`），所以"提案管道"这层防护实际上是零覆盖的。
- **建议**：二选一并写进结论——(a) 宿主把"一次事件派生出的多条世界变更"改成构造 `WorldUpdateProposal` 再 `apply`（顺带把今天分散在各处的 `?` + 日志收成一处）；(b) 认账删掉 `update.rs` 与 `WorldModel::apply`，把 `mod.rs:17-18` 的契约文档改成"宿主直接调用已验证的 mutator"。**在拍板之前，至少把 `WorldUpdateProposal` 这一族加进 `wired-baseline.txt` 的逐条说明**，免得它继续藏在门禁盲区里。

### [low] `expectation.rs` 的模式词汇表 5/7 变体在生产路径上没有生产者；为它们写的两处"修复 + 用例"守的是够不着的分支 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/expectation.rs:22-42`（`ExpectedEventPattern` 7 变体）、`expectation.rs:86-123`（`matches`）、`expectation.rs:172-187`（`ExpectationSubject` 与 6 个变体一一对应）
- **原文**：

  ```rust
  // expectation.rs:90-92 —— HostEvent 这个变体是为了"等构建结果不被别的宿主事件兑现"而加的
  Self::HostEvent { kind } => {
      matches!(event.kind(), WorldEventKind::HostDeclared(host) if host.kind() == kind)
  }
  ```
- **因果链**（全部用 grep 走完）：
  - 全仓在生产代码里构造 `ExpectedEventPattern` 的位置只有两处：`crates/yunxi-core/src/runtime/mod.rs:2661`（`ToolCompleted`，由 plan 的 `Act{tool_name}` 派生）与 `executive/plan.rs:943/946`（`PlanExpectation::pattern()`，`EventType` / `HostEvent`）。其余所有构造点都在 `#[cfg(test)]` 里：`runtime/mod.rs:5485/6157/6302/12440/14342/15185/15271/15342/15455/15541/16047/16123`（该文件 `mod tests` 从 5429 起）、`adapter/driver.rs:1580/1663/1691`（`mod tests` 从 800 起）、`state/transition.rs:1264`（从 694 起）、`state/cognitive.rs:1675/1728`（从 1055 起）、`prediction.rs:753/820-864`（从 741 起）、`executive/mod.rs:1183`。
  - `PlanExpectation::ExpectHostEvent` 只被 `plan.rs:1022` 构造，而它的调用点全在 `runtime/mod.rs:5729/5813/6237`（测试模块内）；**读模型声明的那条生产路径只认 `event_type`**：`plugins/model/src/yunxi/core_model.rs:3521-3546` 读 `item["event_type"]` 并去 `TASK_DECLARE_EXPECTABLE_EVENTS` 白名单里查（`core_model.rs:3418-3419`，白名单**只有一项** `message_received`），从不读宿主事件种类名。
  - 于是 `MessageContains`、`ToolFailed`、`ActionSucceeded`、`Custom`、`HostEvent` 这 5 个变体在生产上不可达；`ExpectationSubject` 相应地只可能是 `Tool`（`runtime/mod.rs:1344` 的 `let ... else` 也只处理 `Tool`）。
- **为什么算问题**：`expectation.rs:475-511` 的用例 `a_host_event_expectation_matches_only_its_own_kind` 的文档注释说这个变体是为一个**真实缺陷**加的（"光比 EventType::HostDeclared 会把'构建失败'与'传感器触发'当成同一种"）——但没有任何生产代码会声明一个宿主事件预期，所以那个缺陷今天既不可能发生、也不可能被这条修复防住。同一片里 `ToolFailed` / `ActionSucceeded` 的 `matches` 分支、以及 `working_memory.rs:489-495` / `prediction.rs:555-561` 对应的路由分支，都是同一类死词汇。（`TOOL_BATCH_OPERATION` 那条是活路径：`ToolCompleted` 有生产者，信封解析确实在生产上生效，不在此列。）
- **建议**：要么接上"宿主事件预期"的声明入口（`core_model` 的 declaration schema 里补 `host_event_kind`，或让 `PlanExpectation::ExpectHostEvent` 有真实调用点），要么把 5 个不可达变体连同它们的 `matches` 分支、`ExpectationSubject` 的对应变体与两条用例一起删掉——留一半等于把"机制存在"误读成"缺陷已防"。

### [low] `EnvironmentState::default()` 直接读系统时钟，`WorldModel::new()` 因此不是纯函数（违反契约 7） —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/environment.rs:415-425`（时钟在 `:421`）
- **原文**：

  ```rust
  impl Default for EnvironmentState {
      fn default() -> Self {
          Self {
              hosts: Vec::new(),
              tools: Vec::new(),
              model_health: ServiceHealth::Unknown,
              load: RuntimeLoad::new(0, None, 0, 0, Utc::now()).expect("empty load is valid"),
              version: 1,
          }
      }
  }
  ```
- **因果链**：`WorldModel::new()` → `environment: EnvironmentState::default()`（`mod.rs:414`）→ 这一行。所以 `WorldModel::new() != WorldModel::new()`（`WorldModel` 派生 `PartialEq`，而 `RuntimeLoad` 的 `observed_at` 是其中的一个字段），两次构造的结果依赖墙钟；这也是本片**唯一**一处非测试代码里的系统时钟读取（`grep "Utc::now()\|SystemTime\|Instant::now" crates/yunxi-core/src/world_model/*.rs`，其余命中全在 `#[cfg(test)]` 或调用方传入的 `now` 参数）。宿主把这份 `load` 原样回传给每一次环境更新（`plugins/model/src/yunxi/world_model.rs:902/942` 传 `world.environment().load()`），于是 `RuntimeLoad.observed_at` 永远停在**进程启动那一刻**，而不是最近一次观测时刻。
- **为什么算问题**：契约 7 明写"core 是纯函数式的推导层，时间由调用方传入，不在 core 内部读系统时钟"。今天没有功能后果（`load` 全零、`availability_fraction` 只读两个计数），但它是可重放性/确定性的一块缺口：任何想断言"同样的输入得到同样的世界"的地方都会在这里失败。
- **建议**：把 `observed_at` 从 `EnvironmentState::default()` 里摘掉——`RuntimeLoad` 在 `Default` 里用一个固定哨兵（`DateTime::<Utc>::MIN_UTC`）或干脆把 `Default` 改成 `EnvironmentState::empty(now)` 由调用方传 `now`；若必须保留 `Default`，至少不要让它成为 `WorldModel::new()` 的一部分。

### [low] `TimePrecision`（及 `MAX_TIMELINE_ENTRIES`）仍不在 `world_model` 的 `pub use` 名单里 ⇒ crate 外无法构造 `TimeInterval`/`TimelineEntry`，整条 timeline 生产零生产者 —— （重报，已验证）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:165-168`（`pub use temporal::{...}` 名单）、`temporal.rs:53`（`pub enum TimePrecision`）、`temporal.rs:69-84`（`TimeInterval::new` 必须收一个 `TimePrecision`）
- **原文**：

  ```rust
  // mod.rs:165-168
  pub use temporal::{
      Freshness, TemporalRelation, TimeInterval, TimelineEntry, TimelineState, WorldRef,
      freshness_at, relation_between,
  };
  ```
- **因果链**：`temporal` 是私有子模块（`mod.rs:105: mod temporal;`），`TimeInterval` 的四个字段全私有，唯一的构造入口是 `TimeInterval::new(start, end, precision: TimePrecision, confidence)`。`TimePrecision` 既没有随 `pub use` 出来，也没有从 `lib.rs` 出来（`lib.rs:111` 只是 `pub use world_model::*`）。⇒ 宿主（另一个 crate）拿不到这个类型 ⇒ 造不出 `TimeInterval` ⇒ 造不出 `TimelineEntry` ⇒ 进不了 `WorldModel::apply` 的 `WorldUpdate::Timeline` 分支。证据：`grep "TimelineEntry::new\|push_timeline_entry\|WorldRef::" plugins/ apps/` = **零命中**；宿主恢复世界时对 timeline 直接传空（`world_model_store.rs:611-620` 的第 6 个实参是 `Vec::new()`），表结构里也没有 timeline 表。更糟的是宿主里另有一个**同名不同义**的 `TimePrecision`（`plugins/model/src/model/chinese_time.rs:21`，变体是 `Minute/Period/Date`）——将来有人照名字去接线，接上的是日期精度那个。
- **为什么算问题**：这正是 brief 特别点名的"`pub use` 漏项导致 public 面缩水"。`TimelineState`（256 条上限、去重键、`from_entries` 恢复入口）与 `snapshot.temporal`（`snapshot.rs:1128-1144`）整块因此没有任何生产者，而它们两个都**不在** `wired-baseline.txt` 里（`push_timeline_entry` 在，`TimeInterval`/`TimePrecision`/`TimelineState` 这些类型名不在）——门禁看不见"public 面被 `pub use` 卡住"这种形态。
- **建议**：把 `TimePrecision`（以及 `MAX_TIMELINE_ENTRIES`）补进 `mod.rs:165-168` 的名单，并顺手确认 `lib.rs` 的 `pub use world_model::*` 能带出去；若 timeline 这一版不打算接线，就按本仓既有口径把它整块撤成 `pub(crate)` 并写进结论，别留一个"看起来可以用"的公开面。

### [low] `WorldSnapshotLimits` 的 `observations` 不参与校验，而快照校验用的是**默认** limits ⇒ 自定义 limits 一旦把观察调大，整个 `snapshot_for` 必失败 —— （重报，已验证）

- **位置**：`crates/yunxi-core/src/world_model/snapshot.rs:64-101`（五项各查一次，`observations` 不在其中）、`snapshot.rs:881-889`（校验用 `WorldSnapshotLimits::default()`）、`snapshot.rs:1019`（组装用上下文 limits）、`snapshot.rs:1097-1099`（按上下文上限取）
- **原文**：

  ```rust
  // snapshot.rs:882-889
  pub fn validate(&self) -> Result<(), WorldValidationError> {
      let limits = WorldSnapshotLimits::default();
      if self.recent_observations.len() > limits.observations() {
          return Err(WorldValidationError::TooManyItems {
              field: "snapshot observations",
              length: self.recent_observations.len(),
              maximum: limits.observations(),
          });
  ```
- **因果链**：`WorldSnapshotLimits::new(4, 16, 8, 8, 12, 8)` 是合法的（`validate` 不查 `observations`，见 `:64-101`）→ `build_snapshot` 用 `context.limits()` 取 4 条（`:1019、1097-1099`）→ 末尾 `snapshot.validate()`（`:1207`）按**默认**的 3 判越界 ⇒ `snapshot_for` 返回 `Err(TooManyItems)` ⇒ 宿主的 `world.snapshot_for(&context).ok()`（`plugins/model/src/yunxi/world_model.rs:1349`）静默变成 `None`，整段世界上下文消失。仓内目前无人调用 `with_limits`（它在 `wired-baseline.txt` 里），所以是不可达的坑，定 low。
- **建议**：给 `WorldSnapshotLimits::validate` 补上 `observations` 一项；并让 `WorldModelSnapshot::validate` 用**本次组装的那份** limits（把 limits 存进快照，或提供 `validate_with_limits(&limits)` 作为唯一入口）。

### [low] `WorldModelSnapshot::is_empty()` 仍漏 `recent_observations` —— （重报，已验证）

- **位置**：`crates/yunxi-core/src/world_model/snapshot.rs:1001-1010`
- **原文**：

  ```rust
  pub fn is_empty(&self) -> bool {
      self.entities.is_empty()
          && self.situations.is_empty()
          && self.causal.is_empty()
          && self.social_scene.is_none()
          && self.temporal.is_empty()
          && self.uncertainties.is_empty()
          && self.environment.hosts().is_empty()
          && self.environment.tools().is_empty()
  }
  ```
- **因果链**：一份"只有观察"的快照（`observe` 一条 Global 观察 → `snapshot_for`）会被判成"什么都没有"。函数自己的注释写着判据必须覆盖"每一类长期状态"，因为调用方靠它回答"这次有没有东西要落盘"（`snapshot.rs:996-1000`）；而观察恰恰是**会落盘**的（`world_model_store.rs:281-290` 的 `for observation in world.observations()` → `INSERT INTO yunxi_world_observations`）。上一轮刚为 `causal` 补过同类漏项（回归用例 `mod.rs:1492-1530`），`recent_observations` 是同一格。今天 `is_empty()` 的非测试调用点为 0（宿主用 `WORLD_DIRTY` 脏标记，`plugins/model/src/yunxi/world_model.rs:103`），所以是契约性缺陷而非现网错误。
- **建议**：把 `self.recent_observations.is_empty()` 加进判据，并照 `causal` 那条补一个"只有观察的世界不算空"的用例。

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| `expire_stale_situations` 候选集与转换表不一致（`OutcomeUnknown` 选不中、`Unknown` 选了必被拒） | `world-model-a.md` #1 | **仍在**（形态未变；本轮补上宿主闩锁与提示词后果）→ 见 finding 1 | `mod.rs:875-896` + `situation.rs:82-96`、`437-443`；宿主 `world_model.rs:661/732-736/763-788/1387-1399` |
| 生产侧从不构造带 `person_ids` 的快照上下文 ⇒ 人级数据进不了快照 | `world-model-a.md` #2 | **已修** | 宿主 `world_model.rs:1332-1350`（`with_person`）；core 用例 `mod.rs:1722-1768` |
| 观察账本到上限时拒收新的、留住最旧的 | `world-model-a.md` #3 | **仍在**（并发现排空路径挂在持久化上）→ 见 finding 3 | `mod.rs:630-636`、`mod.rs:915-918`；宿主 `world_model.rs:181-183、226、312` |
| `WorldModelSnapshot::is_empty()` 漏 `recent_observations` | `world-model-a.md` #4 | **仍在** | `snapshot.rs:1001-1010` |
| `WorldSnapshotLimits.observations` 不校验 + `validate()` 用默认 limits | `world-model-a.md` #5 | **仍在** | `snapshot.rs:64-101`、`882-889`、`1019/1097-1099` |
| 实体与不确定项的 `version` 只写不读、重启后回退 | `world-model-a.md` #6 | **仍在**（store 侧读取路径未变，core 侧仍无恢复入口）——**未单列 finding**：可修面在 `world_model_store.rs`（非本片） | core 侧 `entity.rs:141-162`（`new` 硬编码 `version: 1`）、`mod.rs:267-293`（`WorldUncertainty::new` 同样）；store 侧 `world_model_store.rs:470-479`（`EntityState::new` + 逐条 `apply`）、`537-547` |
| `expire_stale_situations` 零测试；`outcome_unknown_can_expire_like_the_transition_table_says` 绕过它 | `world-model-a.md` #1 附注 | **仍在**（`grep expire_stale_situations` = 定义 + 宿主 1 处调用 + 0 测试）→ 已并入 finding 1 | `situation.rs:744-784`（用例只调 `expire`） |
| `environment` 的 `hosts`/`load` 零生产者：主机健康恒 `Unknown`、可用率恒 0% | `world-model-b.md` #1 | **仍在**（两处 `EnvironmentUpdate::new` 的第一实参仍是 `vec![]`；`HostState::new` 生产调用点仍为 0） | 宿主 `world_model.rs:902`、`938-942`；core `environment.rs:481-501`、`325-331` |
| `SimulationBudget`/`SimulationCache`/`PredictionCalibration` 零构造死类型 | `world-model-b.md` #2 | **仍在**（三者全仓除 re-export 外无构造点） | `simulation.rs:252-310`、`312-395`；`prediction.rs:425-454` |
| `SimulationInput::validate_at` 零调用者 | `world-model-b.md` #3 | **仍在**（宿主两处 `SimulationInput::new` 之后都没调） | `simulation.rs:119-127`；宿主 `world_model.rs:1239`、`1309` |
| `TimeInterval::overlaps` 单端开放且互不相交时返回 `true` | `world-model-b.md` #4 | **仍在，仍零调用者**（独立复跑 grep） | `temporal.rs:128-136` |
| `relation_between` 的 `_ => Overlaps` 吞掉不相交组合 | `world-model-b.md` #5 | **仍在，仍零调用者** | `temporal.rs:164-197`（默认臂 `:195`） |
| 实体"按链接合并"分支非原子（返回 Err 但 confidence/version 已改） | `world-model-b.md` #6 | **仍在**（固定 id 那支已是副本-提交，链接那支没有） | 未修 `entity.rs:509-516`；已修 `:474-485` |
| 因果候选通路零生产者、`MAX_EVIDENCE_REFS` 零读者、`evidence_refs` 无上限 | `world-model-b.md` #7 | **仍在**（`add_causal_proposal` 在 `wired-baseline.txt` 里；生产走 `promote_candidate` + `add_causal_relation`） | `causal.rs:422-453`、`common.rs:11`；宿主 `world_model.rs:1027/1042/1050` |
| `CausalRelation::matches_scope` 把 `ToolSpecific`/`HostSpecific` 当 `Global` | `world-model-b.md` #8 | **仍在** | `causal.rs:187-205`（恒真臂 `:195-197`） |
| `TimePrecision` 未随 `world_model` 重导出 ⇒ timeline 生产恒空 | `world-model-b.md` 复核表 | **仍在** → 见 finding 8 | `mod.rs:165-168`、`temporal.rs:53` |
| `StateProperty::Set` 无时间单调性（迟到旧值回退状态） | `world-model-b.md` 复核表 / full-tree §3 | **仍在**：`Set` 无条件覆盖同 key 属性、只把 `last_observed_at` 取 max。今天生产只有单动作 + `Utc::now()`，不可达，未升级成 finding | `entity.rs:244-262`、`268-270` |
| `HostState::effective_health_at` 在 ttl 极大时可能 chrono 溢出 | `world-model-b.md` 未决 #4 | **仍在**（构造只要求 `ttl > 0`，无上界；生产只传 5 分钟） | `environment.rs:106-116`、`145-153`；`ToolHealth` 同形 `:190-213`、`246-254` |

## 3. 已修复确认

- **`with_person` 零调用（旧 world-model-a #2，high）**：宿主 `world_snapshot_for_turn(conversation_id, person_id)` 现在两个维度都带（`plugins/model/src/yunxi/world_model.rs:1332-1350`），私聊的人级观察/不确定项/人级因果因此进得了快照；core 侧 `mod.rs:1722-1768` 有一条钉住"会话与人并列、且都要匹配"的用例。
- **"全局 8 条桶导致第 9 条静默丢弃"（情境侧）**：`add_situation` 已改成按 `conversation_id()` 作用域计数、并统一用 `is_active()`（`mod.rs:686-706`），用例 `mod.rs:1434-1459` 明确断言"另一个会话不该被前面的会话占满"。宿主那一侧也把总数量数改成了只做"同会话已有就跳过"（`plugins/model/src/yunxi/world_model.rs:630-641`）。
- **场景到顶"拒收新的"→"淘汰最久没更新的"**：`mod.rs:723-740` + 用例 `mod.rs:1609-1654`。
- **环境宿主/工具到顶"整份更新失败"→"淘汰最久没观测到的"**：`environment.rs:515-549` + 用例 `environment.rs:589-646`。
- **观察 last-write-wins → 确认语义**：`Observation::reaffirm`（`observation.rs:481-524`）+ 用例 `:874-933`；`WorldModel::observe` 的指纹命中分支走它（`mod.rs:621-628`）。
- **`Situation::restore` 拒绝终态 ⇒ 重启装载整份失败**：`assemble` 不做整体校验、`restore` 先填 `ended_at/updated_at/version` 再验（`situation.rs:118-159`、`201-235`），用例 `situation.rs:813-866`、`:868-894`。
- **不确定项无上限**：`add_uncertainty` 现在按 `observed_at` 淘汰最旧（`mod.rs:775-795`）+ 用例 `mod.rs:1576-1606`。
- **只有因果关系不算空**：`is_empty()` 补了 `causal`（`snapshot.rs:1004`）+ 用例 `mod.rs:1492-1530`。
- **因果快照只取 `person_ids().first()`**：现在逐个人取一遍再补 `None`、按 id 去重（`snapshot.rs:1170-1194`）+ 用例 `mod.rs:1532-1574`。

## 4. 已确认不是问题（有价值的否定结论）

1. **没有"两个 `Expectation`"这回事。** brief 点名的"同名类型两个来源"在这一域不成立：`executive::Expectation` / `ExpectedEventPattern` / `ExpectationStatus` / `ExpectationSubject` / `ResolvedExpectation` 都是 `pub use crate::world_model::expectation::{...}` 的转口（`executive/mod.rs:87-90`），`lib.rs:224-233` 那条 `pub use executive::{...}` 与 `lib.rs:111` 的 `pub use world_model::*` 指向同一个类型。唯一真正的同名撞车是 `TimePrecision`（core 私有的时间精度 vs 宿主 `model/chinese_time.rs:21` 的日期精度），已单列在 finding 8。
2. **确定性成立，没有依赖哈希迭代序的取舍。** 本片 16 个文件里 `HashMap`/`BTreeMap` 零命中，`HashSet` 只有一处（`snapshot.rs:1171-1187`）且**只用于因果 id 的成员判断**，不参与排序。所有取舍都落在 `Vec` 上：`update_social_scene`/`add_uncertainty`/`update_environment` 用 `min_by_key(...)`（同键取**首个**，即插入序），`build_snapshot` 用稳定 `sort_by`/`sort_by_key`（`snapshot.rs:1032/1072/1091-1096/1137-1139/1155/1189`），`evict_excess_situations` 的"降序删下标"（`mod.rs:971-981`）也是确定的。因果检索用的 `total_cmp` 是全序，`truncate` 前后的次序都由稳定排序 + 插入序决定 ⇒ 同权重时的次级判据就是插入序，不会输出不确定结果。
3. **淘汰不会误伤"当前正在用的那一条"（场景与环境）。** `update_social_scene` 的行 717-722 先按 `conversation_id` 找现有场景，找到就 `apply`，只有**没找到**时才走到淘汰分支；`update_environment` 对同 host/tool id 同样先找现有项再决定是否淘汰。所以被淘汰的永远不是本次更新的对象。
4. **`prune_expired` 的终态宽限与硬上限兜底本身是自洽的**：`is_active()` 的一律留（`:925-928`），终态用 `ended_at.unwrap_or(updated_at)` 计时（`:931-934`），超 256 时只从终态里删、且删最旧（`:953-982`）；`Situation::expire` 显式拒绝 `now < updated_at`（`situation.rs:444-448`），所以时钟回拨也造不出 `ended_at < updated_at` 的非法记录。
5. **`prune_orphan_prediction_errors` 的悬空清理是对的**：它按"当前还活着的 prediction id"过滤（`mod.rs:1037-1045`），预测被擦除时误差记录一并消失，不会留下"她当时以为会发生什么"的孤儿。
6. **擦除后快照没有内存残留**：快照不缓存，每次 `snapshot_for` 现算（`snapshot.rs:1013-1208`），擦除过的内容不会从快照里漏出来。真正的问题只在擦除判据本身（finding 4）。
7. **平台无关性（契约 5）：本片 16 个文件没有宿主词汇。** `HostId` 是不透明标识（`environment.rs:18-22`，字符集 `[a-z0-9_-]` 对任何宿主成立）；`mod.rs:6` 与 `environment.rs:18` 的 `"qq"` 只出现在注释举例里，其余命中全在 `#[cfg(test)]` 夹具（`environment.rs:577/654/682/692/694`、`mod.rs:1870/1896`）。没有命令前缀、没有媒介分类。
8. **零生产者项里有一批已经在 `scripts/wired-baseline.txt` 登记**（`fn add_causal_proposal`、`fn add_uncertainty`、`fn push_timeline_entry`、`fn with_limits`、`fn with_open_loop`、`fn person_has_floor`、`fn is_stale_against`、`fn matches_kind_and_links`、`fn is_valid_at`、`fn nominal_probability`、`fn utility`、`fn goal_progress`、`fn overlaps`、`fn proposed_scope`、`fn validate_scope_policy`、`fn validate_without_scope_policy`、`enum WorldInfluenceMode`、`struct HostSnapshot`/`ToolSnapshot`/`StatePropertySnapshot` …）。这些是**已知且被门禁冻结**的债，我不当成本轮新发现重复上报；本轮新报的 `WorldUpdateProposal` 一族与 `TimeInterval`/`TimelineState` 是**不在**基线里、门禁看不见的那一类（见 finding 5、8）。
9. **`expectation.rs` 的终态没有被"空分支"吞掉。** `ExpectationStatus::Violated`/`Cancelled` 的生产者确实存在（`executive/mod.rs:486` 的 `violate()`、`:567` 的 `cancel()`），四个终态都在 `observe_expectations` 里被上报（`executive/mod.rs:406-418`），不是零读者。
10. **`SimulationResult` 的 `ExecutionMode::Real` 拒绝、`PredictionCalibration` 的算术、`quantize_probability` 的幂等**这些没有回归：`SimulationResult::validate` 硬拒非 `Simulated`（`simulation.rs:211-216`），与 `Prediction::validate` 的 `confidence ≤ uncertainty_bound + 0.01`（`prediction.rs:276-281`）都保持原状。

## 5. 未决线索（未升级成 finding）

1. **本片全部"生产可达"判断都挂在部署配置上**：跟踪的 `bot.conf.toml` 里没有 `[world_model]` 段，`WorldModelConfig::default()` 是 `enabled: false`（`config/world_model.rs:47`），而 `reply_context` / `influence_mode` 默认都是 `disabled`。要找线上生效值，得看服务器上继承下来的 `bot.conf.toml` 与一次 `POST /api/config/reload` 的返回。`persist` 默认 `true`（`:49`）——finding 3 的"永久停更"那一半取决于这个开关是否被人改成 false。
2. **`WorldModel::apply` 的批次不是原子的**（`mod.rs:809-852`）：校验阶段全过、变更阶段仍可能中途失败（容量类错误发生在变更期），调用方若按"整批失败"重试，`Timeline`/`Uncertainty`/`SituationNew` 这类非幂等追加会翻倍。今天零调用者，等接线到提案路径（finding 5）之前必须先定这条契约。
3. **`add_uncertainty` 的 64 条桶是全局的、且按 `observed_at` 淘汰最旧，没有作用域意识**（`mod.rs:783-791`）：一个会话的不确定项可以被另一个会话的新项挤掉。今天 `add_uncertainty` 零生产调用（在 `wired-baseline.txt` 里），与"不确定项要不要按 scope 分桶、重复上报要不要合并"一起等产品口径。
4. **`Situation::expire` 是就地改（`situation.rs:437-454`），与同文件 `apply_transition` 的"副本-提交"（`:413-426`）不同形**。今天构造不出非法中间态（守卫保证 `now ≥ updated_at`，而 `started_at ≤ updated_at`），所以我没有报；但两处不对称，将来放宽 `now` 的那个守卫就会踩到 `apply_transition` 注释里写的那个坑。
5. **`Observation::reaffirm` 无条件把 `observed_at` 回拨到 `newer.observed_at`**（`observation.rs:520`），而 `expires_at` 只取更晚的一个（`:521`）。若某个调用方给出乱序的重复观察，"新鲜度只延长不缩短"这条承诺就会反着走（窗口从更早的时刻算起，`stale_at` 提前）。今天宿主一律用 `Utc::now()`（`plugins/model/src/yunxi/world_model.rs:294`），单调，所以够不着；若将来有从库里回灌/补录的路径，需要一并加 `newer.observed_at ≥ self.observed_at` 的判据。
6. **`WorldSnapshotContext::with_goal` / `with_open_loop` 的零生产者**：宿主的快照上下文只带会话与人（`plugins/model/src/yunxi/world_model.rs:1341-1348`），于是 `build_snapshot` 里"按 goal / open loop 匹配情境"的两条 or 分支（`snapshot.rs:1062-1069`）在生产上恒假。`with_open_loop` 在 `wired-baseline.txt` 里、`with_goal` 不在——我没能确认这是"有意留的检索维度"还是漏接线，留给出结论的人。
