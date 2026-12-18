# 芸汐独立智能体实施台账

> **状态：** 台账 · 2026-12-18 · 已按 [v2.1 范围收窄与人味架构定稿](yunxi-autonomous-agent-architecture-v2.1-scope.md) 完成 WP-E/D/0/A/B/F/C/G/H/I/J/K/L 全部交付（含环境/硬件/动作全开放的通用具身大脑与连续动作 INTACT-JEPA），全套本地 CI 验证就绪

## 当前状态与下一步

- **当前位置**：已完成 v2.1 全部离线架构与开放世界具身升级（WP-E/D/0/A/B/F/C + WP-G 三层决策 + WP-H 2,630 参数因果多头自注意力 + WP-I 4,134 参数 INTACT-JEPA 与无 QQ 常驻服务 + WP-J 多人群读空气/30人实战房/多平台网关 + WP-K 通用具身大脑 + WP-L **4,264 参数连续动作条件 INTACT-JEPA 与运行期零样本动作热插拔**）。
- **下一个决定**：① 由你确认后部署 `yunxi-agent jarvis`（参考 `deploy/yunxi-jarvis.service`）及/或切换 `kovi-bot` 到 `KOVI_NO_QQ=1` 无头模式，通过浏览器直接访问 Jarvis Web/SSE 控制台；② 持续接入更多真实服务器传感器与定时任务，由 INTACT-JEPA 在线自监督演化。
- **开放问题**：WP-B 逐群开启范围；`crates/yunxi-core` 残留的 51 处旧后台依赖（当前已由 `KOVI_LEGACY_STORES=1` 隔离）何时随旧管理页一并下线。

### 历史归档索引（原样拆分，未改写）

| 归档文件 | 覆盖阶段 | 对应主题 |
|---|---|---|
| [ledger/p0-p4.md](ledger/p0-p4.md) | P0–P4 | 审查基线、首个合成运行时、T02/T21/T27 与注意力/情景检索对照 |
| [ledger/p5-inquiry-01-to-12.md](ledger/p5-inquiry-01-to-12.md) | P5（第 1–12 节） | 潜在情境识别、失败诊断、两步信息价值、漂移与变化预警 |
| [ledger/p5-inquiry-13-to-25.md](ledger/p5-inquiry-13-to-25.md) | P5（第 13–25 节） | 在线校准、动态机会成本、证据互补性、有向顺序与启动价值（至 `632704ad`） |

## P5 · 合成求证预算线结论与封存（2026-12-18）

- **改变了哪个决定**：停止四盏灯合成世界的求证预算小模型训练，改由显式规则收口，把资源全部转入真实生产并发修复、统一身份模型与连续感知行动环。
- **为何停止**：连续 25 节（含 `82e61887`、`632704ad`）主模型仍未在两批独立终测上稳定战胜 `sequence` 基线，且已积累 19,375 行实验代码与 66 MB 报告；继续叠网络头边际收益归零。
- **最终规则答案**：显式贝叶斯状态估计 + 显式单步信息价值 + 显式波动率估计。
- **封存动作**：`training/inquiry`、`training/adapt`、`training/study` 标记只读；实验代码迁至 `crates/yunxi-inquiry-lab`；本线不再追加。

## v2.1 · 人味连续环与生产止血落地（2026-12-18）

- **改变了哪个决定**：解除生产 Surf 打字睡眠与慢外部工具占锁卡全群的问题；落地跨空间统一身份/关系与增强版连续感知行动环原型，并通过 16 场景人味及硬约束离线验收。
- **核心交付**：
  - `WP-0`：`TurnPrep::Deliver` / `ExternalTool` 释放 `session_slot()` 全局锁并修正发后真实气泡时间戳（4 处变异验证通过）；
  - `WP-D`：`apps/yunxi-agent/examples/adapt/` 迁入 `crates/yunxi-inquiry-lab`，`scripts/ci-yunxi-lab.py` 全量逐字节复现；
  - `WP-A` / `WP-B`：`yunxi-contracts::identity`（绑定版本轮换/撤销、代次围栏、跨空间熟络度）、QQ 只读映射与默认关闭的脱敏节奏采集器（零业务随机数消耗、P99 < 0.5 ms）；
  - `WP-F` / `WP-C`：`yunxi-runtime::continuous`（全局自我状态、小时级情绪惯性、今日经历流、注意力焦点、内心便签、快瞥一眼、固定六段情境卡、双层动作与硬约束分发）+ `yunxi-agent loop --benchmark` 16/16 通过（4 处变异验证通过）+ [cutover-runbook-wp-c.md](cutover-runbook-wp-c.md)。

