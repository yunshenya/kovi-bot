# 分片：identity-ports

**覆盖**（逐行读完，含各自 `#[cfg(test)]` 之后的测试段）：
- `crates/yunxi-core/src/identity.rs:1-787`（`domain_id!` 宏与 7 个 id、`Owner` 与 `parts/from_parts`、`PlatformId`、`ExternalIdentity`、`ConversationKind`、`ConversationMember` 与其校验、`ExternalConversation`、`validate_platform_id`/`validate_external_id`、`ExternalReferenceError`）
- `crates/yunxi-core/src/conversation.rs:1-630`（`AutonomyPolicy`、`ConversationLifecycle` 全部状态迁移、`push_person` 上限）
- `crates/yunxi-core/src/ports.rs:1-1112`（8 个 Store trait + 各自 `*Future`/`*Error`/`Unavailable*` 兜底、`CoreServices`、`Clock`/`SystemClock`、`DEFAULT_OPEN_LOOP_CLAIM_LEASE`）
- `crates/yunxi-core/src/lib.rs:1-297`（crate 文档、模块表、全部 `pub use`）
- `crates/yunxi-core/src/delivery.rs:1-80`
- 取证另读（跨 crate，均在证据里标行号）：`runtime.rs`（`reinforce`/`let _` 写点/`planner_input_with_context`）、`action.rs`、`world_model/{mod,environment}.rs`、`apps/yunxi-cli/src/{state,lib}.rs`、`plugins/model/src/yunxi/{goal_store,open_loop_store,identity_store,memory_store,memory_trace_store,delivery,delivery_ledger}.rs`。未修改任何文件（唯一写入是本报告）。

**基线**：d130798

---

## 1. findings

### [medium] `MemoryStore::reinforce` 不收 `now`——core 唯一一个"由端口自己读系统时钟"的状态变更，衰减基准不在调用方的时间轴上 —— （新发现）

- **位置**：`crates/yunxi-core/src/ports.rs:570-573`（签名）；同一方法的文档 `ports.rs:539-565`；调用点 `crates/yunxi-core/src/runtime.rs:2251-2260`；宿主实现 `plugins/model/src/yunxi/memory_store.rs:438`
- **证据**（原文引用）：
  ```rust
  /// decayed  = decay(importance, now - strength_updated_at)
  /// raised   = decayed + gain
  /// 落库     = (min(raised, MAX_MEMORY_IMPORTANCE), strength_updated_at = now)
  fn reinforce(&self, scope: MemoryScope, id: MemoryId, gain: u8) -> MemoryStoreFuture<'_, bool> {
  ```
  宿主只能自己造 `now`（`plugins/model/src/yunxi/memory_store.rs:438`）：
  ```rust
  let now = Utc::now();
  ```
  调用点手里就有 core 的 `now`，却在调用时把它丢掉了（`runtime.rs:2254-2260`，同函数 `:2230` 用的是 `occurred_at: now`）：
  ```rust
  let _ = crate::ports::MemoryStore::reinforce(
      services.memory.as_ref(),
      scope,
      memory_id,
      gain,
  )
  ```
- **触发条件**：任何以非墙钟 `now` 驱动 core 的调用——回放/补写历史事件、注入式确定性测试（`ports.rs:865` 的 `Clock` 文档正是为此而写）；或宿主进程时钟与 core 传入的 `now` 不同源。
- **后果**：`decayed_strength(importance, elapsed, …)` 里的 `elapsed = 宿主系统时钟 − baseline`，而"现在"是 core 决定的，端口却拿不到——同一次强化在不同驱动时间下得到不同的强度；`strength_updated_at` 也由另一路时钟写，与 core 同一轮里写下的 `MemoryTrace.last_seen`（用的是 core 的 `now`，`runtime.rs:2230`）不同源。今天两个宿主的墙钟与 core 同进程，所以业务行为正确；这是**契约与可测性**缺陷，不是当下的错误值。
- **建议修法**：给 `reinforce` 加 `now: DateTime<Utc>` 参数并让调用点传 core 的 `now`（与 `OpenLoopStore::claim_due/defer/resolve/cancel/recover_stale_triggered` 一致，`ports.rs:451-471`）；`strength_updated_at` 由 core 传入的时间写。
- **确定性**：`已复核`（签名、文档算式、调用点、宿主 `Utc::now()` 均已读到原文）

