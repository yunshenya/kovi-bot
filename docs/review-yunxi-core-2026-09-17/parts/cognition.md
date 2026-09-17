# 分片：cognition

**覆盖**（逐行读了下列生产区；测试区只做定点取证，未逐行）：

| 文件 | 生产区（逐行） | 测试区 |
|---|---|---|
| `crates/yunxi-core/src/prediction.rs`（1338） | **1–721 全部** | 722–1338 定点 |
| `crates/yunxi-core/src/open_loop.rs`（1734） | **1–1207 全部** | 1208–1734 定点（escalate_attention 一组、lifecycle 一组） |
| `crates/yunxi-core/src/thought.rs`（1202） | **1–729 全部** | 730–1202 定点 |
| `crates/yunxi-core/src/calibration.rs`（1157） | **1–751 全部** | 752–1157 定点 |
| `crates/yunxi-core/src/confidence.rs`（806） | **1–547 全部** | 548–806 定点 |
| `crates/yunxi-core/src/attention.rs`（492） | **1–187 全部** | 188–492 未读（上一轮 P2 已逐行，本轮只核 66–89 未变） |
| `crates/yunxi-core/src/goal.rs`（502） | **1–451 全部** | 452–502 未读 |

为把因果链走通，另**跨分片读**了（只作证据，不重复上报其域内问题）：`lib.rs:1–87`、
`runtime.rs`（706–720、988–1150、1349–1470、2018–2100、2112–2240、2267–2400、3300–3330、
3460–3490、3980–4160、4255–4500、4752–4760、15240–15300）、`expression.rs`（470–636、
1252–1265、1548–1590、1884–1963、2339–2400）、`memory.rs`（952–1180、1890–1944）、
`planner.rs`（596–650、1300–1400、1540–1560、1640–1650、1730–1800、2186–2200）、
`executive/mod.rs`（404–464）、`executive/expectation.rs`（279–316）、
`executive/persistence.rs`（55–80）、`executive/policy.rs:1–12`、
`plugins/model/src/yunxi/{core_model.rs, bridge.rs, delivery.rs, mod.rs, world_sensors.rs,
open_loop_store.rs, tool_access.rs}`、`plugins/model/src/config/{expression.rs, world_sensors.rs}`、
`apps/yunxi-cli/src/lib.rs`。

**基线**：d130798（工作区另有 `plugins/model/src/yunxi/memory_store.rs` 未提交改动，与本片无关；本片只读，未改任何文件）

---

## 1. findings

### [medium] `AttentionResult::salience` 的文档说它"只服务排序与诊断"，实际已经是记忆编码的注意权重；抬档把无关旁听消息的编码注意从 0.2 抬到 0.7（新发现）

- **位置**：`crates/yunxi-core/src/attention.rs:150-153`（文档）、`crates/yunxi-core/src/runtime.rs:2090`
  → `crates/yunxi-core/src/memory.rs:1134`（消费）、`crates/yunxi-core/src/open_loop.rs:168-179`
  与 `crates/yunxi-core/src/thought.rs:670-677`（写入方）
- **证据**（原文引用）：
  ```rust
  // attention.rs:150-153
  /// 宿主声明的注意力档 → 显著性分值。
  ///
  /// 分值只服务排序与诊断，档位本身才决定要不要花一轮（`should_invoke_planner`）。
  ```
  ```rust
  // runtime.rs:2089-2090（appraise_expression → encoding_evidence）
  crate::EncodingEvidence {
      attention: f32::from(attention.salience) / 100.0,
  ```
  ```rust
  // memory.rs:1134（EncodingTuning::attention = 0.22、encoding_threshold = 0.34，memory.rs:1047/1053）
  let raw = evidence.attention * tuning.attention
  ```
  ```rust
  // open_loop.rs:168-171 + :175-179（thought.rs:670-677 同形）
  let unfinished = activations.iter().any(|activation| {
      activation.activation() >= ATTENTION_ESCALATION_ACTIVATION
          && (activation.due() || activation.topical() > 0.0)
  });
  ...
      disposition: AttentionDisposition::Attend,
      reason: AttentionReason::RelevantEvent,
      salience: base.salience.max(ESCALATED_ATTENTION_SALIENCE),   // = 70
  ```
- **触发条件**：同会话里存在一件**到点**且未终结的未结之事（`due == true` 即满足抬档的第二条腿，
  **不要求这一轮的话与它相关**）。Core 自己就会造这种条目：`note_expression_wait`（runtime.rs:2122-2175，
  `due_at` 已设、`salience = 40 + urgency*50 ≥ 40`，而无 `expires_at`）。此后该会话里一条
  **没点她名的群聊消息**（`attention.rs:83-89` → `ObserveOnly`，salience 20）会被抬成
  `Attend`、salience 70（activation = 0.45×0.4 + 0.55 = 0.73 ≥ 0.6），并被 `runtime.rs:3467-3478`
  原样传给 `appraise_expression` → `runtime.rs:2056` 的 `encoding_evidence`。
