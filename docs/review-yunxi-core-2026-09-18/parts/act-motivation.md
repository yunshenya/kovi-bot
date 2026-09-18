# 分片：act-motivation

**覆盖**（本片六个文件全部逐行读完，测试段也读）：

| 文件 | 读过的行段 | 说明 |
|---|---|---|
| `crates/yunxi-core/src/act/mod.rs` | 1–11 | 全文 |
| `crates/yunxi-core/src/act/action.rs` | 1–1661（1–1107 生产 / 1108–1661 测试） | 全文逐行 |
| `crates/yunxi-core/src/act/intent.rs` | 1–489 | 全文逐行 |
| `crates/yunxi-core/src/act/delivery.rs` | 1–80 | 全文 |
| `crates/yunxi-core/src/motivation/mod.rs` | 1–12 | 全文 |
| `crates/yunxi-core/src/motivation/goal.rs` | 1–502 | 全文逐行 |
| `crates/yunxi-core/src/motivation/open_loop.rs` | 1–1823 | 全文逐行 |

**基线**：536ee99349241e82de7a445534c7710df07f92b3（工作区干净；除本报告外未写任何文件）

**为走通因果链另读（只读，不评）**：`runtime/mod.rs`（1630–1650、1820–1840、2270–2340、3570–3660、4830–4870、11330–11410）、
`runtime/invariants.rs`（全文 1–165）、`executive/arbiter.rs`（1120–1215、1500–1660、1730–1780）、
`executive/plan.rs`（1029–1060、1125–1145）、`state/transition.rs`（580–692）、`adapter/driver.rs`（80–270）、
`proactive.rs`（845–885）、`plugins/model/src/yunxi/{mod.rs,events.rs,goal_store.rs,open_loop_store.rs,open_loop_scheduler.rs,core_model.rs,delivery.rs,identity_store.rs}`、
`apps/yunxi-cli/src/{lib.rs,state.rs,agent_tasks.rs}`（`plugins/model/src/agent_tasks.rs`）。

**本片用到的检索命令**（结论都可复现）：
`grep -rn`：`event_action_idempotency_key`、`planned_action_idempotency_key`、`apply_event_action_idempotency`、`:intent:`、
`DeliveryResolver`、`DeliveryRoute`、`conversation_kind`、`with_actor`、`DeferOutcome`、`deferred(`、`stale_recovery`、
`world_loop_draft`、`open_loop_draft_for_goal`、`activate_open_loops`、`escalate_attention`、`lifecycle_at`、`is_unfinished`、
`age_secs`、`as_str`、`OpenLoopLifecycle`、`GoalState::`、`GoalStore`、`with_expires_at`、`with_expiry`、`with_generation`、
`MAX_TOOL_NAME_*`/`MAX_TOOL_INPUT_*`/`MAX_MEDIUM_NAME_CHARS`、`PortCall`、`motive`、`with_action_metadata`；
`cargo doc -p yunxi-core --no-deps --document-private-items`（未解析文档链接）；
`git show 1185181:crates/yunxi-core/src/lib.rs`、`git show 536ee99 --stat`（旧路径是否曾经存在）。

---

## 1. findings

### [medium] 普通（根）消息的幂等键：文档承诺的键与生产派发不是同一个，而唯一名字像在断言它的用例是自指的假测试（新发现）

- **位置**：`crates/yunxi-core/src/act/action.rs:27-36`（文档 + 函数）、
  `crates/yunxi-core/src/runtime/invariants.rs:41-67`（生产派生）、`:153-165`（测试专用转口）、
  `crates/yunxi-core/src/runtime/mod.rs:3626-3627`（生产套用点）、`:11391-11405`（"对拍"用例）
- **原文**：
  ```rust
  // action.rs:27-36
  /// Stable, event-local idempotency key for one planned action.
  ///
  /// Hosts that retain ingress capabilities can derive this before a
  /// [`crate::CognitiveIntent`] is materialized, while the runtime applies the same key
  /// to the resulting action. `EventId` makes equal intents from different turns
  /// unambiguously distinct.
  pub fn event_action_idempotency_key(event_id: EventId, intent_index: usize) -> String {
      format!("event:{event_id}:intent:{intent_index}")
  }
  ```
  ```rust
  // invariants.rs:61-66 —— 生产实际套到动作上的键
      if event.trace().depth() == 0
          && let Some(message_id) = event.source_message_id()
      {
          return format!("message:{message_id}:intent:{intent_index}");
      }
      crate::event_action_idempotency_key(event.id(), intent_index)
  ```
  ```rust
  // runtime/mod.rs:11391-11405 —— 名字承诺"与公开的 planner helper 对拍"
      fn ordinary_action_key_matches_the_public_planner_helper() {
          let mut action = /* send_message(...) */;
          apply_event_action_idempotency(&mut action, event_id, 0).expect("valid metadata");
          assert_eq!(
              action.idempotency_key(),
              Some(crate::event_action_idempotency_key(event_id, 0).as_str())
          );
      }
  ```
