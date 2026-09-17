# 分片：arbiter

**覆盖**：
- `crates/yunxi-core/src/arbiter.rs:1-1730`（生产代码全文逐行）
- `crates/yunxi-core/src/arbiter.rs:1731-3289`（测试）**抽读，未逐行通读**：通读 `1779-1799`、`2095-2234`、
  `2450-2477`、`2845-2994`；其余按用例名 + 断言定位引用（`:2126-2142`、`:2326-2340`、`:2416-2451`、`:2578`、
  `:2659-2683`、`:2807-2843`、`:3267-3289`）
- `crates/yunxi-core/src/delivery.rs:1-80`（全文）
- `crates/yunxi-core/src/channel.rs:1-382`（全文；`180` 起为测试）
- 交叉核对（只读，只为把因果链走通）：`action.rs:55-213,555-660,790-980,1122`、
  `runtime.rs:2571-2590,3560-3700,4985-5015,5255-5280`、`driver.rs:606-666`、
  `lib.rs:125-135`、`plugins/model/src/yunxi/bridge.rs:1176-1190,4819`、
  `plugins/model/src/yunxi/delivery.rs:1520-1575`、`apps/yunxi-cli/src/lib.rs:290-470,600-690`
- 未读：`arbiter.rs` 测试模块中与本片判据无关的用例（`1979-2102`、`2724-2806`、`2987-3114` 的部分断言）

**基线**：d130798（工作区里 `AGENTS.md`、`plugins/model/src/yunxi/memory_store.rs` 的改动不是本片产生的；本片只读 `crates/`）

## 1. findings

### [medium] 幂等记忆在容量满时淘汰"已经成功"的条目 → 同一幂等键可被再次受理并二次投递（新发现）
- **位置**：`crates/yunxi-core/src/arbiter.rs:1379-1391`（配合 `:1444-1454` 的 `terminal_outcome`、`:1094-1119` 的取消守卫、`:2103-2142` 的既有测试）
- **证据**（原文引用）：
  ```rust
  if state.admitted_keys.len() >= MAX_TRACKED_ACTION_KEYS {
      let Some(terminal_index) = state.admitted_key_order.iter().position(|candidate| {
          state
              .admitted_keys
              .get(candidate)
              .is_some_and(|admitted| admitted.terminal.is_some())
      }) else {
          return Err(ActionRejection::IdempotencyStateFull { action_id });
      };
  ```
  `Terminal::Succeeded` 也算 `terminal.is_some()`（`:1082-1087`、`:1644-1648`），所以被淘汰的正是"已经投递成功"的键。
  既有测试把这个行为钉死了：`idempotency_history_evicts_the_oldest_key_at_capacity`（`:2103-2142`）在淘汰后
  `admit_at(…, "bounded-0", …)` **成功**，注释写 `expect("the oldest idempotency key should have been evicted")`。
- **触发条件**：某个幂等键在终态（`Succeeded`）之后，全宿主又发生 `MAX_TRACKED_ACTION_KEYS`（4096）次成功受理，
  此后同一条动作被重放。键不是随机的，是按根消息稳定的：`runtime.rs:4995-5012`
  `format!("message:{message_id}:intent:{intent_index}")`——宿主重投同一条消息（NapCat 重投、宿主投递台账重试、
  planner 报错后重来）拿到的就是同一个键，这正是这条去重的设计目的。
- **后果**：键已被淘汰 → `admit_at` 不再返回 `Duplicate`，动作被当作**新动作**走完整条派发链 → 端口再执行一次 →
  同一句可见回复发第二次。同时 `runtime.rs:5266-5273` 的 `duplicate_action_already_succeeded`（"重复即已成功"）
  也失去依据。表是全宿主共享的（不按 scope 分桶），所以一个群的刷屏可以把另一个会话最近成功过的记忆挤掉。
- **建议修法**：给终态条目一个**最小保留期**（窗口内不可淘汰），或淘汰时优先取 `Failed`/`Indeterminate`、`Succeeded` 最后取；
  更彻底的做法是把幂等键拆成独立的有界 TTL 集合（与"预约"表分开）。