- **后果**：这条消息的记忆编码注意项从 0.2 变成 0.7，编码强度 `raw` 直接 **+0.11**；
  `planner.rs:1376` `self.encoding = if encoding.admits() { … }` 以 `EncodingStrength::admits`
  （门槛 0.34）决定宿主写不写这条记忆。于是**离门槛 0.11 以内的旁听消息会从"不值得记"翻成"被写进长期记忆"**
  （距离更远的只是重要度抬高，`min_importance 20 → max_importance 65` 的换算下约 +5）。
  `memory.rs:1930` 的用例 `assert!(!ambient.admits(), "旁听的闲话不该成为记忆")` 钉的正是
  未被抬档时的 attention = 0.2；抬档路径让它对"门槛附近的旁听消息"失效。
  第二条后果是维护性的：文档明说这个数"只服务排序与诊断"，任何一次按档位统一 salience 的改写
  （例如把 `AutonomousConversationTick` 的 55、`background()` 的 30 与 `host_attention_salience` 的
  20/70/100 对齐）都会**静默改变她记得什么**，而改的人按文档会以为那是纯诊断值。
- **建议修法**（需要一点产品口径）：二选一——(a) 让 `encoding_evidence` 用**抬档前**的档位分
  （把 base attention 一并传下去），抬档只影响"要不要花一轮"；(b) 承认 salience 是行为值，
  把 attention.rs:150-153 的文档改成"它同时是记忆编码的注意权重"，并把档位→分值收敛到
  一处（现在 `host_attention_salience` 与各分支手写值两套）。我倾向 (a)，因为它同时消掉了
  "到点但无关"这条腿对记忆的影响。
- **确定性**：`已复核`（salience→编码证据→强度→admits 四跳逐行走过；0.2→0.7 的 +0.11 与门槛 0.34
  是对着 memory.rs:1047/1053 的默认权重算的；抬档的触发条件对着 `escalate_attention` 与
  `note_expression_wait` 两处代码核过）

### [medium] 标定作用域键的上限 64 字符与"工具名合法到 128 字符 / 宿主 domain 无上限"不一致，而 `observe` 的 `Err` 在三处生产调用点被 `let _ =` 丢掉 → 该作用域永远不记标定（新发现）

- **位置**：`crates/yunxi-core/src/calibration.rs:57,96-104`（上限与校验）、
  `crates/yunxi-core/src/calibration.rs:464-468`（restore 静默跳过）、
  `crates/yunxi-core/src/runtime.rs:1455-1474`（丢弃 Err）、`crates/yunxi-core/src/action.rs:23`
  （工具名的合法上限）
- **证据**（原文引用）：
  ```rust
  // calibration.rs:57 / :96-101
  pub const MAX_CALIBRATION_KEY_CHARS: usize = 64;
  ...
      pub fn validate(&self) -> Result<(), CalibrationError> {
          let name = self.name();
          if name.trim().is_empty() || name.chars().count() > MAX_CALIBRATION_KEY_CHARS {
              return Err(CalibrationError::InvalidKey { … });
  ```
  ```rust
  // runtime.rs:1455-1459（宿主导出的领域标签 1465-1469、PredictionDomain 那一档 1473-1477 同形）
              let _ = self.calibration.observe(
                  crate::CalibrationScope::tool(operation.clone()),
                  outcome,
                  now,
              );
  ```
  ```rust
  // action.rs:23 —— 同一个字符串在动作那一层合法到 128
  pub const MAX_TOOL_NAME_CHARS: usize = 128;
  ```
  ```rust
  // plugins/model/src/model/tool_access.rs:1419（宿主侧域键由外部名字拼成）
  ToolSource::Mcp { server, .. } => format!("mcp:{server}"),
  ```
- **触发条件**：工具名 65–128 字符（动作校验放行），或宿主声明的 `ActionDescriptor::domain`
  （`arbiter.rs:112`，`Option<String>`，无长度校验）超过 64 字符，或 MCP 域键 `mcp:<server>`
  超过 64 字符。这些名字都是**本仓控制之外的外部输入**（MCP 服务器名与它声明的工具名）。
- **后果**：`observe` 返回 `Err(InvalidKey)`，三处生产调用点的 `let _ =` 把它吞掉 →
  这个工具/域**永远不产生任何标定读数**；于是 `is_unusable`（calibration.rs:606-611，要求
  `observations >= min_observations`）永远为假，`runtime.rs:3518` 的"这一轮不端给模型"
  这道收窄对它永不生效；`self_assessment` 也永远看不到它。另外 `restore`
  （calibration.rs:467 `.filter(|record| record.scope.validate().is_ok())`）会把库里这样一条
  记录**静默跳过**，重启后再丢一次。全程无日志。
- **建议修法**：上限只留一处——把 `MAX_CALIBRATION_KEY_CHARS` 提到 ≥ `MAX_TOOL_NAME_CHARS`
  （并对 `ActionDescriptor::domain` 加同样的界），或者把键截断/散列成定长（如 `blake3` 前缀）
  再进账本；同时把 `let _ =` 换成记录一次 `[WARN]`，静默失败至少可观测。
- **确定性**：`已复核`（上限差、Err 类型、`let _ =` 丢弃、restore 过滤四处逐行核过；
  "当前仓内是否已有超长名字"**未证**——内置工具名都很短，所以这一条现在是潜伏缺陷，
  一旦出现 65+ 字符的工具/服务器名立刻变成实证缺陷）