- **因果链**：
  1. `event_action_idempotency_key` 是**crate 根导出**（`lib.rs:117`），文档明说宿主可以在意图物化前用它导出键、
     "运行时会把同一个键套到动作上"。
  2. 生产实际套的键是 `planned_action_idempotency_key`（`runtime/mod.rs:3627` → `invariants.rs:82-88`）：
     根消息 → `message:<message_id>:intent:<i>`（`:61-65`）、到期线索 → `open-loop:<id>:delivery:<i>`（`:52`）、
     只有"非根、且没有来源消息 id"的事件才落回 `event_action_idempotency_key`（`:66`）。
  3. 所以照文档接线的宿主拿到的 `event:<event_id>:intent:<i>` 与动作**实际携带的键永不相等**。而"同一条逻辑消息被
     重投会铸一个新 `EventId`"正是 `invariants.rs:54-60` 的注释专门描述的场景 —— 宿主的去重栅栏于是形同虚设，
     后果是对方收到两条相同的可见消息（本仓写死的硬不变量）。
     仓内两个宿主都走对了函数：`plugins/model/src/yunxi/core_model.rs:3619`（工具登记）与 `:8372`
     （`action_outgoing_fingerprint(bubble, key)`，就是"重复可见投递"那道指纹）。
  4. 为什么一直没人发现：
     (a) 这个函数在生产有调用者（`planned_action_idempotency_key` 的兜底分支），`scripts/ci-check-wired.sh`
     会把它算作"已接线"，不在基线里；
     (b) 唯一断言它的用例（`runtime/mod.rs:11391`）**两侧调的是同一个函数**，中间的写入走
     `#[cfg(test)]` 的 `apply_event_action_idempotency`（`invariants.rs:153-165`，自述"只有测试用它"）——
     把 `action.rs:35` 的格式改掉、或把 `invariants.rs:61-65` 的根消息分支改掉，这条用例都照样绿；
     (c) `message:` 那一支的字符串**全仓只出现在 `invariants.rs:64` 这一处**，没有任何断言
     （`grep -rn ':intent:'`：除定义外只有无关的 `core_model.rs:12167` batch-fence 夹具），而
     `invariants.rs` 连 `mod tests` 都没有。
- **为什么算问题**：对照 brief §2 契约 2（表达的单向边界下"哪条消息是她的回复"是 Core 的账）与 §3 的第二高产类型
  （假测试：把实现改错它照样绿）。文档是宿主面的（crate 根导出），而守这条线的断言指向测试替身。
- **建议**：把 `action.rs:27-32` 的文档改成"这是兜底分支的键；宿主需要与运行时一致的键时请调
  `planned_action_idempotency_key`"，并让 `runtime/mod.rs:11391` 那条用例改为对一个**真实根消息事件**断言
  `message:<message_id>:intent:0`（走 `apply_planned_action_idempotency`）。
- **诚实边界**：今天仓内没有可观察症状（两个宿主都调对了函数）；触发条件是"第三个宿主照文档接线"，命中后的严重度是
  重复可见消息（high 级后果）。若父 agent 认为"当下无症状"必须降到 low，两条客观事实（文档与生产不同源、
  根消息分支零断言）不变。

### [low] 536ee99 删掉旧路径之后，`open_loop.rs:127` 的 `[crate::attention]` 成了坏文档链接（新发现）

- **位置**：`crates/yunxi-core/src/motivation/open_loop.rs:127-128`
- **原文**：
  ```rust
  /// 被抬起来的那一档的显著性，与 [`crate::attention`] 里 `Attend` 的取值一致。
  const ESCALATED_ATTENTION_SALIENCE: u8 = 70;
  ```
- **因果链**：`cargo doc -p yunxi-core --no-deps --document-private-items` →
  `warning: unresolved link to 'crate::attention' --> crates/yunxi-core/src/motivation/open_loop.rs:127:22`。
  `git show 1185181:crates/yunxi-core/src/lib.rs` 里有 `pub mod attention;`（第 92 行），而当前 `lib.rs` 只剩
  `pub use crate::perception::attention::{...}`（`:126-128`，只再导出条目、不构成模块路径）⇒ 这个链接在 536ee99
  之前可解析、之后不可解析，正是 brief 点名要找的"搬迁留下的、指向已删路径的文档"。`grep -nE "^\s+- name:" .github/workflows/ci.yml`
  里没有 `cargo doc`，所以 fmt / clippy / 测试三步都看不见它。