---

### [medium] crate 根上 `MAX_TOOL_NAME_*` 被 glob 静默遮蔽：同名两个常量、值不同（256/128 vs 128/64），根上拿到的是另一个 —— （新发现）

- **位置**：`crates/yunxi-core/src/lib.rs:120` 与 `:125`；两个定义 `crates/yunxi-core/src/action.rs:22-23`、`crates/yunxi-core/src/world_model/environment.rs:13-14`（经 `world_model/mod.rs:123-124` 进入 glob）
- **证据**（原文引用）：
  ```rust
  pub use world_model::*;                       // lib.rs:120
  ...
      MAX_TOOL_INPUT_BYTES, MAX_TOOL_INPUT_CHARS, MAX_TOOL_NAME_BYTES, MAX_TOOL_NAME_CHARS, PortCall,
  ```
  ```rust
  pub const MAX_TOOL_NAME_BYTES: usize = 256;   // action.rs:22
  pub const MAX_TOOL_NAME_CHARS: usize = 128;   // action.rs:23
  pub const MAX_TOOL_NAME_BYTES: usize = 128;   // world_model/environment.rs:13
  pub const MAX_TOOL_NAME_CHARS: usize = 64;    // world_model/environment.rs:14
  ```
  实测（用本仓 `target/debug/deps/libyunxi_core-*.rlib` 编了一个探针，`rustc --extern yunxi_core=…`）：
  ```
  root  MAX_TOOL_NAME_BYTES = 256 / CHARS = 128
  world MAX_TOOL_NAME_BYTES = 128 / CHARS = 64
  actn  MAX_TOOL_NAME_BYTES = 256 / CHARS = 128
  ```
- **触发条件**：任何从 crate 根引用 `yunxi_core::MAX_TOOL_NAME_CHARS` 去校验 `world_model` 那一侧工具名（`RuntimeLoad`/`ToolHealth`/`EnvironmentUpdate`，`environment.rs:192-198` 用本地 64 字符上限）的宿主或未来的 core 代码。
- **后果**：显式 `pub use` 静默压过 glob，根上的名字是 action 的 256/128，`world_model::MAX_TOOL_NAME_*` 从根上不可达；两边对"工具名多长算合法"给出 2 倍差的口径。失败是响的（`environment.rs` 会返回校验错误，不会静默入库），但**改一个常量不会影响另一个**，且读文档的人会以为只有一个。这是一处 API 陷阱而非数据损坏。
- **建议修法**：world_model 那两个改名（如 `MAX_ENVIRONMENT_TOOL_NAME_BYTES/CHARS`，与邻居 `MAX_ENVIRONMENT_TOOLS` 同风格），或让 `world_model` 复用 `action` 的常量——**需要产品/口径决策：两处到底该不该是同一个上限**。重复定义在 `world_model` 分片，本片只报门面遮蔽，请与拥有 `environment.rs` 的审查员去重。
- **确定性**：`已复核`（同名不同值的两处定义 + 编译期解析结果均已实测）

---

### [low] `Clock` / `SystemClock` 全仓零消费：core 承诺的"可注入时钟"接缝不存在 —— （新发现）

- **位置**：`crates/yunxi-core/src/ports.rs:865-877`（定义）、`crates/yunxi-core/src/lib.rs:257`（唯一的另一处提及＝re-export）
- **证据**（原文引用）：
  ```rust
  /// Time source used by domain services that need deterministic tests.
  pub trait Clock: Send + Sync {
      fn now(&self) -> DateTime<Utc>;
  }
  ```
  全仓 grep `\bClock\b` 只有三处命中：`ports.rs:866`（trait 定义）、`ports.rs:873`（`impl Clock for SystemClock`）、`lib.rs:257`（re-export）——没有任何 `dyn Clock` 字段、没有调用点、`CoreServices`（`ports.rs:215-231`）也没有这个字段。与此同时 `CoreServices` 的文档写着（`ports.rs:211-214`）：
  ```rust
  /// The fields intentionally mirror the architecture document: every Core
  /// boundary is present in the service container and can be replaced by a
  /// host adapter.
  ```
  而 core 自己的生产路径直接读系统时钟：`runtime.rs` 在 `#[cfg(test)]`（`:5035`）之前有 **42** 处 `Utc::now()`，例如 `runtime.rs:989`：
  ```rust
  ticks: crate::TickScheduler::new(config.ticks, Utc::now()),
  ```