### [low] `ExpectationLedger::salient` / `salient_for` 的排序没有次级判据：同权重误差的取舍与顺序随 `HashMap` 迭代序变化（新发现）

- **位置**：`crates/yunxi-core/src/prediction.rs:571`、`:644-659`、`:666-687`；生产消费点
  `runtime.rs:2322-2326`、`runtime.rs:4119-4122`（`MAX_PREDICTION_ERRORS_IN_CONTEXT = 4`，runtime.rs:95）
- **证据**（原文引用）：
  ```rust
  // prediction.rs:571
  entries: HashMap<ExecutiveScope, VecDeque<PredictionError>>,
  ```
  ```rust
  // prediction.rs:680-685
          errors.sort_by(|left, right| {
              right
                  .pressure(now, self.tuning)
                  .total_cmp(&left.pressure(now, self.tuning))
          });
          errors.truncate(limit);
  ```
  对照同一 crate 里主动加了兜底的那两处：
  ```rust
  // open_loop.rs:1013-1019（thought.rs:367-373 同形）
      activations.sort_by(|left, right| {
          right.activation.total_cmp(&left.activation)
              // 同分时按 id 定序，让结果可复现（与 `ProactiveSystem` 选人同一条规矩）。
              .then_with(|| left.open_loop_id.cmp(&right.open_loop_id))
  ```
- **触发条件**：一次结算里两条误差的 `magnitude` 与 `observed_at` 相同（例如同一条事件同时兑现
  同一作用域里的两条预期——`executive/mod.rs:432-447` 对每条 pending 预期都调
  `expectation.observe`，`expectation.rs:285-287` 命中即 Satisfied；工具预期的 confidence 是 1.0），
  且分别落在本作用域与 `Global` 两个 bucket（`salient_for` 的过滤条件 `:675`），总数超过 `limit`
  （生产上限是 4）。
- **后果**：`sort_by` 是稳定排序，但输入来自 `HashMap::iter()`（每个实例一份随机种子）→
  权重完全相同的那几条之间，**进入 `PlannerInput.prediction_errors` 的顺序、以及被
  `truncate(4)` 保留下来的那几条，跨进程/跨轮不可复现**；宿主按这个顺序处理
  （`core_model.rs:6292-6307` 逐条喂世界模型）并渲染给模型，同一份状态因此可能给出两种上下文。
- **建议修法**：与 `open_loop`/`thought` 同一条规矩，加 `then_with(|| expectation_id.cmp(...))`
  （`PredictionCorrelation::expectation_id` 是现成的稳定键）；`salient` 一并补。
- **确定性**：`已复核`（HashMap 迭代序、无次级判据、截断上限 4、相等压力的构造条件四处核过）

### [low] `ThoughtSet::insert` 的替换分支不重排，破坏了自己"按压力排序"的不变量；`strongest(now, tuning)` 把两个参数全部忽略（新发现）

- **位置**：`crates/yunxi-core/src/thought.rs:338-340`（不变量声明）、`:354-375`（insert）、`:397-401`（strongest）
- **证据**（原文引用）：
  ```rust
  // thought.rs:338
  /// 她此刻脑子里的一批念头（有界、去重、按压力排序）。
  ```
  ```rust
  // thought.rs:360-365（替换后直接 return，不重排）
          if thought.pressure_at(now, tuning) <= existing.pressure_at(now, tuning) {
              return;
          }
          *existing = thought;
          return;
  ```
  ```rust
  // thought.rs:398-400
      pub fn strongest(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> Option<&Thought> {
          let _ = (now, tuning);
          self.thoughts.first()
  ```
- **触发条件**：同一主题（`normalized` 后的 key）第二次被想起且这次更抓人——例如同一件未结之事
  的被激活度随 due/age 上升（`open_loop.rs:1051-1058`），或同一句记忆被再次召回时
  `importance` 变了；以及任何在 `insert` 之后过了一段时间再读集合的调用方。
- **后果**：集合内顺序不再等于压力顺序。(1) `think_deeper`（thought.rs:609-611）按这个顺序
  消耗 `TickSpend` 的条数额度，"先想哪两条"因此与压力无关；(2) 宿主渲染
  `PlannerInput.thoughts`（`core_model.rs:1615-1636` 按序遍历并打印"此刻抓人度"）时，
  清单不是由强到弱；(3) `strongest(now, tuning)` 在传入了新的 `now` 时仍返回**插入时刻**的
  第一名——`pressure_at` 里 `retention` 用的是 `now - created_at`，不同念头的 elapsed 不同，
  相对次序本来就会随时间变化，所以这个函数对任何晚于插入时刻的 `now` 都可能是错的。
  全仓无生产调用者（`grep "\.strongest("` 只命中 `memory_trace::Trace::strongest`，另一个类型），
  所以现在只是错答案 + 会误导下一个调用者；`pressure()`（:407-413）不走顺序、结果正确，
  热路径（`escalate_attention_from_thoughts`）因此没受影响。
- **建议修法**：替换分支改成"删旧的 + `push` 新 + 重排+截断"（复用 `:366-374` 那一段），
  或替换后原地重排；`strongest` 要么改成 `self.thoughts.iter().max_by(...)`（真的按 `now` 算），
  要么删掉——现在这个签名等于承诺了一件它不做的事。