- **为什么算问题**：low 级"文档漂移"。这一行常量的全部理由是"与 attention 档位一致"，读者点不进去、也无法按名字找到那份真相。
- **建议**：改成 `[`crate::perception::attention`]`。（同类还有 15 处，不在本片，见 §5 第 2 条。）

### [low] Core 侧 `DeliveryRoute` 的返回值零读者：解析只当布尔闸门，宿主随后自己再解析一次（新发现）

- **位置**：`crates/yunxi-core/src/act/delivery.rs:9-17`（trait / route）、
  `crates/yunxi-core/src/executive/arbiter.rs:1535-1556`（唯一生产调用点）
- **原文**：
  ```rust
  // arbiter.rs:1555-1556
              match resolution {
                  Ok(_route) => {}
  ```
  ```rust
  // act/delivery.rs:13-17
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub struct DeliveryRoute {
      pub conversation_id: ConversationId,
      pub conversation_kind: ConversationKind,
  }
  ```
- **因果链**：`grep -rn "DeliveryResolver"` 的生产命中只有 `arbiter.rs:1125/1155`（字段 + setter）；`grep -rn "DeliveryRoute"`
  的生产命中只有 `lib.rs:136`（再导出）与两处宿主构造（`plugins/model/src/yunxi/delivery.rs:642`、
  `apps/yunxi-cli/src/lib.rs:340/357`；`:424` 把它原样返回）——**没有任何地方读 route 的字段**。Core 只拿
  `Ok/Err` 当"这个人现在可达吗"的闸门；真正投递时宿主**再答一次同一个问题**（QQ 宿主 `resolve` 与
  `place_reach_out_call` 都调 `resolve_person_destination`：`plugins/model/src/yunxi/delivery.rs:1582-1588`、
  `:420-423`、`:621-643`）。
- **为什么算问题**：回答父 agent 的问题 2——两处判定**今天同源**（同一个 helper、同一张身份表），所以"同一 route 被两个模块
  判成不一致"**不成立**；但 Core 那次解析的产物没有任何消费者，宿主返回一个**错的** route（错的会话 id / 错的 kind）
  在 Core 侧不会有任何症状，只有 `Ok/Err` 有意义。这属于 brief §3 的"写进去之后没有任何消费者"。
- **建议**：二选一——把 trait 收成"可达性判定"（`Result<(), DeliveryResolutionError>`，或只回 `ConversationId`）；
  或在 arbiter 里真的用上 route（例如作为落点写进投递账本/动作结果），别留一个只有构造者、没有读者的结构。

### [low] 三处 pub 面在生产路径零读者，其中一处还与"唯一判据"的自述冲突（新发现）

- **位置**：`crates/yunxi-core/src/motivation/open_loop.rs:709-713`（`OpenLoop::is_unfinished`）、
  `:210-219`（`OpenLoopLifecycle::as_str`）、`:927-931`（`OpenLoopActivation::age_secs`）、
  `crates/yunxi-core/src/runtime/mod.rs:2298-2303`（对照）
- **原文**：
  ```rust
  // open_loop.rs:709-713
      /// 还在等她做点什么吗（即"活跃或等待"，未终结）。
      #[must_use]
      pub fn is_unfinished(&self) -> bool {
          !self.status.is_terminal()
      }
  // runtime/mod.rs:2298-2302（自我声明是唯一判据）
          // **只让"现在就在跑"的那些参与**：……这一句就是"什么算还没做完"的唯一判据——
          // 抬知觉这边不另写一套 `status` 判断。
          let unfinished = loops
              .iter()
              .filter(|open_loop| open_loop.lifecycle_at(now).is_unfinished())
  ```
- **因果链**（逐个 grep，写清命中了什么）：
  1. `OpenLoop::is_unfinished`：`grep -rn "is_unfinished"` 的读点只有 `open_loop.rs` 自己的三个测试
     （`:1495`、`:1529`、`:1756`）；生产三处一律 `lifecycle_at(now).is_unfinished()`
     （`runtime/mod.rs:1638`、`:1827`、`:2303`）。今天两者同义（Open/Triggered ⇔ Active/Waiting），
     但 `OpenLoop::is_unfinished` 恰好就是 `runtime:2299` 说的那套"另写的 `status` 判断"——改
     `lifecycle_at`（例如把 `Waiting` 移出 unfinished）不会牵动它。
  2. `OpenLoopLifecycle::as_str`：`grep -rn "OpenLoopLifecycle"` 除定义与 `lib.rs:175` 的再导出外零命中；
     同文件只有 `OpenLoopKind`（`:60`）与 `OpenLoopStatus`（`:222`）有 `Display`，这个五个变体的线上拼写没有消费者。
  3. `OpenLoopActivation::age_secs()`：`grep -rn "age_secs"` 里与它同名的命中全是别的类型
     （`plugins/model/src/model/waiting_room.rs:822/931/989` 的 `Ticket.age_secs`、`admin/status_api.rs:134`）；
     这个访问器本身零调用，而字段照常被写（`:1070 with_age_secs(age.as_secs())`）并进序列化载荷
     （`:861` 没有 `#[serde(skip)]`，deserialize 也读它，`:973/983`）。宿主完全不渲染 `activated_open_loops`，
     这一格昨天已由 cognition 分片记成未决线索（`docs/review-yunxi-core-2026-09-17/parts/cognition.md:470-476`），
     我补的是"访问器这一格也空着"。