- **确定性**：`已复核`（淘汰逻辑、既有测试断言、`terminal_outcome` 的两处消费点均已读）
- **定级说明**（供父 agent 复核）：本仓口径把"重复可见消息"判 high（`docs/code-review-2026-09-16-full-tree.md:46`、
  `docs/review-2026-09-17/review-H3.md:175`）。我按"触发需要 4096 次成功受理这个**量**条件，不是单条消息就能触发，
  且 QQ 重投通常发生在秒级、追不上这个窗口"定为 medium；若按不变量口径应升 high，请复核后定。

### [medium] 授权位、限频、日限、冷却、陈旧世代在两台宿主里全部是默认值，`CoreHost` 也没有配置入口（新发现）
- **位置**：`crates/yunxi-core/src/channel.rs:68-72`；`crates/yunxi-core/src/arbiter.rs:504-517`、`:1306`、`:1332`、`:1373`、`:1178-1214`、`:630-651`
- **证据**（原文引用，`channel.rs:68-72` 是文档化的宿主接缝）：
  ```rust
  let arbiter = ActionArbiter::new(
      ActionArbiterConfig::default()
          .with_capabilities(adapter.capabilities())
          .with_execution_timer(adapter.execution_timer()),
  )
  ```
  另一台宿主同样：`plugins/model/src/yunxi/bridge.rs:1180-1187`
  `ActionArbiterConfig::default().with_capabilities(adapter.capabilities()).with_execution_timer(...)`。
  全仓 grep：`AuthorizationPolicy|allow_all()|deny_all` 在 `arbiter.rs` 之外**只剩** `lib.rs:131` 的 re-export
  （零个构造点）；`with_rate_limit` / `with_daily_limit` / `with_cooldown` / `with_generation` / `with_max_action_age`
  在 `arbiter.rs` 之外零命中。
- **触发条件**：无（配置层事实）——但这意味着 `arbiter.rs:506-517` 的 `allowed_actors` / `owner` 判据、`:523`/`:544`
  的两个授权位、`:1306-1330` 冷却、`:1332-1366` 限频、`:1368-1377` 日限在生产里**永远走"允许"分支**；
  `StaleReason::TooOld`（需 `max_action_age`）与 `StaleReason::GenerationMismatch`（需动作侧 `generation != config.generation`）
  也不可达：`ActionMetadata::with_idempotency_key`（`action.rs:158-172`）把 `generation` 写死 0、`expires_at` 写死 `None`，
  而 `with_generation`/`with_expiry` 全仓只有测试调用（`action.rs:1122` 起是测试模块）。生产里能真正触发的陈旧判据只剩
  `FutureIssued`（30s 时钟偏斜）。
- **后果**：读代码的人会认为"Core 会拒绝未授权的动作"——`AuthorizationPolicy` 是公开、有文档、有用例的策略类型
  （`arbiter.rs:415-568`、`:2845-2979`），但没有任何宿主能打开它，唯一被支持的宿主入口 `CoreHost` 只暴露
  `capabilities` 与 `execution_timer`（`channel.rs:62-80`，加上 `:131-138` 的 `set_capabilities`）。
  也就是说：这些判据是"检查了但没有任何宿主声明"的**死路**，不是越权面，但把它们当安全性质来读会误判现状。
- **建议修法**：给 `CoreHost` 加 `with_arbiter_config`/策略入口（或把策略挂到 `RuntimeConfig` 上），否则在
  `AuthorizationPolicy` 的文档里明确写"当前无宿主接线"。
- **确定性**：`已复核`（两处配置构造点、grep 计数、每个 `Option`/布尔守卫所在的判据均已读）
- **不必跟着改的一项**：`effect_ceiling` 在 arbiter 里同样恒为 `outward()`（`:641`），但 runtime 另有一条按任务算的档位
  在派发前生效（`runtime.rs:3634-3654`、`:2597-2618`），能力没有丢。

### [low] `allowed_conversations` / `allowed_people` 对 `Act` 不生效（新发现）
- **位置**：`crates/yunxi-core/src/arbiter.rs:526-557`
- **证据**（原文引用）：
  ```rust
  ProposedAction::Act(action) => {
      if !self.allow_act {
          return Err(AuthorizationFailure::ActionNotAllowed);
      }
      if let ActionScope::Person(person_id) = action.scope
          && action.actor() != Some(person_id)
  ```
  `Speak` 分支才查 `allowed_conversations`（`:527-533`）与 `allowed_people`（`:534-540`）；`Act` 分支两条都不查。