- **确定性**：`已复核`（两个函数逐个分支走过；压力随 `created_at` 变化的推理对着
  `thought.rs:311-324` 的 `exponential_retention` 核过）

### [low] `CalibrationLedger` 运行期淘汰是"首次插入序"（FIFO），而 `restore` 与它自己的文档声称的是 LRU（新发现）

- **位置**：`crates/yunxi-core/src/calibration.rs:459-470`（restore 与文档）、`:513-520`（运行期）
- **证据**（原文引用）：
  ```rust
  // calibration.rs:461-463
      /// 超过 [`CalibrationTuning::max_scopes`] 的部分按**最后更新的那些**留下：
      /// 与内存里那条 LRU 淘汰同一条口径（最近在用的才值得留），而不是按读库顺序
      /// 随机截断。无效记录直接跳过——一行坏数据不该让整个账本起不来。
  ```
  ```rust
  // calibration.rs:513-520（order 只在"首次见到这个作用域"时入队，更新不刷新位置）
          if !self.records.contains_key(&scope) {
              self.order.push_back(scope.clone());
              while self.order.len() > tuning.max_scopes {
                  let Some(expired) = self.order.pop_front() else { break; };
                  self.records.remove(&expired);
              }
  ```
  （`restore` 那一侧确实按 `:469 accepted.sort_by_key(|record| record.updated_at)` 保留最新的
  `max_scopes` 条，并把它们按更新时间升序塞进 `order`。）
- **触发条件**：进程生命周期内见过超过 `max_scopes`（默认 256，calibration.rs:197）个不同作用域。
- **后果**：**长期在用、一直在更新的作用域（工具）最先被淘汰**，而很久以前只碰过一次、
  之后再没出现的作用域反而留在账本里——正好与文档承诺相反。被淘汰的作用域的
  `hits/misses/confidence` 被丢掉；它下次被观察时按 `initial_confidence` 重新建档
  （calibration.rs:521-531），累积的"这片不好用"证据归零，`is_unusable` 与 `self_assessment`
  都读不回来。同时"restore 与运行期同一条口径"这句话对运行期不成立（重启一次口径就变了）。
- **建议修法**：二选一并只留一份：把 `order` 改成"最近更新序"（更新时把 scope 移到队尾），
  或把文档改成"按最早见到的顺序淘汰 FIFO"。考虑到 `max_scopes` 是 256，我倾向改文档 +
  在 `restore` 注释里点明两者不同，成本最低；要真做 LRU 就得在 `observe` 更新分支里动 `order`。
- **确定性**：`已复核`（两处淘汰逻辑逐行核过，`order` 在 `observe` 的更新分支里确实没有任何
  刷新动作）

### [low] `CalibrationLedger::weakest` 不过滤"观察 0 次"的记录：模型会看到"她对从没用过的东西只有 0.5 的把握"（新发现）

- **位置**：`crates/yunxi-core/src/calibration.rs:548-550`（建了记录就早退）、`:615-632`（`weakest` 无过滤）、
  对照 `:606-611`（`is_unusable` 有观察数门槛）、`:651`（`self_assessment` 有观察数门槛）；
  消费点 `runtime.rs:3987`
- **证据**（原文引用）：
  ```rust
  // calibration.rs:548-549（零幅度落空：记录已经建好，却不标脏、也不计任何观察）
          if matches!(outcome, CalibrationOutcome::Missed { .. }) && magnitude <= 0.0 {
              return Ok(record.clone());
  ```
  ```rust
  // calibration.rs:616-624（weakest 只按 confidence_at 排序，不问观察数）
          let mut records = self
              .records
              .values()
              .map(|record| { let mut record = record.clone();
                              record.confidence = record.confidence_at(now, self.tuning); record })
              .collect::<Vec<_>>();
  ```
- **触发条件**：任意作用域出现一次"零幅度落空"（`PredictionError::magnitude == 0`，即"现实差得不多"）
  或从库里 restore 回一条 `hits == misses == 0` 的记录；随后任何一轮装配 `PlannerInput`
  （`runtime.rs:3987 .weakest(calibration_now, MAX_CALIBRATION_RECORDS)`，上限 16 条）。
- **后果**：这些"什么都没观察到"的作用域会以 `confidence = initial_confidence = 0.5` 出现在模型的
  "她最没把握的读数"清单里，且因为 0.5 低于其它已经被观察过、置信度正常的记录，它们会**优先占据
  那 16 个名额**，把真正有过读数的弱项挤出去。这与同一个账本在 `is_unusable`/`self_assessment`
  两处都坚持的"先看观察数"口径自相矛盾。
- **建议修法**：`weakest` 的过滤条件与 `is_unusable` 对齐：`filter(|record| record.observations() >= self.tuning.min_observations)`；
  如果刻意要暴露"从没试过"的作用域，就单列一个标记而不是混进"最不可靠"。
- **确定性**：`已复核`（早退分支不标脏/不计数、`weakest` 无过滤、两个兄弟函数有过滤、消费点上限 16
  四处核过）

### [low] `ConfidenceRevision::of_step` 的 `prior_observations` 在 `calibration` 是"含本次"、在 `belief`/`self_model` 是"不含本次"（新发现）