## v2.1 · WP-G 三层决策架构、先查后说微循环与只读影子对拍（2026-12-18）

- **改变了哪个决定**：将 Daw (2005) 双向不确定性仲裁、三层决策架构（Layer 0 反射硬规则、Layer 1 基底节习惯网、Layer 2 前额叶深思）、4 条仲裁规则及 4 条已拍板习惯网落地准则（程序性记忆缓存表情+历史短附和、全量自蒸馏先合成后按许可开真实 QQ、波动率信任衰减、主人纠正即时失效）写入 [v2.1 定稿](yunxi-autonomous-agent-architecture-v2.1-scope.md)并落地运行时。
- **核心交付**：
  - **Layer 0 + Layer 1 + 4 条仲裁与 4 条落地准则**（`yunxi-runtime::continuous::habit`）：整窗未读特征聚合、6 维离散动作分布 + 熵自信度 + OOD 熟悉度、外部后果分级、独立 PRNG 5%–10% 随机复评与漂移告警；程序性记忆缓存（仅从芸汐自己过去经 Layer 2 发出的短附和沉淀、防重复冷却 + 每小时上限 + 拒绝长文）；环境波动率收紧仲裁门槛与主人明确纠正即时失效；全量脱敏 Layer 2 自蒸馏样本流 + 后续回执/被嫌吵自动回填 + 真实模式逐群许可门禁；
  - **真正先查后说微循环 + 过时思考作废**（`action.rs`、`loop_engine.rs`）：新增 `CognitiveExecutor`、`MultiStepThinker` 与零重依赖 `AsyncMultiStepThinker`，并以空间事件版本围栏在异步思考中途刷屏转题或停机时作废旧提案；顺手修掉“被嫌吵消息误计为双向友好接话”的交互缺口；
  - **跨重启状态快照与只读影子对拍**（`snapshot.rs`、`shadow.rs`）：跨重启保留情绪、便签、停线、程序性缓存、波动率/失效窗、审计与自蒸馏状态且拒收旧代次快照；`yunxi-agent loop --shadow` 实测 124 事件 LLM 降幅 83.9%、Layer 1 自主消化率 87.7%、直呼 P95 500 ms；
  - **验收与变异验证**：`yunxi-agent loop --benchmark` 扩至 25/25 全绿，独立进程测试全过；9 处单点变异验证（M1 去重、M2 整窗聚合、M3 L1 不可绕过 L0、M4 规则 3 后果阈值、M5 过时思考围栏、M6 旧代次快照拒收、M7 程序性缓存每小时上限、M8 主人纠正即时失效、M9 自蒸馏逐群许可门禁）全部精准改错即红、还原即绿。

## v2.1 · WP-H 纯 Rust 2,630 参数因果多头自注意力习惯网与自蒸馏训练门禁（2026-12-18）

- **改变了哪个决定**：参考 *Attention Is All You Need*（Vaswani et al., 2017），在不引入任何 PyTorch/candle 重依赖的前提下，将 Layer 1 习惯网升级为处理最近 `<= 8` 条脱敏逐轮消息序列的因果多头自注意力 Micro-Transformer，解决纯袋特征无法区分跨轮先后顺序的盲区，同时保持 CPU 亚毫秒推理与“赢过规则才接管”硬门禁。
- **核心交付**：
  - **2,630 参数因果多头自注意力网络 + OOD 熟悉度**（`yunxi-runtime::continuous::habit_net`）：`TURN_TOKEN_DIM=12 -> d_model=16` 投影 + 正弦位置编码（§3.5）+ 4 头因果缩放点积自注意力（§3.2，`d_k=4`）+ 残差与 LayerNorm + 逐位置 FFN（`16->32->16` SiLU，§3.3）+ 全局 16 维融合头 + 训练集拟合 OOD 半径 + 验证集温度校准 + FNV-1a 校验和/NaN fail-closed；
  - **完整解析反向传播与门禁**（`HabitDistillTrainer`、`HybridHabitPolicy`）：有限差分逐层梯度核验误差 `< 1e-5`（覆盖 Q/K/V/O、LN1/LN2、FFN、Head）、Warmup + Cosine 调度（§5.3）、Label Smoothing（§5.4）、AdamW（`β2=0.98`）、`ToldTooNoisy`/`OwnerCorrected` 负反馈目标纠偏、时间顺序 75/25 留出切分与 Brier ≥ 5% 晋升门禁；
  - **实测与验收**：`yunxi-agent loop --benchmark` 扩至 29/29 全绿（含 `S29` 同袋特征不同轮次顺序区分）；生产只读影子旁路 `plugins/model/src/yunxi/continuous_shadow.rs` 同步记录逐轮脱敏 `turn_sequence`（默认关闭、锁外挂 `surf_entry.rs`）；累计 16 处单点变异（含 M15 因果遮罩、M16 跨轮注意力去位置编码退化）与全套本地 CI + release 全绿。