- **触发条件**：宿主配置 `with_allowed_conversations([C1])` + `allow_act(true)`，一个 `ActionScope::Conversation(C2)` 的
  工具动作被产出（C2 ∉ 白名单）。
- **后果**：动作通过授权判定并在 C2 上执行宿主工具——"声明了但没检查"的那一半，正是策略位应当挡住的面。
  今天两台宿主都没配置该策略（见上一条），所以影响为 0，属潜在面；一旦有宿主按 `AuthorizationPolicy` 的语义去用它，
  这条限制会被 `Act` 绕过。
- **建议修法**：把 `allowed_conversations`/`allowed_people` 改成按 `action.scope()` 统一判，而不是只在 `Speak` 分支里判。
- **确定性**：`已复核`（两个分支原文、`ActionScope` 的取值与 `ActAction.scope` 的入口均已读）

### [low] `ActionDescriptor::new` / `for_scopes` 把 `may_carry_foreign_text` 设成 `false`，与该字段声明的 fail-closed 默认（`true`）相反（新发现）
- **位置**：`crates/yunxi-core/src/arbiter.rs:96-117`（serde 默认与文档）对照 `:240`、`:255`（两个构造器）
- **证据**（原文引用）：
  ```rust
  #[serde(default = "default_may_carry_foreign_text")]
  pub may_carry_foreign_text: bool,
  ```
  ```rust
  capability,
  allowed_scopes: None,
  tool: None,
  effect: EffectScope::outward(),
  may_carry_foreign_text: false,      // ActionDescriptor::new / for_scopes
  ```
  字段文档（`:99-101`）写的是 `it defaults to true, so a forgotten declaration cannot quietly earn a wider ceiling`。
- **触发条件**：宿主用结构体更新语法或直接字段赋值声明工具，而不是 `ActionDescriptor::tool(...)`
  （字段全部 `pub`）：`ActionDescriptor { capability: ActionCapability::Act, tool: Some("web.fetch".into()), ..ActionDescriptor::new(ActionCapability::Act) }`。
- **后果**：消费点 `runtime.rs:2576-2587`
  ```rust
  let carries_foreign_text = arbiter.config().capabilities.may_carry_foreign_text(operation).unwrap_or(true);
  ```
  拿到 `false` → 该任务不记进 `foreign_text_roots` → `effect_ceiling_for`（`runtime.rs:2597-2618`）仍返回 `outward()`
  → 后续轮次可以**在读过外部文本的情况下以她的名义向外说**，正是这个字段存在的目的被静默绕过（方向是 fail-open）。
  仓内两台宿主都走 `ActionDescriptor::tool(name, effect, foreign)`（`plugins/model/src/yunxi/delivery.rs:1549`、
  `apps/yunxi-cli/src/lib.rs:670`），所以今天不受影响。
- **建议修法**：两个构造器改成 `true`（与 serde 默认、与文档一致），或者把该字段设为私有、只允许 `tool()` 设置。
- **确定性**：`已复核`（两个构造器、serde 默认、消费点与档位推导均已读）

### [low] `MAX_RATE_LIMIT_WINDOW_ENTRIES` 会静默把配置的 `max_actions` 压到 4096，并给出 `retry_at = now`（新发现）
- **位置**：`crates/yunxi-core/src/arbiter.rs:1360-1365`（配合 `:1332-1359`）
- **证据**（原文引用）：
  ```rust
  if state.rate_events.len() >= MAX_RATE_LIMIT_WINDOW_ENTRIES {
      return Err(ActionRejection::RateLimitExceeded {
          action_id,
          retry_at: now,
      });
  }
  ```