- **位置**：`crates/yunxi-core/src/confidence.rs:305-307`（共用词汇的定义）、
  `crates/yunxi-core/src/calibration.rs:553-559` 与 `:581-586`（含本次）、
  `crates/yunxi-core/src/mind/belief.rs:249-255`、`crates/yunxi-core/src/mind/self_model.rs:321-337`（不含本次）
- **证据**（原文引用）：
  ```rust
  // confidence.rs:305-307
      /// `prior_observations` 是**这件事此前已经有多少条证据**——由各领域自己数
      /// （belief 数证据引用条数、关系看打过多少交道、校准看命中加落空）。本模块不
      /// 规定怎么数，只规定怎么用：条数越多，这一步能走的比例越小。
  ```
  ```rust
  // calibration.rs:553 与 :557 先把这一次计进去，:585 再拿它当 prior
              record.hits = record.hits.saturating_add(1).min(saturation);
  ...
              record.last_revision = Some(ConfidenceRevision::of_step(
                  recovered,
                  record.confidence,
                  &evidence,
                  record.observations(),      // ← 已经含本次
              ));
  ```
  ```rust
  // mind/belief.rs:249（self_model.rs:321 同形：都在改动之前取旧条数）
              let prior_observations = self.evidence_refs.len().try_into().unwrap_or(u32::MAX);
  ```
- **触发条件**：任何一次按共用规则记痕迹的标定观察（`CalibrationLedger::observe` 的正常分支）。
- **后果**：同一套"证据词汇"的两个生产者对同一个字段给出相差 1 的读数，落库的
  `last_revision.describe()`（confidence.rs:445-465 打印 `prior=`）与诊断面因此对不上；
  `push` 由 `of_step` 自己从 old/new 反算，所以**行为不受影响**，这是纯粹的词汇一致性问题。
- **建议修法**：先定口径——若按 confidence.rs:305 的"此前"，`calibration` 应在自增前取
  `record.observations()`；若"含本次"是有意的，就在 confidence.rs 的字段文档里写明，
  并同步改 belief/self_model 的语义（或改名 `observation_count`）。
  **需要产品/口径裁定，不要由实现者单方面挑一个。**
- **确定性**：`已复核`（三处取值点的先后顺序逐行核过；影响面限定在落库痕迹的 `prior=` 一个数）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 清白清单（`review-P2.md:705-708`） | `attention.rs` 的 salience 数值"只服务诊断，全仓无消费点"，因此 55/70/30 不一致不构成缺陷 | **已改形态，结论翻转**：`attention.salience` 现在是记忆编码的 attention 权重（`76aeea2` 起） | `attention.rs:150-153` vs `runtime.rs:2090` → `memory.rs:1134`；已升级为本片 finding #1 |
| P2 low（`review-P2.md:626-639`） | 注意力预算零生产调用；整数版 `try_consume(0,false)` 把零成本请求判成拒绝 | **已修（机制整体删除）**：`executive/attention_budget.rs` 已不存在，策略里删掉了两个字段，只留说明 | `executive/policy.rs:5-8`（`fae169f`）；全仓 `attention_budget|try_consume_attention|replenish_attention` 只剩注释命中 |
| P2 medium（`review-P2.md:438-466`） | `continuation_to_agent` 三处判据不一致：权威表认它，`mind/decision.rs` 与 `attention.rs` 都不认 | **仍在（级别下调 low）**：`attention.rs` 的消息分支仍不读该标志；但两个现存宿主都会同时把优先级设成 High（`bridge.rs:4216-4222`），CLI 不产该标志，所以现在只对第三个宿主成立 | `attention.rs:66-89`（无该判据）vs `planner.rs:1642`、`expression.rs:1696/1747` |
| P2 清白清单（`review-P2.md:694-699`） | `open_loop.rs` 未发现缺陷：`is_expired_at` 的 `<=`、`deferred` 三条判据、`transition` 禁止终态复活、dedupe key 只做形状校验、无 serde 垫片 | **仍在**（本轮重核，且新增的 `activate_open_loops`/`escalate_attention` 也守住了"最多 Attend"） | `open_loop.rs:714-716`、`:626-646`、`:718-758`、`:1173-1187` |
| P2 清白清单（`review-P2.md:700-704`） | `goal.rs` 状态机正确；`Deserialize` 不校验 `completed_at ↔ state`，但两条落盘读路径各自拦了 | **仍在**（Deserialize 仍只校验文本；两条读路径仍拦：DDL 的 CHECK + 逐行校验） | `goal.rs:365-401`（尤其 `:397` 只调 `validate`，而 `:289-298` 不查 `completed_at`）；`goal_store.rs:54-55`；`identity_store.rs:2820-2822` |
| P2 未决线索 9（`review-P2.md:833-834`） | `open_loop.rs` 终态行永不清理（宿主 `open_loop_store.rs` 侧容量只统计活跃行） | **不在本片**（宿主侧；本轮未复核，避免越片取证） | — |
| P2 medium（`review-P2.md:512-536`） | 被取消的一轮登记的"幽灵预期"可被无关消息兑现 | **仍在**（本轮只复核了它依赖的匹配语义，未新报）：一条事件可同时兑现同作用域多条预期是**有意**的，跨作用域兑现被 `admits` 挡住 | `executive/mod.rs:441-442`、`executive/expectation.rs:285-287` |