- **触发条件**：无（声明层）；任何想按 `Clock` 文档注入确定性时钟的宿主/测试。
- **后果**：core 的时钟边界只存在于文档里——宿主实现了 `Clock` 也不会被任何东西调用，`CoreServices` 的"每个 boundary 都在容器里"这句话对时钟不成立。附带说明：`runtime.rs` 那 42 处直接读钟属 `runtime.rs` 分片（简报 §2.7 的正面违反），本片只负责"端口侧根本没有这个接缝"。
- **建议修法**：二选一——(a) 把 `Clock` 收进 `CoreServices` 并让 runtime 的全部取时走它（同时兑现 §2.7 的确定性）；(b) 若确定不做注入，删掉 `Clock`/`SystemClock` 与 `lib.rs:257` 的导出，别把它留在公共 API 里当承诺。
- **确定性**：`已复核`（全仓命中数、42 处生产取钟计数、`CoreServices` 字段表均已核）
- **旧账说明**：`docs/review-2026-09-17/review-CLI.md:265` 在端口覆盖表里记过一句"`Clock` | `ports.rs:713` | 没用到；CLI 显式传时间戳"——那处是 CLI 视角的覆盖备注，没有当 finding 报，本片把它复核成"全仓零消费"。

---

### [low] 端口"不可用"有四种不同表达，宿主无法统一区分"没接这个端口"与"存储坏了" —— （新发现）

- **位置**：`crates/yunxi-core/src/ports.rs:597-606`、`:199-207`、`:609-613` vs `:625-630`
- **证据**（原文引用）：
  （1）两个 Store 有专门的变体：
  ```rust
  #[error("conversation-member store is unavailable")]
  Unavailable,                                  // ports.rs:420-421；GoalStoreError 同形，:124-125
  ```
  （2）另五个兜底把"没接"伪装成"存储失败"，靠一个假错误源（`ports.rs:597-606` 的 `UnavailablePortError`）：
  ```rust
  Err(MemoryStoreError::storage(UnavailablePortError(
      "memory store is unavailable",
  )))                                           // ports.rs:641-645；Identity :673-677、OpenLoop :733-737、Relation :819-823、Affect :840-844 同形
  ```
  （3）两个兜底**静默成功**：`UnavailableCalibrationStore::load` 返回 `Ok(Vec::new())`、`save` 返回 `Ok(())`（`ports.rs:199-207`）；`UnavailableMemoryTraceStore::list` 返回 `Ok(Vec::new())`、`delete` 返回 `Ok(false)`（`:616-623`、`:632-634`）。
  （4）同一结构自己的文档与行为不符——`ports.rs:609-613` 写：
  ```rust
  /// 它**不报错**：痕迹是"更懂她"的加分项，不是她能不能回话的前提。
  ```
  但 `upsert` 是唯一会报错的那个（`ports.rs:625-630`）：
  ```rust
  Box::pin(async { Err(crate::TraceError::Store("没有痕迹存储".to_owned())) })
  ```
- **触发条件**：宿主/框架想按 store 判断"这个端口装了没有、要不要降级/告警"（例如把 `Storage` 归到"存储故障"的监控口径）；或按 `ports.rs:611` 的文档假定痕迹兜底不会返回 `Err`。
- **后果**：同一个语义（"端口未安装"）在 8 个 Store 里分别是 `Unavailable` 变体 / `Storage(假 source)` / 静默空值；匹配 `Storage` 的告警会把"没接线"报成"库坏了"，而 `Unavailable` 的匹配分支（`GoalStore`、`ConversationMemberStore`）对另外五个 Store 永远不成立。`CalibrationStore` 的兜底更是让"没装"与"账本是空的"不可区分（其行为在 `ports.rs:226` 有注释背书，属有意降级，但形态与 GoalStore 的显式 `Unavailable` 不一致）。
- **建议修法**：给全部 8 个 `*StoreError` 统一一个 `Unavailable` 变体（或统一成"显式错误"），删掉 `UnavailablePortError` 这个假 source；顺手把 `ports.rs:611` 改成"`upsert` 会返回 `Err`，读侧按空集降级"。
- **确定性**：`已复核`（8 个兜底的每个方法实现与两处文档原文都读过）