## v2.1 · WP-I 无 QQ 服务器贾维斯常驻模式与纯 Rust INTACT-JEPA 世界模型（2026-12-18）

- **改变了哪个决定**：彻底解除对 QQ/OneBot 网关的硬依赖，让芸汐作为服务器常驻个人助理（Jarvis）独立运行；并参考 `arXiv:2607.26056`（INTACT-JEPA）在纯 Rust 中实现零搜索潜空间世界模型，以共享同构意图→动作算子消除部署期搜索税，以前向潜空间预测意外度驱动异常感知。
- **核心交付**：
  - **纯 Rust 4,134 参数 INTACT-JEPA**（`yunxi-runtime::continuous::jepa`）：在线编码器 `E_psi` + EMA 目标编码器 + 前向残差预测器 `P_phi(z_t, a_t)` + 共享同构意图逆算子 `I_theta([z_t || z_target || (z_target - z_t)])` + VICReg 方差/协方差防坍缩与全量解析反向传播（有限差分误差 `< 1e-5`）+ 冻结编码器前向预测器精调 + `IntactJepaHabitPolicy` 无缝接入连续环与 `yunxi-agent loop --train-jepa`；
  - **独立无 QQ 常驻服务 `yunxi-agent jarvis`**（`apps/yunxi-agent/src/jarvis/`）：内置三大 diff-only 世界传感器（宿主机 CPU/内存/磁盘与 systemd 服务健康、HTTP/URL 探活、持久化定时提醒 `GoalDue`）、OpenAI 兼容 LLM 适配（自动只读复用 `bot.conf.toml` 的 `[server_config]` 并带离线兜底）、Token 鉴权 Axum HTTP + SSE 嵌入式单文件 Web 控制台、实时 INTACT-JEPA 意外度采样/在线重训与 `SIGTERM` 原子快照落盘，附带 `deploy/yunxi-jarvis.service` 模板；
  - **`kovi-bot` 无头模式**：`src/main.rs` 支持 `--headless` / `--no-qq` / `KOVI_NO_QQ=1`，跳过 OneBot 等待并调用 `model::run_headless()` 独立启动数据面与管理后台（`admin::spawn(..., None)`）；
  - **验收与变异验证**：`yunxi-agent loop --benchmark` 扩至 32/32 全绿（新增 `S30`–`S32`），`jarvis` 端到端 HTTP/SSE/提醒/JEPA/快照测试全绿，新增 M17–M19 单点变异验证与全套本地 CI + release 构建全绿。

## v2.1 · WP-J 去 AI 味多人群聊「读空气」与社交动力学 INTACT-JEPA（2026-12-18）

- **改变了哪个决定**：去掉 1v1 运维客服播报味，把 INTACT-JEPA 与连续感知环的核心战场对准「一大群人里知道什么时候闭嘴、什么时候接话、什么时候把嘴边的话咽回去」的真实社交空气感，并打通无 QQ 多平台群适配网关。
- **核心交付**：
  - **多人群聊并发线程与读空气分析器**（`yunxi-runtime::continuous::social_crowd`）：90 秒窗口自动拆分多条并行话题，微秒级识别双人互聊互喷（`dyadic_crosstalk`）、问题已被群友抢答（`latest_question_already_answered`）与刚说话被冷落（`self_recently_ignored`），同步接入 `HabitFeatures`、`CalibratedRuleHabit`、`IntactJepaHabitPolicy` 与平台无关的 `SituationCard`；
  - **社交动力学 INTACT-JEPA 反事实预演**（`jepa.rs`）：新增 `generate_social_crowd_transitions`、`evaluate_social_counterfactual` 与 `IntactJepaHabitPolicy::new_social`，在潜空间预演「沉默 / 轻表情 / 插嘴」靠近融洽态 vs 冷场嫌吵态的开口净收益 `speak_net_gain`，大群刷屏时净收益为负自动抑制开口，顺话头递茬时为正果断接话；
  - **去 AI 味活人节奏 + 30 人实战房 + 多平台网关**（`apps/yunxi-agent/src/jarvis/{adapters,llm,server,ui}.rs`）：Layer 2 改由结构化 JSON 自主决定 `silent` / `react` / 1–2 条活人短句气泡（平时绝不乱报 CPU 指标）；内置多人群聊大厅、一键 30 人高频乱聊压测、脑内实时透明窗及 `/api/jarvis/adapters/{discord,feishu,dingtalk,wecom,minecraft}/webhook` 统一群网关；
  - **验收与变异验证**：`yunxi-agent loop --benchmark` 扩至 36/36 全绿（新增 `S33`–`S36`），端到端 30 人大群压测与多平台 webhook 集成测试全绿，新增 M20–M22 单点变异验证与全套本地 CI + release 全绿。