---

## 3. 已确认不是问题（有价值的否定结论）

**1. 四者边界：`open_loop.rs` / `goal.rs` / `prediction.rs` 三个文件之间没有互相侵入的路径。**
逐文件核了类型引用：`open_loop.rs` 只依赖 `attention` / `identity` / `mind::lexical_relevance`；
`goal.rs` 只依赖 `identity`；`prediction.rs` 依赖 `executive`（`Expectation` 一族，是它的另一半）
与 `event`，对 `Goal`/`OpenLoop` 的提及**只在文档注释里**（`prediction.rs:16-20`）。
lib.rs 的四条界线在代码里逐条成立：
- **Goal 与 OpenLoop**：无任何一边构造/结算另一边（`grep CreateOpenLoop|StartGoal`：
  `StartGoal` 全仓**零构造者**，`runtime.rs:6923` 的注释也承认"通道存在、没有东西构造它"；
  `CreateOpenLoop` 的生产构造者只有 CLI 的 `/todo`，`apps/yunxi-cli/src/lib.rs:156-180`，由人触发）。
- **OpenLoop 与 Expectation**：预期结算**不会**顺手了结未结之事——结案只能由模型的
  `StateUpdateProposal::ResolveOpenLoop`（`runtime.rs:4268-4277` 还要求它必须在本轮
  `PlannerInput` 里）或宿主到期路径发起，`executive/` 全目录不引用 `OpenLoop`（只命中文档）。
- **OpenLoop 与 Memory**：core 侧没有任何"未结之事 → 记忆条目"的写入路径；`OpenLoop` 只进
  召回/注意/表达（`runtime.rs:1124-1137`、`:2305-2316`、`expression.rs:1281-1283`）。

**2. lib.rs 的红线"未结之事不等于必须回复"没有被绕过。** `activate_open_loops`
（`open_loop.rs:1002-1022`）只产出 `Vec<OpenLoopActivation>`，不碰档位；唯一把它变成档位的地方是
`escalate_attention`（`open_loop.rs:162-179`，先对 `Attend`/`MustHandle` 早退，其余一律只写
`Attend`）与 `escalate_attention_from_thoughts`（`thought.rs:664-677`，同形）。全仓 `MustHandle`
的构造点只有 `must_handle()`（`attention.rs:180-186`，被 `:62/:68/:70/:72/:74/:76/:99` 调用）
与宿主声明分支（`attention.rs:125-129`）两处；
`expression_authority`（`expression.rs:1259-1264`）只对 `MustHandle` 返回 `Protected`，
所以抬到 `Attend` 的这一路仍然要过表达判定，判 `Silence` 时模型一次都不调用
（`runtime.rs:2382-2389`）。最坏后果是"多花一轮上下文装配/规划"，与文档一致。

**3. 置信度四要素在每个修订点都在场，`MAX_CONFIDENCE_HISTORY` 不会淘汰"最近一次"。**
`ConfidenceRevision::revise`（`confidence.rs:308-331`）与 `of_step`（`:340-368`）都同时写
old / new / source+reliability+magnitude+observations / `at`（= `evidence.observed_at`），
`describe()` 把四段拼成一行（`:445-465`）。淘汰是 `if len >= 4 { pop_front }` 之后再
`push_back`（`:481-486`），**新进来的那条永远留下**，测试也钉住了 `len == 4`
（`:703-708`）。五类来源的默认可靠度严格递减且无并列：1.0 / 0.85 / 0.6 / 0.5 / 0.3
（`:126-132`），`validate` 只做 0..=1 与有限性检查（`:138-156`），`batch_quality` 的
`powi` 有 `min(i32::MAX as u32)` 钳位（`:279`），`sample_damping` 的分母 `1 + n×inertia ≥ 1`
（`:535-538`）——无除零、无溢出、无 NaN 入口（NaN 会在 `clamp_unit`/`.clamp(0.0,1.0)` 处
按上文顺序被挡在第 1 步；`authority` 若被注入 NaN，链上没有任何 panic 点）。
（"越界载荷能绕过 4 条上限"这一条见未决线索 4。）

**4. 标定的数值稳定性与反馈：0 次尝试不除零，调整不会正反馈失控。**
`self_assessment` 的除法 `struggling / observed.len()`（`calibration.rs:665`）被
`:654-660` 的 `observed.len() < min_scopes_for_self_assessment` 提前返回挡住，而
`validate` 拒绝 `min_scopes_for_self_assessment == 0`（`:237-241`）——0 次尝试时返回
`SelfAssessment::steady()`（`confidence: None`），不是 NaN。命中/落空都朝 `0..=1` 钳位
（`:551-561`），置信度朝 `initial_confidence` 时间恢复（`:350-361`），计数按
`observation_saturation` 饱和（`:553/557`）；`hit_rate` / `miss_rate` 只影响收敛速度，
没有任何路径把"当前置信度"回灌成"下一次的幅度"（`:566-579` 只用 `recovered` 记痕迹，
不改算式）。账本有界：`records` 至多 `max_scopes`（默认 256），每条 `ConfidenceRecord`
只有一个 `Option<ConfidenceRevision>`（`:265-278`），不是无界历史。
（`CalibrationTuning` 目前**没有任何宿主配置入口**（`plugins/model/src/config/mod.rs:1115`
的注释明说 `[executive.confidence]` 已被 `calibration.rs` 取代），所以"未被校验的 tuning"
在现网不可达。）