---

### [low] 门面两处一致性缺口：`MemoryTraceStoreFuture` 未导出、`with_memory` 缺 `#[must_use]` —— （新发现）

- **位置**：`crates/yunxi-core/src/ports.rs:516-517`、`:293-296`；`crates/yunxi-core/src/lib.rs:255-262`
- **证据**（原文引用）：
  （1）其余 9 个 `*Future` 别名都在根上（`lib.rs:161`、`:184`、`:256-261` 等），唯独实现 `MemoryTraceStore` 必须用到的这个不在（`ports.rs:516-517`）：
  ```rust
  pub type MemoryTraceStoreFuture<'a, T> =
      Pin<Box<dyn Future<Output = Result<T, crate::TraceError>> + Send + 'a>>;
  ```
  宿主因此只能写全路径（`plugins/model/src/yunxi/memory_trace_store.rs:136`、`:178`、`:266` 三处）：
  ```rust
  ) -> yunxi_core::ports::MemoryTraceStoreFuture<'a, Vec<MemoryTrace>> {
  ```
  （2）`CoreServices` 的 10 个 `with_*` 里只有 `with_memory` 没有 `#[must_use]`（`ports.rs:293-296`，对比同文件 `:280`、`:286`、`:298`、`:304`…）：
  ```rust
  pub fn with_memory(mut self, memory: Arc<dyn MemoryStore>) -> Self {
      self.memory = memory;
      self
  }
  ```
- **触发条件**：（1）宿主实现 `MemoryTraceStore`（这是它必须实现的端口之一）；（2）把 `services.with_memory(store);` 写成一条语句而不是链式返回。
- **后果**：（1）公共 API 的"实现这个 trait 所需的类型"少一个出口，宿主被迫依赖 `ports` 子模块路径（不算错，但与另外 9 个不一致，且改子模块路径就是破坏性变更）；（2）写成语句时编译静默通过，配置的 store 被丢掉、runtime 退回 `UnavailableMemoryStore`——这类错误在其他 9 个 `with_*` 上会被 `#[must_use]` 拦下。今天仓内调用点（`runtime.rs:11488`、`:11608`、`:11736`、`:14090`）全是链式，未触发。
- **建议修法**：`lib.rs:255` 的 `pub use ports::{…}` 补 `MemoryTraceStoreFuture`；`ports.rs:293` 补 `#[must_use]`。
- **确定性**：`已复核`（逐个核了 10 个 `with_*` 的属性与 10 个 `*Future` 的导出表，并核了宿主的 3 处全路径写法）

---

### [low] `MemoryStore::reinforce` 的默认实现静默空转，而它唯一的调用点把返回值丢掉 —— （新发现）

- **位置**：`crates/yunxi-core/src/ports.rs:567-573`；唯一调用点 `crates/yunxi-core/src/runtime.rs:2254-2260`
- **证据**（原文引用）：
  ```rust
  /// 默认返回 `Ok(false)`（"这个宿主还不支持强化"），和 [`GoalStore`] 那些
  /// 默认方法同一条规矩：端口没上线时宿主照样编译、照样跑，退化成"不强化"
  /// 而不是报错。那条记忆的强度此后只按 [`crate::decayed_strength`] 淡下去。
  fn reinforce(&self, scope: MemoryScope, id: MemoryId, gain: u8) -> MemoryStoreFuture<'_, bool> {
      let _ = (scope, id, gain);
      Box::pin(async { Ok(false) })
  }
  ```
  ```rust
  let _ = crate::ports::MemoryStore::reinforce(   // runtime.rs:2254
      services.memory.as_ref(),
      scope,
      memory_id,
      gain,
  )
  .await;
  ```