- **为什么算问题**：`scripts/ci-check-wired.sh` 按**名字**全仓计数（脚本头部"它抓什么、不抓什么"），
  `age_secs` / `as_str` / `is_unfinished` 在别的类型上有同名命中 ⇒ 三个都算"有引用"、不进基线。
  这是纯 low（死 API 面），未接线公开面里最便宜可清的一批。
- **建议**：`OpenLoop::is_unfinished` 删掉（测试改用 `lifecycle_at`）；`OpenLoopLifecycle::as_str` 给出消费者或删；
  `OpenLoopActivation::age_secs`（字段 + 访问器）要么在宿主渲染里用起来、要么删。

### [low] core 生产路径在构造动作元数据时读墙钟 + 铸随机 UUID：`validate()` 因此不是纯校验（新发现）

- **位置**：`crates/yunxi-core/src/act/action.rs:68-72`、`:153-172`；`crates/yunxi-core/src/act/intent.rs:197-231`、`:282-299`
- **原文**：
  ```rust
  // action.rs:70-72
      pub fn new() -> Self {
          Self(Uuid::new_v4())
      }
  // action.rs:154-156
      pub fn new() -> Result<Self, ActionValidationError> {
          Self::with_idempotency_key(format!("action:{}", ActionId::new()), Utc::now())
      }
  ```
- **因果链**：`DecisionPlan::validate`（`executive/plan.rs:1029-1046`，对每个 intent 调 `validate`）→
  `CognitiveIntent::validate`（`intent.rs:197-226`）→ `speak_action`（`:282-299`）→ `ActionMetadata::new()`
  → `Uuid::new_v4()` + `Utc::now()`。`PlannerOutput::validate` 每轮模型产出都跑（`plan.rs:1137-1139`），
  宿主还把它当过滤器用（`plugins/model/src/yunxi/core_model.rs:3586 if intent.validate().is_ok()`）。
  运行时的 `intent.propose_action()`（`intent.rs:228-258`）先 `self.validate()?` 再重建一次 ⇒ 每个 Speak/Act
  意图每轮**两次**读钟 + 两次铸 UUID，其中一次直接丢弃。契约 7 要求"时间由调用方传入、不用随机数"，
  而注入接缝就在旁边没被用（`ActionMetadata::with_idempotency_key(key, issued_at)`，`action.rs:158-172`）——
  于是 `ProposedAction.issued_at`/`action_id` 不来自调用方的 `now`。今天两个时钟同进程，没有可见症状；
  一旦按契约把驱动时间与墙钟分开（本仓 `ports::Clock` 那道接缝就是为此写的），arbiter 的公开入口
  `dispatch_at(action, now)`（`arbiter.rs:1485-1491`）会用**回放的 now** 与**墙钟的 issued_at** 比
  （`arbiter.rs:1178-1185` `issued_at > now + max_skew` ⇒ `FutureIssued`），回放出来的动作会被判陈旧。
- **为什么算问题**：违反 §2 契约 7（core 内部读系统时钟、用随机数），且让一个名字叫 `validate` 的方法带副作用。
- **建议**：给 core 内部构造路径传时间（`ActionMetadata::at(now)`，或 `propose_action(now)`），
  `validate()` 走不铸 id 的只读分支；`ActionId::new()` 只在真正构造动作的那一次调用。

### [low] `HostMedium` 的 `derive(Deserialize)` 让媒介名绕过构造器的四条形状判据（重报，已验证）

- **位置**：`crates/yunxi-core/src/act/action.rs:318-324`（derive）、`:331-360`（只有 `new` 校验名字）、
  `:531-562`（`validate` 不查名字）
- **原文**：
  ```rust
  // action.rs:318-324
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct HostMedium {
      name: String,
      rings_peer: bool,
      speech_only: bool,
  }
  ```