**5. `prediction.rs` 的对账是对称的，方向符号与消费者一致。**
`ExpectationOutcome::from_status`（`:87-95`）把五个状态映到四种结局，`from_resolved`
的两处 `match`（`:445-451`、`:452-474`）都在 `Withdrawn` 上返回 `None`（"她自己撤的
不算现实给的意外"）；`Confirmed` 的 magnitude 是 `confirmation_floor × (1-confidence)`
（保证"确认一件她很确信的事"也留一点分量，`:103-108` 的文档），`Contradicted` 用
`confidence`，`Overdue` 用 `confidence × (1 + overdue_gain × 迟到比)`，且 `magnitude <= 0`
直接返回 `None`（`:475-478`，与校准侧"零幅度不算一次落空"是同一口径，`calibration.rs:545-550`）。
方向符号与两个消费者一致：`cognitive_state.rs:789` 取 `-(direction × magnitude)` 当"敌意"，
`planner.rs:615` 用 `direction × weighted × headroom` 改 valence —— 负方向（Overdue/
Contradicted）降心情、正方向（Confirmed）微升。一条事件同时兑现**同一作用域**的多条预期是
有意的（`executive/mod.rs:432-447`），而**跨作用域**兑现被 `scope.admits(&event_scope)`
挡住（`:441-442`，注释 `:437-440` 明说"一个会话的预期绝不能被另一个会话的事件兑现"）。

**6. Thought 七类来源封闭、纯函数产生，且"永不直接变成消息"在结构上成立。**
`think`（`thought.rs:458-591`）只读 `ThinkInput` 的五个切片，无 I/O、无模型、无时钟
（生产区无 `Utc::now()`，见下条）；七类来源与 `ThoughtSource` 一一对应（`:42-59`），
每条都从输入里抄来，情绪/好奇那两条还要求"心里得先有件事"（`:527-565`）。
从 `Thought` 出发的路径只有四条：`ThoughtSet::pressure` → `expression_pressure_of`
（`thought.rs:691-698`，**钳到 `expression_ceiling = 0.1`**）、`escalate_attention_from_thoughts`
（上限 Attend）、`working_memory.record_thoughts`（`:435`，只做文本记录）、以及
`PlannerInput.thoughts`（渲染成 data-only 的"内部认知内容"，`core_model.rs:1615-1636`）。
全仓没有任何 `Thought` → `ProposedAction`/`SpeakAction` 的路径（`SpeakAction` 的构造点
只有动作解析与主动开口两条，都不吃 `Thought`）；数值上还有第二道闸门：旁听闸门要求
`unresolved ≥ expectation_pressure_gain = 0.15`，而念头单独只能贡献
`thought_pressure_ceiling = 0.1`（`expression.rs:477-482`、`:1919-1924`、`:1562-1572`），
两条用例钉住（`expression.rs:2339-2368`：加念头不改 `is_speak`、不叫模型）。

**7. `AttentionSystem::evaluate` 的档位判定与 `EventPriority` 的关系是清楚的。**
`Critical` 优先于一切（`:61-63`，宿主声明 `Ignore` 也会被覆盖——P2 已判为有意且有测试）；
`HostDeclared` 按宿主声明的档位取值、`salience` 由 `host_attention_salience` 单点映射
（`:125-129`、`:150-161`）；其余分支**逐个显式列出不留 `_` 兜底**（`:133-137` 的注释说明这是
故意的编译期闸门），记录性事件走 `background()`（High → Attend 70，否则 ObserveOnly 30）。
`salience` 没有"饱和"问题：写入方只有固定表与 `base.salience.max(70)` 两种，
`u8` 上界由表决定，不累加。

**8. 确定性：本片七个文件的生产区没有内部时钟、没有随机数。**
`grep Utc::now()|SystemTime|Instant::now|rand::` 的命中全部落在各自的 `#[cfg(test)]` 之后
（`prediction.rs` 722、`open_loop.rs` 1208、`thought.rs` 730、`calibration.rs` 752、
`confidence.rs` 548、`attention.rs` 188、`goal.rs` 452），时间一律由调用方传
`now: DateTime<Utc>`。排序一律是稳定排序（`sort_by` / `sort_by_key`），
`open_loop.rs:1013-1019` 与 `thought.rs:367-373` 都显式加了 id/key 兜底——
例外只有 finding #3/#4 那两处（`prediction.rs` 没有兜底、`calibration.rs:625-629` 的兜底
在同名跨层时失效）。`HashMap` 只出现在 `prediction.rs:571` 与 `calibration.rs:425`，
两处的**读取**都已各自被上面两条 finding 覆盖（其余读取路径要么排序带稳定键、
要么只做逐条独立处理）。

---

## 4. 未决线索（未升级为 finding）