## v2.1 · WP-K 通用具身开放世界大脑（任意环境与硬件可移植，2026-12-18）

- **改变了哪个决定**：将「大脑」与「身体/环境」彻底解耦，不再局限于固定聊天场景或写死词表；任意线上社区或未来真实物理硬件（机器人/音箱/可穿戴）只需提交身体能力清单并上报多模态通用感知帧，大脑内核零改动即可在未知环境里自动谨慎观察并在线自监督进化。
- **核心交付**：
  - **硬件与环境无关契约**（`yunxi-contracts::embodiment`）：定义 `ModalityKind`、`ActionClass`、`ActionAffordance`、`EmbodimentManifest`（含软件多人房与物理桌面伴侣机器人两套预设）、`ActorSignal`、`OpenObservation`、`OutcomeFeedback` 与 `EmbodimentCommand`；
  - **通用具身大脑与在线自进化**（`yunxi-runtime::continuous::open_world_brain`）：零场景词表的 16 维跨模态 `UniversalInteractionProjector`、物理急停与高后果动作审批 Layer 0 硬门禁、未知环境高意外度自动谨慎观察、按环境隔离的目标/风险潜态在线校准，以及 **Experience Replay + 防坍缩门禁**在线增量更新 INTACT-JEPA；
  - **开放协议接入**（`apps/yunxi-agent/src/jarvis/server.rs`）：暴露 `/api/jarvis/brain/{embodiment,observe,feedback,adapt}` 端点，支持热切换身体并实时同步到脑内透明窗；
  - **验收与变异验证**：`yunxi-agent loop --benchmark` 扩至 40/40 全绿（新增 `S37`–`S40`），物理机器人 HTTP 端到端集成测试与 M23–M25 单点变异、全套本地 CI + release 全绿。

## v2.1 · WP-L 开放连续动作空间 INTACT-JEPA 与运行期零样本动作热插拔（2026-12-18）

- **改变了哪个决定**：彻底打破“动作=说话或固定 6 个槽位”的限制，将动作泛化为任意 8 维通用物理/信息属性嵌入（搜索、挥手、点头、调灯、拍照、静观、说话等平等竞争），大脑无需改代码即可在运行期热插拔全新动作并由连续动作 INTACT-JEPA 零搜索选中与在线进化。
- **核心交付**：
  - **8 维开放动作画像与动态注册**（`yunxi-contracts::embodiment`）：为 `ActionAffordance` 引入 `profile: [f32; 8]`、`register_affordance` 与 `ActionCandidateScore` 候选排序透明输出；
  - **4,264 参数连续动作条件 INTACT-JEPA**（`yunxi-runtime::continuous::open_action_jepa`）：实现 $P_\phi(z_t, \mathbf{e}_a \in \mathbb{R}^8) \to \hat{z}_{t+1}$、同构连续逆算子 $I_\theta(z_t, z_{\text{target}}) \to \hat{\mathbf{e}}_a$、VICReg 防坍缩、全量解析反向传播（有限差分误差 `< 1e-5`）与 `rank_open_affordances` 任意数量动作统一打分；
  - **全开放具身大脑与热插拔 API**（`open_world_brain.rs`、`apps/yunxi-agent/src/jarvis/server.rs`）：新增 `POST /api/jarvis/brain/affordances`，`adapt_online()` 同步通过 Experience Replay 进化连续动作世界模型；
  - **验收与变异验证**：`yunxi-agent loop --benchmark` 扩至 44/44 全绿（新增 `S41`–`S44`），HTTP 动态注册调灯与挥手端到端全绿，M26–M28 单点变异与全套本地 CI + release 全绿。