- **触发条件**：宿主配置 `RateLimit::new(max_actions, window)` 且 `max_actions > 4096`（例如 10000/小时），窗口内受理数到 4096。
- **后果**：有效上限被静默改成 4096（比配置更严，fail-closed，不会漏放），但拒绝形状是"限频到 `now` 为止"——
  `driver.rs:641-651` 把 `RateLimitExceeded` 当可重试，重试仍会被拒，直到条目按窗口老化；**没有**任何提示说明
  "你配的上限超过了 core 的容量"。今天无宿主配置 rate_limit（见第二条 finding），所以只是配置面的坑。
- **建议修法**：把容量上限并进配置校验（`max_actions > MAX_RATE_LIMIT_WINDOW_ENTRIES` 时拒绝配置或按需分桶），
  或让 `retry_at` 取最老条目的 `+window` 而不是 `now`。
- **确定性**：`已复核`（窗口弹出、`max_actions` 与容量两个上限、拒绝分支与消费点均已读）

### [low] 注释仍引用不存在的 `ActionClass::Commitment`（重报，已验证）
- **位置**：`crates/yunxi-core/src/arbiter.rs:1226-1233`（引文在第 1228 行）
- **证据**（原文引用）：
  ```rust
  // (`ActionClass::Expression` / `::Commitment` / `::Silence`) rather than
  ```
  `ActionClass` 只有 `Expression` / `Act` / `Silence`（`action.rs:950-973`），且 `:969-972` 的注释专门写
  "台账 §1 的第四个抽象'承诺'**不在这里**"。
- **触发条件**：无（声明层）。
- **后果**：无功能影响；它位于"档位豁免"这条安全判据的正上方，会误导下一个改这条判据的人去找一个不存在的分类。
- **建议修法**：把 `::Commitment` 换成 `::Act`（或直接删掉这一段）。
- **确定性**：`已复核`

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P1 medium（`review-P1.md:129-153`） | 按"宿主有没有 Tokio reactor"决定要不要执行超时 → 自建 executor 的宿主静默失去预算 | **已修**（形态改变，问题消失） | 现在 `arbiter.rs:1509-1516`：`execution_timer == Undeclared` 且要预算 → 显式 `ExecutionTimerUnavailable`（在任何 `await` 之前）；`ExecutionTimer` 定义 `:596-603`、默认 `:640`；宿主声明点 `channel.rs:34-36`、`bridge.rs:1183-1187`。`tokio::runtime::Handle::try_current` 已从**生产代码**里消失（`:1-1730` 零命中；唯一命中 `:2458` 是那条判据用例的文档注释，写的是"旧形态 1"，并注明变异验证方式 `:2468`）。CLI 宿主真的建了 Tokio runtime（`apps/yunxi-cli/src/lib.rs:448-452` + `CliExecutor`），不再是"为了 CLI 猜" |
| P1 low（`review-P1.md:178-190`） | 注释引用不存在的 `ActionClass::Commitment` | **仍在** | `arbiter.rs:1228`（见 findings 末条） |
| P1 §不是问题（`review-P1.md:197-201`） | `arbiter.rs:522-531` / `:2626-2629` 是"收进来"不是平台特判 | 仍是（行号位移，判定不变） | `:547-557`（`PersonScopeRequiresActor`）、`:2807-2843`（用例）；`tool_person_scope_actor_mismatch` 仍是宿主符号，core 零命中 |
| P1 §不是问题（`review-P1.md:202-204`） | `EnvironmentCapabilities::all` 文档提 QQ/NapCat AV bridge 只是举例 | 仍是（行号位移） | `:314-327`（`all()` 本身只构造 `Speak`/`Act`，`:323-327`） |
| 上一轮判定 `delivery.rs` / `channel.rs` 干净 | — | **复核后仍干净** | `delivery.rs:1-80`、`channel.rs:1-382`；`channel.rs` 新增的 `CoreHost` 已被 `apps/yunxi-cli` 接上（`CoreHost::new` @ `apps/yunxi-cli/src/lib.rs:585`），接缝本身没有放行绕过（见 §3.11） |
| 全树 #31（`full-tree:557-559`，`model/interrupt.rs`） | 出站记录可被立即淘汰 → 去重记忆丢失、同键重提交真的发第二次 | **同形、不同表**：core 侧 arbiter 的淘汰只在容量满时发生，且只淘汰终态条目 | `arbiter.rs:1379-1391`；两者是独立实现，本片把它作为第一条 finding 重新取证 |