1. **`world_loop_draft` 与"OpenLoop 是手上没做完的事"的张力**（`open_loop.rs:1189-1206`，
   宿主侧唯一调用点 `plugins/model/src/yunxi/mod.rs:536-544`）：它把"owner-world 的一个事实"
   （项目/任务/构建状态）造成一件 `FollowUp` 未结之事，而 lib.rs 的四者表把 OpenLoop 定义为
   "我已经开始、但还没做完的事"。当前**没有可证后果**：它用 `Owner::Global`（宿主传
   `MemoryScope::Global`），而 `attention_with_unfinished_business` 按事件作用域取
   `Owner::Conversation/Person`（`runtime.rs:2296`、`:4752-4757`），store 的 `list`
   又是严格 owner 匹配（`open_loop_store.rs:549-551`），所以它抬不动任何会话的知觉。
   需要口径裁定的是"要不要给它第二个名字（watch/observation）"，不是修 bug。
   （宿主 `world_sensors` 的 `watch` **默认 true**，`config/world_sensors.rs:35/93`。）
2. **`ThoughtTuning` 不在 `CognitiveParameters` 里，且宿主注入点为零**：`runtime.rs:988`
   写死 `ThoughtTuning::default()`，没有任何 setter；宿主又在
   `plugins/model/src/yunxi/core_model.rs:1622` 自己 `ThoughtTuning::default()` 一份用来渲染
   "此刻抓人度"。两份 default 今天一致，但"运行时用的 tuning"与"渲染用的 tuning"是两个来源，
   一旦运行时可注入就会当场漂开。§2.6 的"数字集中在 `CognitiveParameters`"是否要求把它并进去，
   请父 agent 裁定（同族表 `OpenLoopTuning`/`ExpectationTuning`/`EncodingTuning`/`AffectTuning`
   都在里面，只有 thought 在外面）。
3. **`Thought`/`ThoughtSet` 是纯 `derive(Deserialize)`**（`thought.rs:191-205`、`:339-342`）：
   没有 `deny_unknown_fields`、没有 `Thought::new` 的校验、也没有 `MAX_THOUGHTS` 上限。
   当前不可达——唯一入口 `PlannerInput::validate`（`planner.rs:1547-1551`）拦住了条数，
   而 `Thought` 的生产者只有 core 自己。写法与本 crate 其它类型（`OpenLoop`/`GoalDraft` 都手写
   `Deserialize` + `deny_unknown_fields` + 校验）不一致，若将来出现第二条载荷入口需要一并兜。
4. **`ConfidenceTrail` 的 4 条上限只在 `record()` 里执行**（`confidence.rs:481-486`）：
   `Belief.confidence_trail`（`mind/belief.rs:112`）与 `SelfBelief`（`mind/self_model.rs:192`）
   都带 `#[serde(default)]` 直接从 JSONB 载荷反序列化，`Belief::validate`
   （`mind/belief.rs:152-196`）只查 `evidence_refs` 的条数、不查痕迹条数。要触发需要一份
   越界的落库载荷（当前 core 版本写不出这样的载荷），所以只记线索。
5. **两个"念头压力上限"可独立配置、序关系无人校验**：`expression.rs:477-482` 的
   `thought_pressure_ceiling` 文档写"**必须低于** `expectation_pressure_gain`"，但
   `CognitiveParameters::validate`（`:560-597`）只查每个数落在 0..=1；念头侧还有一个
   `ThoughtTuning::expression_ceiling`（`thought.rs:121-128`，同样只查 0..=1）。
   宿主目前不暴露这两个键（`plugins/model/src/config/expression.rs:15-28` 只放行 5 个字段），
   所以"念头单独越过旁听闸门"现在不可达；一旦有人把上限做成可配，方向就反了。
6. **同 crate 两本账的淘汰口径不同**：`prediction.rs:126-127` 的 `max_scopes` 注释是
   "按最旧淘汰"，实现是首次插入序（FIFO，`:596-612`，与注释自洽）；`calibration.rs` 的运行期
   也是 FIFO 但文档写 LRU（见 finding #5）。两本账是否要统一成一种口径，属于口径裁定。
7. **`OpenLoopActivation` 的模型可见面**：字段文档（`open_loop.rs:863-867`）说"模型看到的仍然是
   那五个字段"，但 SErialize 形态是 6 个（含 `age_secs`，`:860`）；同时**两个宿主都不渲染
   `PlannerInput.activated_open_loops`**（`plugins/model/src/` 与 `apps/yunxi-cli/src/` 里
   `activated_open_loops` / `OpenLoopActivation` 零命中，宿主渲染的是原始的 `input.open_loops`，
   `core_model.rs:6803-6805`）。于是 `open_loop.rs:851-852` 那句"把它抬进 `PlannerInput`，
   让模型知道她本来就想提这件事"目前只落在 core 内部（表达因子、念头、编码新颖度），
   没有落到提示词。是否算 P4/接线缺口，请与宿主分片合并裁定。
8. **`save`/`restore` 的 `dirty` 语义有一处不对称**（`calibration.rs:513-532` vs `:563`）：
   "新建作用域"这一步本身不置 `dirty`，所以"零幅度落空首次见到某作用域"这一轮结束后
   账本对外仍是干净的（宿主不会落库那条新记录）。我没有找到可证的用户可见后果
   （真正有读数时 `:563` 会置脏；被同一步淘汰掉的旧作用域记录在库里仍在，重启后 `restore`
   会按更新时间重新装回），所以只记线索。