- **触发条件**：宿主实现了 `MemoryStore` 但没覆写 `reinforce`，**且**装了能返回 `Reinforced` 的痕迹存储（`runtime.rs:2247` 的 `TraceAbsorption::Reinforced` 分支）。
- **后果**：那条路径静默不生效——记忆不被强化，只按 `decayed_strength` 淡下去，正是 `ports.rs:549-553` 明确要避免的"强化等于白做"；而 `let _ =` 让 core 连"没生效"都不记录，布尔值与 `Ok(false)` 的"没找到/不支持"三种情况在运行时全部不可观测。今天没有宿主命中：`plugins/model` 覆写了它（`memory_store.rs:1183-1192`），CLI 实现了 `MemoryStore` 但只有 `remember/recall/forget` 三个方法（`apps/yunxi-cli/src/state.rs:739-750`）且没装痕迹存储（`lib.rs:1169-1173` 只装 memory/open_loops/relations/affect），所以 `Reinforced` 分支到不了。是**为下一个宿主留的静默陷阱**，不是当下故障。
- **建议修法**：调用点不要丢弃返回值——`Ok(false)` 落一条 warn/计数（"这个宿主不支持强化"应当可观测）；或把默认实现改成显式 `Err(Unsupported)`，让"没覆写"在第一次强化时就响亮暴露。
- **确定性**：`已复核`（默认实现、调用点、两个宿主的实现/装配均已核；CLI 的不命中路径逐段走过）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P1 §已确认（identity.rs） | `ConversationId`/`PlatformId`/`ExternalIdentity`/`ExternalConversation` 无平台泄漏、无平台名枚举 | 结论不变，仍在 | `identity.rs:12-82`（id）、`:160-225`（PlatformId）、`:489-509`（字符集校验）、`:227-277`/`:428-487`（两个外部引用类型） |
| P1 §已确认（conversation.rs / ConversationKind） | `Direct/Group/System` 是通用概念；`Group + person_id` 被拒是投递语义规则 | 结论不变，仍在 | `identity.rs:279-317`、`conversation.rs:73-88` |
| P1 §已确认（ports.rs 8 个 trait） | 8 个 Store trait 没有一个签名逼宿主暴露平台概念 | 结论不变，仍在（逐签名复核，见 §3.1） | `ports.rs:24-31`、`:36-47`、`:92-115`、`:148-166`、`:344-358`、`:384-411`、`:437-484`、`:519-574` |
| P1 §已确认（GoalStore 默认方法） | 默认方法全返回 `Unavailable`，判为可接受的设计取舍 | 仍在；但注意 `MemoryStore::reinforce` 的默认是 `Ok(false)`（静默成功），形态不同，见本轮第 6 条 | `ports.rs:95-115`、`:144-146`（对比 `:567-573`） |
| P1 §已确认（delivery.rs 全文） | `DeliveryResolver` 无宿主类型 | 结论不变，仍在 | `delivery.rs:9-54` |
| review-CLI.md:265 | `Clock` 没用到 | 仍在，且复核为**全仓 0 消费**（升格为本轮 finding 3） | `ports.rs:865-877`、`lib.rs:257` |
| core-purity §4:216-217 | 同 P1：ports/identity/conversation 干净 | 结论不变 | 同上 |
| P-A / P-B（`voice`/`sing`/`sticker`，旧报告引 `lib.rs:65`） | QQ 媒介分类写进 core 对外类型 | **已修**（`d96d93c`）：core 里 `sticker_label`/`is_sing`/`MAX_STICKER_LABEL_CHARS` 只剩注释一处，`lib.rs` 导出的是 `HostForm`/`HostMedium` 那一套 | `event.rs:1778`（仅注释）、`lib.rs:124`（`HostMedium`）、`lib.rs:170`（`HostForm`） |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **8 个 Store trait 仍然无平台泄漏**（复核 P1 的结论，含本轮新增的 `CalibrationStore`）：8 个 trait 的全部方法与参数类型是 `PersonId`/`ConversationId`/`Owner`/`MemoryScope`/`MemoryQuery`/`MemoryDraft`/`Goal`/`GoalDraft`/`OpenLoop(Draft)`/`AffectState`/`RelationState`/`ConfidenceRecord`/`ExternalIdentity`/`ExternalConversation`/`ConversationMember`/`DateTime<Utc>`/`usize`，没有任何平台消息 id、素材库、媒介名或群/好友语义（`ports.rs:24-31,36-47,92-115,148-166,344-358,384-411,437-484,519-574`）。第二宿主 `apps/yunxi-cli` 只实现其中 4 个（`lib.rs:1169-1173`）也不缺任何东西。
2. **全部 18 处 `Pin<Box<dyn Future<…>>>` 别名都带 `+ Send`**（本片 10 个＝`ports.rs` 9 个 + `delivery.rs:10`；另有 `planner.rs:2069`、`model/media.rs:15`、`model/intrinsic/runtime.rs:20`、`driver.rs:249`、`mind/ports.rs:15,17`、`mind/snapshot.rs:817`、`executive/persistence.rs:20`）：没有"缺 `Send` 让宿主 tokio task 起不来"的契约错误。
3. **"查不到"与"存储坏了"在端口层是分开的**：`get` 一律 `Result<Option<T>>`（`ports.rs:28,100,394-398,446`），`list/recall/claim_due` 一律 `Result<Vec<T>>` 且空集＝"无匹配"（`:104,400-404,448-452,530`），`remove/delete/forget` 一律 `bool`（`:406-410,112,532`），变更类操作才有 `NotFound`（`GoalStoreError:126-127`、`OpenLoopStoreError:493-494`）。`IdentityStore` 返回 `PersonId`（非 `Option`）**不是**混用：它是 get-or-create——宿主首次见到外部身份就建规范人/会话（`plugins/model/src/yunxi/identity_store.rs:1977-2031`、`:2120-2149`），所以"没找到"在语义上不存在。
4. **每个错误变体都有真实生产者**（针对简报里"变体是否有生产者"的问法做了逐个反查）：`IdentityStoreError::ConversationKindMismatch` 由 `ensure_kind`（`identity_store.rs:2834-2842`，调用点 `:2116`）产生；`DeliveryResolutionError::Unavailable`/`Failed` 由宿主适配器产生（`plugins/model/src/yunxi/delivery.rs:557,563,569`），core 侧对两者分别处理（`arbiter.rs:1556-1570` → `TargetUnavailable` / `DeliveryResolutionFailed`），不是装饰性区分。
5. **`Owner` 的落盘拼写只有一处，没有漂移**：写侧 `owner.parts()`（`plugins/model/src/yunxi/goal_store.rs:446-448`、`open_loop_store.rs:893-895`），读侧 `Owner::from_parts`（`goal_store.rs:486`、`open_loop_store.rs:1056`），`identity_store.rs` 已无第三份（grep `from_parts`/`owner_parts` 无命中）。`durable_owner`（`goal_store.rs:455-457`、`open_loop_store.rs:902-904`）那个 match 是给**锁命名空间**用的枚举映射，不是字符串拼写，不构成第二张表。`MemoryScope` 一侧同样单源（宿主 `schema.rs:43-53` 调 `scope.kind().as_str()`）。
6. **`ConversationMember` 的两个上限都用上且各自可达**：`MAX_CONVERSATION_MEMBER_ROLE_BYTES=128`（`identity.rs:9`）在 `:412` 判、`MAX_CONVERSATION_MEMBER_ROLE_CHARS=64`（`:10`）在 `:419` 判；纯 ASCII 65 字走字符上限（测试 `:767-775`），含多字节的走字节上限。非法角色**不可构造**（`role` 私有、只经 `with_role` 写入、`Deserialize` 手写复校验 `:373-391`），且宿主 upsert 还会再 `member.validate()`（`identity_store.rs:2287-2291`）——所以 `validate()` 不是死代码，`deny_unknown_fields` 也真的挡住了伪造字段（测试 `:780-785`）。
7. **`ConversationLifecycle` 状态机自洽**：自动续的前提是 `last_outbound >= last_inbound` 且 `autonomous_turns < max_autonomous_turns`（`conversation.rs:351-361`），`Ended` 只能由 `apply_directive(End)` 到达、且必然 `next_wake_at=None`（`:418-432`），因此终态后不可能再自动续；`finish_autonomous_claim` 在无 claim 时早退（`:389-391`）不会重复计数；`observe_inbound` 会清 `in_flight`，但新入站后 `last_inbound > last_outbound` 使 `autonomous_due=false`，不会出现"同一会话两个自主回合并发"。成员上限 `MAX_LIFECYCLE_PARTICIPANTS=256` 在 `push_person` 里生效（`:445-451`，去重后 FIFO 淘汰）。
8. **`external_id` 没有分隔符注入面**：`platform` 被限制成 `[a-z][a-z0-9_-]*`（`identity.rs:500-507`），字符集里没有 `:`；库里用的是复合键 `(platform, external_id)`（`identity_store.rs:1998-1999`、`2089-2090`）而不是拼串；全仓没有 `platform:external_id` 形式的键（`format!("{}:{}")` 的命中都与外部身份无关：`world_model.rs:1226` 是模拟结果标签、`redis_store.rs:233` 是 `scope:uuid`）。超长（64/512 字节，`identity.rs:7-8,493-497,515-520`）与空串（`:490,512`）都在构造口拒绝，serde 反序列化走同一个构造口（`:217-225,262-277,471-487`）。
9. **id 生成是 `Uuid::new_v4`，没有 v5 派生，因此"擦除后重建撞 id"不构成现实风险**：`domain_id!`（`identity.rs:20-24`，实现行在 `:23`）与 `mind` 的 `mind_id!`（`mind/mod.rs:6-28`，实现行在 `:26`）都是 v4；全仓没有任何 `Uuid::new_v5`。需要**确定性**跨擦除命中同一个 id 的地方是宿主自己做的（`ShadowScope` 的 UUIDv5，`plugins/model/src/yunxi/identity_store.rs:831-843`、`:1285-1302`），core 的 `identity.rs` 只提供 `new`(v4)＋`from_uuid`——这是"core 不做派生、派生归宿主"的设计，不是缺陷（但见 §4 第 1 条）。
10. **`delivery.rs` 全文 80 行干净**：`DeliveryRoute` 只有 `ConversationId + ConversationKind`（`:13-17`），`DeliveryResolver` 只吃 `PersonId`（`:33-35`），`DeliveryResolutionError` 两个变体各有生产者与不同消费者（见 §3.4）。