- **复核**：昨天 `docs/review-yunxi-core-2026-09-17/parts/event-action.md:72-101` 报过（当时引 `action.rs:318-324` /
  `:545-576`）；现在仍在，行号如上。`SpeakAction::validate` 只调 `crate::proactive::validate_speak_medium`
  （`proactive.rs:869-878`：只看 `speech_only` × 附件/形态），`EmptyMediumName`/`MediumNameTooLong`/
  `InvalidMediumName`/`MediumNameContainsNul` 四个变体仍然只有 `HostMedium::new` 会产出；反序列化用例
  （`action.rs:1596-1607`、`:1580-1593`）仍然只改 `content.text` 与 `idempotency_key`。
- **可达性（本轮重查）**：`grep -rn "from_value::<ProposedAction>\|from_str::<ProposedAction>\|from_value::<CognitiveIntent>\|from_str::<CognitiveIntent>\|from_value::<DecisionPlan>\|from_str::<DecisionPlan>"`：
  非测试命中 **0**（全部落在 `act/action.rs`、`act/intent.rs` 的测试段；宿主逐字段构造，如 `core_model.rs:3548-3587`）。
  所以仍是加固缺口（low），不是"外部消息可触发"。
- **建议**：把 `HostMedium::new` 的四条判据抽成 `fn validate_medium(&self)`，在 `SpeakAction::validate` 里调用
  （构造器与反序列化共用一处），或给 `HostMedium` 手写校验型 `Deserialize`。

### [low] `MAX_MEDIUM_NAME_CHARS` 用 `trimmed.len()`（字节）判，常量名与错误文案都说"字符"（重报，已验证）

- **位置**：`crates/yunxi-core/src/act/action.rs:20-21`、`:334-343`
- **原文**：
  ```rust
  /// 宿主声明的媒介名的长度上限（字符）。与宿主声明的事件种类同量级。
  pub const MAX_MEDIUM_NAME_CHARS: usize = 64;
  ...
          if trimmed.len() > MAX_MEDIUM_NAME_CHARS {
              return Err(ActionValidationError::MediumNameTooLong {
                  length: trimmed.len(),
  ```
- **复核**：昨天 `event-action.md:103-129` 报过；现在仍在（行号如上）。合法字符集是 ASCII
  （`:347-354`），所以 bytes == chars、今天不打脸，但 `MediumNameTooLong { length }` 报出来的是字节数；
  同一函数还用 `trimmed` 判、返回 `trimmed.to_owned()`（名字被静默规范化，`event-action.md:134`、`:157` 把
  它算在同一条 finding 的建议里，`event-action.md:131-160` 是"三套名字拼写"那条，不是这一条）。
- **建议**：改用 `chars().count()`；把静默 trim 改成显式拒绝。

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| `HostMedium` 反序列化不比意图路径严（名字四条判据只有构造器有） | `review-yunxi-core-2026-09-17/parts/event-action.md:72-101`（low） | **仍在**（本轮重核可达性=非测试 0 处反序列化） | `act/action.rs:318-324`、`:331-360`、`:531-562` |
| `MAX_MEDIUM_NAME_CHARS` 用字节判 + 静默 trim；`BYTES==4×CHARS` 那对永远不先触发 | `event-action.md:103-129`（low） | **仍在**（本片只涉媒介名那条；4× 那三对在 `event.rs`，不在本片） | `act/action.rs:20-21`、`:334-343` |
| `ActionMetadata` 的 `generation`/`expires_at` 生产恒为 0/`None`（`with_generation`/`with_expiry` 只有测试调） | `parts/arbiter.md:69-70`（medium） | **仍在**：全仓调用点只有 `action.rs:1173`、`arbiter.rs:1984-1985/2011`，都是测试；`ActionMetadata::new` 写死 `0`/`None`（`:166-168`） | `act/action.rs:158-172`、`:180-195` |
| `escalate_attention` 把无关旁听消息的 salience 抬到 70 → 记忆编码注意权重 | `parts/cognition.md:32-86`（medium） | **仍在**（抬档的 locus 在本片，但是 attention/记忆那条链的账，本片不重复报） | `motivation/open_loop.rs:176-180`（当时 `:175-179`） |
| crate 根 `MAX_TOOL_NAME_*` 被 glob 遮蔽：同名两个常量、值不同（256/128 vs 128/64） | `parts/identity-ports.md:47-71`（medium） | **仍在**（本片只涉定义侧；改名/合并归 `world_model`） | `act/action.rs:22-23` + `lib.rs:116` + `world_model/environment.rs:13-14` |
| `activated_open_loops` 两个宿主都不渲染；`OpenLoopActivation` 的可见面是 6 而不是 5 个字段 | `parts/cognition.md:470-476`（未决线索） | **仍在**，且本片补一条：访问器 `age_secs()` 全仓零调用 | `motivation/open_loop.rs:927-931`、`:859-861` |
| P2 清白清单：`open_loop.rs` 未发现缺陷；`deferred`/`stale_recovery`/终态复活判据正确 | `parts/cognition.md:326` | **仍在**（本轮逐行重核，见 §4 第 2/3 条） | `open_loop.rs:627-647`、`:653-672`、`:719-759` |
| P2 清白清单：`goal.rs` 状态机正确；`Deserialize` 不校验 `completed_at ↔ state` | `parts/cognition.md:327` | **仍在**：`Goal::validate` 仍只查文本（`:289-298`），两条落盘读路径仍各自拦（`goal_store.rs:52-56` 的 DDL CHECK + `:479-527` 的逐行校验、`identity_store.rs:2887`） | `goal.rs:289-298`、`:365-401` |
| `StartGoal` 通道存在但没有构造者 | `parts/cognition.md:340-342`（§3.1） | **仍在**：`grep -rn "StartGoal"` 全仓只有 core 的 8 处（提案定义/校验/落库/测试），宿主零命中 | `executive/plan.rs:766`、`state/transition.rs:599-628`、`runtime/mod.rs:6580`（自述） |
| 三个已冻结的未接线公开项 | `scripts/wired-baseline.txt:56/79/80` | **仍在基线里**（门禁冻结，本片不重报） | `act/action.rs:485`（`proactive_with_metadata`）、`:175`（`with_action_id`）、`:526`（`with_action_metadata`） |

