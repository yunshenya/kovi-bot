# 芸汐独立智能体实施台账

> **状态：** 台账 · 2026-12-18 · 已按 [v2.1 范围收窄与人味架构定稿](yunxi-autonomous-agent-architecture-v2.1-scope.md) 完成 WP-E、WP-D、WP-0、WP-A、WP-B、WP-F 与 WP-C 首批交付，全套本地 CI 验证就绪

## 当前状态与下一步

- **当前位置**：已完成 v2.1 首批全部 7 项交付（WP-E 拆档封存、WP-D 迁出独立 crate、WP-0 解除 Surf 全局锁卡顿、WP-A 统一身份与跨空间关系、WP-B 默认关闭的脱敏节奏采集、WP-F 增强版连续感知行动环与 16 场景人味回放、WP-C 单向切换方案与代次围栏）。
- **下一个决定**：① 由用户确认 WP-B 逐群许可名单后在线上采集真实节奏并做回放标定；② 在隔离库完成 WP-F 影子对拍并由用户单独批准 WP-C 停机切换窗口。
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