## 3. 已确认不是问题（有价值的否定结论）

1. **限频表没有 key，所以不存在"大量不同 key 打爆表 / 挤掉别人的计数"的淘汰攻击面。**
   `ArbiterState.rate_events: VecDeque<DateTime<Utc>>`（`:1067-1074`）**不按 key 分桶**，一个动作一个时间戳；
   上限 4096，且每次受理前按窗口弹出（`:1341-1347`），满了就拒（`:1360-1365`，fail-closed）。
   代价是它是一份**全宿主共享**的额度：一个会话刷屏会耗掉所有人的窗口，别人的拒绝形状与"自己超了"完全一样。
   这是"全局上限"语义（`RateLimit` 不带 scope，`RateLimitExceeded` 也不带 scope），不是可绕过的限频；
   且今天没有宿主配置它（见 findings 第二条）。
2. **限频/冷却/日限的时间源是传入的 `now: DateTime<Utc>`**（`:1332-1377` 全程用 `now`，不读时钟）✓。
   `dispatch`（`:1457-1459`）与 `dispatch_with_timeout`（`:1474-1482`）这两个便利入口确实读 `Utc::now()`，
   但同一文件提供了确定性对应物 `dispatch_at`（`:1485-1492`）与 `admit_at`/`validate_at`，且 runtime 与两台宿主
   本来就要墙钟——不构成简述 §2.7 意义上的"core 内部读时钟"。
3. **`ExecutionTimer` 默认 fail-closed** ✓：`Undeclared` 是 `#[default]`（`:596-603`）、`ActionArbiterConfig::default`
   也是它（`:640`）；要预算而宿主没声明时，在**任何 `await` 之前**返回 `ExecutionTimerUnavailable`（`:1509-1516`），
   既不是 panic 也不是静默无预算等待；不需要预算的入口（`dispatch`/`dispatch_at`）不检查它，语义正确。
4. **超时/取消不会留下"半执行且无记录"的状态**：超时分支先 `mark_terminal(Indeterminate)` 再 `disarm`（`:1611-1628`）；
   "调用方 future 被 drop"这条路径由 `DispatchReservationGuard::drop`（`:1112-1119`）兜住，结果同样是
   `Indeterminate` → 之后同键重放得到 `Duplicate` 而不是第二次投递（用例 `:2235-2280` 钉住）。
   预算被 resolver 与 port **共用**（`:1535-1551`、`:1606-1632`，`remaining` 取 `deadline - now`），方向是保守的。
   `Deferred`（`:1659-1661`）与 `retryable` 端口错误（`:1666-1667`）会释放预约——这是契约里"没有跨过副作用边界"的
   那一档，端口自己声明，不是 core 漏判。
5. **`ActionPort` 两个方法的默认实现都返回不可重试的端口错误**（`:1007-1017`），不是"当作成功"✓（用例 `:3267-3289`）。
6. **契约错配在类型上写不出来**：`PortAnswer<T>` / `ExpressionPortFuture` / `ActPortFuture`（`:944-996`）+
   唯一分流点 `port_call()`（`:1583-1605`，无兜底 match）✓；`PortCall::Silence` 走不到（Noop 在 `:1572-1574` 早退），
   真走到也只给 `Deferred`，不假装端口回答过。
7. **`StaleReason` 四个变体都有生产者**（`:1178-1214`：`FutureIssued`/`Expired`/`TooOld`/`GenerationMismatch`）。
   `TooOld` 与 `GenerationMismatch` 需要宿主配置（见 findings 第二条），但生产者在，不是死变体。
8. **`EffectScope::within` 的"读永远在档位内"是有意的**（`:204-222` + 文档 `:204-215` + 用例 `:2659-2723`），
   不是越权面：读不改世界，档位管的是写。
9. **"宿主声明了某能力"与"动作真的需要它"一一对应**：`capability_for`（`:1704-1710`）Speak→`Speak`、Act→`Act`，
   `validate_at` 用 `capabilities.supports(capability, scope)`（`:1217-1225`）；工具再叠一层**按名字的声明**
   （`:1240-1255`），未声明 → `Unauthorized`，声明了按宿主给的 `effect` 判档位。没有"声明了却不检查"的能力位。