---

## 3. 已修复确认

1. **同一动作轴上两套媒介机制**（昨日 `event-action.md:211` 记"已修"）：本片复核 `SpeakMedium::HostDeclared` 是唯一
   宿主媒介通道（`action.rs:260-268`），`ProactiveMotive`/`HostForm` 分居两条轴，本片无回退。
2. **`CallRequiresSpeech` 与 `SpeechOnlyMediumRequiresSpeech` 一概念两拼写**：全仓 `CallRequiresSpeech` 0 处；
   唯一判据在 `proactive.rs:869-878`，`action.rs:985-986` 的错误变体与它同源。
3. **`proactive.rs` 那份消息判据的副本已随收口删除**（台账 §13.3 第 4 条）：`validate_message` 现在只有
   `action.rs:1025-1043` 一份，`ProactiveValidationError` 不再有消息类变体（`action.rs:975-976` 只是转口）。

---

## 4. 已确认不是问题（有价值的否定结论）

1. **"未结之事最多抬到 `Attend`"这条红线没有被越过**（父问题 3 前半）：`escalate_attention`
   （`open_loop.rs:158-181`）先对非 `Ignore|ObserveOnly` 早退（`:163-168`），唯一写入的 disposition 是
   `Attend`（`:177`）；全仓 `MustHandle` 的构造点仍只有 `attention.rs` 的 `must_handle()` 与宿主声明分支两处。
   测试 `:1631-1645` 对 4×2×3 组合作出 `assert_ne!(.., MustHandle)`，直接盯住那个唯一写入点
   （静态判断：把 `:177` 改成 `MustHandle` 必然红；我没有改文件跑变异）。补一条边界：抬到 `Attend` 之后
   仍要过表达判定，`expression_authority` 只对 `MustHandle` 返回 `Protected`，所以"有件没做完的事"不会让她必开口。
   附带说明：`:179` 的 `salience: base.salience.max(70)` 会经编码证据影响"她记得什么"——那是 cognition 分片
   昨天的 medium（`cognition.md:32-86`），今天仍在，本片不重复报。
2. **激活条数上限满后的取舍是确定的**（父问题 3 后半）：`activate_open_loops`（`open_loop.rs:1009-1022`）
   先按 `activation` 降序、同分再按 `open_loop_id` 升序（`:1014-1020`，`total_cmp` + id 兜底构成**全序**），
   然后 `truncate(MAX_OPEN_LOOP_ACTIVATIONS = 8)`（`:765`、`:1021`）。因此输入顺序（宿主 `list` 的顺序、
   任何 `HashMap` 迭代序）都不影响被保留的那 8 条；生产输入是 `services.open_loops.list(&owner, 32)`
   （`runtime/mod.rs:2293`），也不带顺序依赖。**不存在"上限满了之后取舍不确定"这回事。**