---

## 4. 未决线索（未升级为 finding）

1. **`identity.rs` 没有确定性派生入口**：`*::new()` 是 v4、无 v5，`core` 里也没有 `ShadowScope` 那样的"由外部身份派生的稳定 id"。本仓的确定性命中全靠宿主（`identity_store.rs:831-843`）。若将来有第二个宿主需要"擦除后重建仍指向同一条"的 id，core 侧没有可复用的入口。要定性需要先确认这是**有意分层**还是遗漏——建议问一次架构口径，本片不升级。
2. **`external_id` 只拒 NUL，其它控制字符（`\n`/`\r`/ESC）放行**（`identity.rs:511-525`，`role` 同样只拒 NUL，`:405-411`）。要把它判成"日志/审计注入"需要宿主侧原样打印 `external_id` 的证据；本片在 `plugins/model` 里没找到 `info!/warn!/error!` 直接打 `external_id` 的行，缺宿主侧切片的证据，不升级。
3. **`ConversationLifecycle` 的 `Deserialize` 是 derive，没有 `ConversationMember` 那样的读时校验**（`conversation.rs:101-118`）：手工构造的 JSON 可以给出 `phase=Ended` + `directive=Continue` + `continuation_decided=true` 这种自相矛盾状态，也能绕过 `MAX_LIFECYCLE_PARTICIPANTS`（`active_people` 直接反序列化）。今天**没有任何反序列化路径**——宿主把它放在内存注册表里（`plugins/model/src/yunxi/autonomous.rs:82-88`），全仓 grep 无落库/落盘点，所以现在不是缺陷；一旦有宿主把它持久化，这条就升级为 medium。缺的证据是"未来是否落库"这个决定。
4. **`ConversationLifecycle::set_topic` 不收长度上限**（`conversation.rs:216-222`），与本 crate"每处文本都有 `MAX_*`"的习惯不一致；今天唯一调用路径来自 `StateUpdateProposal::SetTopic`，而它在 planner 侧已被 `validate_topic` 限住（`planner.rs:1775`、上限 `planner.rs:41-42` / `:2265-2276`），所以不构成 finding。缺的证据：是否有宿主直接调这个公开方法（本仓无）。