10. **`delivery.rs` 全文只有类型 + 一个用例，没有路由判定逻辑**（`1-80`）：`DeliveryRoute` 就是
    `(ConversationId, ConversationKind)`，"A 的回复投给 B"不可能由 core 造成——解析权完全在宿主适配器。
    唯一值得记的一点：arbiter 解析出的路线**被丢掉**（`:1555-1556` `Ok(_route) => {}`），core 也不拿
    `ExpressionOutcome::Delivered { conversation_id }` 与它对账；仓内两台宿主的 resolver 与 port 是**同一个适配器对象**
    （`channel.rs:73`、`bridge.rs:1178-1186`），所以今天不存在错投。只有"port 与 resolver 是两个不同对象"的未来宿主
    才可能错投而 core 看不见——这是接缝的语义边界，不是当前缺陷。
    群里 `Group + person_id` 的拒绝是宿主投递语义规则（有意），按简报未报。
11. **`channel.rs` 的接缝没有给宿主新的越权手段**：`adapter()`（`:163-166`）返回的是宿主自己传进来的对象
    （`CoreHost::new` 的第三个参数），宿主本来就能直接调用它——"core 判定之外的动作"从来是宿主自己的副作用
    （设计契约第 1/2 条），不是绕过 arbiter。四个入口 `submit`/`process_event`/`process_event_observed`/`process_next`
    （`:83`、`:89`、`:109`、`:147`）都经 `runtime.process_*_with_planner_and_actions(..., &self.arbiter, self.adapter.as_ref())`，
    arbiter 与 port 用的是同一个 adapter。`services_with_model`（`:176-178`）是纯转发。
12. **`CoreHost::set_capabilities` 会丢受理账本，但不构成本轮 finding**：`:131-138` 用 `arbiter.config().clone()`
    重建 arbiter → 幂等/冷却/限频/日限计数全部清零。文档已明写这件事（`:124-130`），取 `&mut self`（不存在并发在途派发），
    仓内唯一调用方 `apps/yunxi-cli/src/lib.rs:646-653`、`:671` 只在 builder 阶段调用。
    若将来有宿主在轮中改能力，就会重现第一条 finding 的重复投递面——建议给它在轮中加一道守卫。

## 4. 未决线索（未升级为 finding）

- **同名工具被声明两次时取"第一条"**：`EnvironmentCapabilities::declaration_of` 用 `.find()`（`:401-405`），
  而 `EnvironmentCapabilities::new`（`:330-337`）与宿主的 `actions.extend(...)`（`plugins/model/src/yunxi/delivery.rs:1543-1552`）
  都不去重——只有 `with_action`（`:339-345`）按整条相等去重。若某宿主先声明宽松档位、后声明收紧档位，
  生效的是**先出现的那条**。仓内无宿主重复声明同名工具（QQ 宿主重复的是两条完全相同的 `Speak`，无害）。
  要定"取第一条还是取最严"属产品口径，缺这条口径我不升级为 finding。
- **`EnvironmentCapabilities::new` 不去重 vs `with_action` 去重**（`:330-345`）：今天只浪费一次比较，无功能影响；
  统一与否属风格问题。
- **`dispatch_with_timeout` 的预算为 0 时的错误形状**：`execution_timeout = Duration::ZERO` 且目标是"说给某人"时，
  `remaining = 0` 会让 `tokio::time::timeout(0, resolve)` 先失败，报的是 `DeliveryResolutionFailed{…timed out after 0ms}`（`:1535-1551`）
  而不是"预算耗尽"或 `ExecutionTimerUnavailable`。是否需要区分，取决于 `runtime` 的 `action_dispatch_timeout_for_elapsed`
  会不会算出 0（那是 runtime 分片的事）；本片只记证据，不定性。
- **上一轮 P2 的 high"派发成功后 `resolve_due_open_loop(...)?` 抛 Err → 已投递的消息连同 actions/feedback 全丢"**（`runtime.rs`）
  会不会经由第一条 finding 变成二次投递？需要 runtime 侧审查员确认"宿主收到 planner error 后是否会用同一个稳定键重投"，
  本片无权判定。