3. **`DeferOutcome` 两个变体在生产都有生产者与消费者**（父问题 3）：生产者 `OpenLoop::deferred`
   （`open_loop.rs:627-647`）被两个 store 在 defer 路径调用，两处都 `match` 了两支
   （`plugins/model/src/yunxi/open_loop_store.rs:649-661`、`apps/yunxi-cli/src/state.rs:634-644`）。
   `Expired` 支要求 `expires_at`，而 `with_expires_at` 的生产调用点只有一个
   （`plugins/model/src/yunxi/mod.rs:543`，world loop 的 1 天 TTL）⇒ `Expired` 可达但稀少；
   `stale_recovery`（`:653-672`）同样被两处 store 消费（`open_loop_store.rs:778`、`state.rs:727`）。
4. **`Goal` 状态机确实拒绝非法转移，且在生产有真调用者**（父问题 4）：`Goal::transition`（`goal.rs:341-362`）
   对终态复活返回 `InvalidTransition`（`:346-351`），且 `Completed` 才写 `completed_at`（`:360`）。
   生产调用点三处：`state/transition.rs:654`（`CancelGoal` 提案，Core 自己转移后写库）、
   宿主 `goal_store.rs:349-352`（`update_inner` 用**同一台状态机**回放来拒绝非法更新，再 `expected != *goal`
   逐字段对拍）、`goal_store.rs:206-212`（agent task 驱动，`transitioned_at` 还刻意比旧值大 1 微秒）。
   `GoalStore` 的生产实现是 `PostgresGoalStore`（`yunxi_goals` + `yunxi_goal_external_links`，
   `goal_store.rs:23-84`），`state`/`kind` 列的 CHECK 与 `GoalState::as_str`/`GoalKind::as_str` 的拼写逐字一致；
   `as_str` 的"唯一出处"承诺成立：两个宿主都用它写库（`goal_store.rs:463-477`、`identity_store.rs:2829-2838`）。
5. **`SpeakAction` 没有强制"本轮产出不得带动机"，但所有消费者都同时钉住了两个字段**：`initiative_outcome`
   （`adapter/driver.rs:213-235`）的 `let CognitiveIntent::Speak { target: Person(..), is_turn_output: false, motive: Some(motive), .. } = intent else { continue }`
   与宿主的 `should_place_reach_out_call`（`plugins/model/src/yunxi/delivery.rs:374-378`，先
   `if speak.is_turn_output { return false; }` 再读 motive）都要求两个字段同时成立 ⇒ `is_turn_output: true` +
   `motive: Some(..)` 这个 Core 允许的形状（`action.rs:546-549` 只判了反方向）不会把回复误判成主动接触。
   记录为"判据不完整但今天无害"，不升级为 finding。
6. **`MAX_TOOL_*` / `MAX_ACTION_IDEMPOTENCY_KEY_*` 与声明一致**（父问题 1）：两对都是 `BYTES == 2 × CHARS`
   （`action.rs:18-25`），2–4 字节字符时字节上限先触发、ASCII 时字符上限先触发，两个上限都可达
   （与 `event.rs` 那三对 4× 的"字节上限永不单独触发"不同，后者已在 `event-action.md:103-129` 报过）；
   四个校验器（`:1045-1106`）逐条真判，空/NUL/超长各有独立变体；键的产出方最长约 76 字符
   （`open-loop:<36>:delivery:<n>`，`runtime-3.md:124` 已算过），不会撞 128 字符 / 256 字节。
7. **`ActionClass` / `ActionCapability` 与台账收口结论一致**（父问题 1）：`ActionClass` 是
   表达 / 作为 / 沉默 **三个**变体（`action.rs:936-959`），`ActionCapability` 是 `{Speak, Act}` **两个**
   （`arbiter.rs:49-56`）——正是 `docs/core-abstractions-ledger.md:1264`（"`ActionClass::Commitment` 随第三步消失：
   动作轴只剩 表达 / 作为 / 沉默"）与 `docs/yunxi-core-architecture.md:3731`（"能力枚举是 `{ Speak, Act }`…
   `ActionClass` 只有 表达 / 作为 / 沉默 三类"）说的。**`ActionClass::Commitment` 在代码里 0 处**
   （`grep -rn "ActionClass::Commitment"` 只命中两份评审文档）；`action.rs:955-958` 的注释也如实说明了
   "承诺不在这里、走 `StateUpdateProposal`"。**昨天那条 low 的具体位置在 `executive/arbiter.rs:1228`**
   （`// (ActionClass::Expression` / `::Commitment` / `::Silence`) rather than`），不在本片文件里，
   我按父 agent 要求复核：**仍在**，当前行号 `arbiter.rs:1228`（该文件的 finding 归 arbiter 分片）。
8. **本片生产区没有内部时钟/随机数，只有 action.rs 那两处**：`grep -n "Utc::now()\|Uuid::new_v4()" act/*.rs motivation/*.rs`
   的非测试命中只有 `action.rs:71`、`:155`（即上一条 finding）；其余全在 `#[cfg(test)]` 之后
   （`open_loop.rs:1249` 起、`goal.rs:485`、`action.rs:1170`）。`intent.rs`/`delivery.rs`/`goal.rs`/`open_loop.rs`
   的生产区一行都没有。
9. **本片没有"同名类型两个来源"、也没有 `pub use` 缩水**：`lib.rs:113-138` 从新路径逐一再导出，
   `grep -rn "pub mod \(action\|delivery\|intent\|goal\|open_loop\);" crates/yunxi-core/src/lib.rs` → 0 命中，
   536ee99 删掉的 17 个转口文件里与我这片相关的五个都已不在根上；`ProposedAction`/`SpeakAction`/`ActAction`/
   `CognitiveIntent`/`DeliveryRoute`/`OpenLoop*`/`Goal*` 的相关公开名在 `lib.rs` 一条不少（逐条对过 `pub use` 列表）。

---

## 5. 未决线索

1. **空白标题的判据不对称（可证，但生产无可达输入）**：`GoalDraft` 只拒**字面空**（`goal.rs:415-417`
   `if value.is_empty() && matches!(field, Title)`），`OpenLoopDraft` 拒 `trim().is_empty()`（`open_loop.rs:1151-1154`）
   ⇒ `GoalDraft::new(owner, kind, "   ")` 合法，而 `open_loop_draft_for_goal(&goal)` 对同一个 goal 返回
   `Err(EmptySummary)`（`:1218-1236`）——即它**不是**对合法 Goal 的全函数（与 `:1778-1780` 那条
   "derivation is total for a valid goal" 的测试注释不符，那条测试只用了非空标题）。
   唯一调用点 `state/transition.rs:607-627` 的顺序是"先 `goals.create` 再派生"，所以一旦 `StartGoal` 有了生产者，
   "目标已落库、提案却报 `start_goal` 失败"会是**真的部分写入**。今天不可达：唯一的建 goal 生产路径
   `plugins/model/src/agent_tasks.rs:347/423/440` 之前有 `normalize_question`（`:1430-1441`，trim 后拒空），
   而 `StartGoal` 没有构造者。**建议父 agent 把它挂在"StartGoal 接线"那一刻一起处理。**
2. **`cargo doc` 全仓 16 处未解析文档链接**（本片只报了自己那 1 处）：`lib.rs:13`（`attention::AttentionSystem`）、
   `lib.rs:18`（`open_loop`）、`lib.rs:56`（`attention::AttentionDisposition`）、`executive/decision.rs:228`、
   `expression_drive.rs:288`、`:350`、`:789`、`impulse.rs:164`、`memory/encoding.rs:5`、`proactive.rs:21`、
   `runtime/mod.rs:693`（`crate::cognitive_tick`）、`state/affect.rs:170`、`state/relation.rs:159`、
   `world_model/ids.rs:4`（两个）。其中 `lib.rs:13/18/56`、`runtime/mod.rs:693` 与我这片那处**同因**
   （536ee99 删掉的根模块：`attention` / `open_loop` / `cognitive_tick`），其余多半是更早的改名残留。
   CI 没有 `cargo doc` 步骤，所以这一类只能靠人读或加一步门禁。
3. **宿主侧的重复声明（不在本片）**：`plugins/model/src/yunxi/delivery.rs:1598-1600` 的
   `capabilities()` 把 `ActionDescriptor::new(ActionCapability::Speak)` 写了两遍。功能上无害
   （`allowed_scopes: None` 时 `allows` 恒真、`supports` 是 any-match），但看起来是
   `SendMessage`+`ReachOut` 合并成 `Speak` 之后的残留；要不要清理由宿主分片定。
4. **`OpenLoopActivation` 的模型可见面**：`PlannerInput.activated_open_loops` 由 `executive/plan.rs:397` 写入，
   两个宿主都不渲染（cognition 分片已记）。本片能补的只有"访问器 `age_secs()` 零调用"这一格（见 finding 4），
   接线缺口本身要不要算 P4 未接线，请与宿主分片合并裁定。
5. **`world_loop_draft` 的归类张力**（cognition 分片未决线索 1）：我复核了它今天的生产链路
   ——`plugins/model/src/yunxi/mod.rs:536-544` 用 `MemoryScope::Global` → `Owner::Global`，而
   `attention_with_unfinished_business` 按事件作用域取 owner（`runtime/mod.rs:2292-2296`），所以它抬不动任何会话的知觉；
   结论与昨天一致，仍需的是口径裁定（要不要第二个名字），不是修 bug。
