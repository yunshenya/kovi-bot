# 芸汐独立智能体实施台账

> **状态：** 台账 · 2026-12-15 · 实验室原型，生产路径保持原状

## P0 · 审查基线

起点 `d4f0bcaa`，与上轮设计提交相同，工作区干净，已有 11 个本地领先提交。以[第二版](yunxi-autonomous-agent-architecture-v2.md)为依据，[第一版](yunxi-autonomous-agent-architecture.md)和[神经网络附件](surf-neural-architecture.md)作背景。以本轮任务的 P0–P8 为序，和设计内的生产交接 M0–M8 分开记录。

### 已核实的路径

- `src/main.rs` 配有端点才等待 OneBot，随后加载 model。下文 H 指 `plugins/model/src`，S 指 `plugins/surf/src`。H/lib.rs 安装提供器、初始化存储、会话和名单。H/surf_entry.rs 的 dispatch → ingest_in_order → ingest → Session.handle → pump → drive_chain 经 S/agent.rs 驱动回合，GatewayCompleter 请求模型，KoviPort 落地动作。后台首次等 8 秒，每轮 background_once 结束再等 60 秒。S/pg/session.rs 的 open 会迁移、补档、写回和恢复，禁止用它打开生产库做影子实验。
- S/tests 对应的 `plugins/surf/tests/p5_loop.rs`、`p7_loops.rs` 用 Scripted、NoQq 和 MapPort 验证旧流程。session_recovery 测坏快照、事务回滚和幂等。旧 CLI 走 CoreHost、FakeEnvironment。借鉴其临时文件同步和原子替换。旧 core 的 TurnReplay::planned 只保存所选动作，不能据此还原候选集。不接旧引擎。
- H/yunxi/mod.rs 的旧库开关影响 EmbeddingClient。S/inbound.rs 和 tools.rs 直接选择和搜索事实。tools/embed-service 可做 CLS 嵌入与可选重排，speech-service 含 ASR、VAD、可能外连的合成后端。S/workshop_chat.rs 通向 workshopd.py 的命令和编码代理，watch 另有通知。scripts/persona-pipeline.sh 会取语料和调用教师。上述入口均不作为实验室数据源或执行器。

### 生产迁移前要重放的反例

本表是源码核查和待执行的迁移用例，尚未改动旧逻辑，也没有观测线上发生率。

| 位置与当前行为 | 合成反例 | 接管前要求 |
|---|---|---|
| S/deep_memory.rs 的 validate、parse_subject 只要求人物在窗口，Evidence 只带序号、消息号和片段。reinforce 先增长再按序号去重，追加上限 8 | A 自述误归同窗 B，同消息换序号，第九份证据后重放 | 分离发言人、对象、观察者、本人陈述、转述、推断、亲历与模拟，先查根证据再强化，旧缺失降级 |
| S/social.rs 的 append_message 截正文前 200 个 UTF-16 单位。S/pg/session.rs 的 distill_due 读 plain/text，满 20 取末 40，apply_distill 随事务推进水位 | 19 条里的明确纠正、41 或 60 条积压的首条、截点后的否定 | 纠正走即时路径，记录完整性，从最早可用窗口推进连续前缀，缺口单列 |
| H/surf_entry.rs 的 finish_plan_turn 将 run_verify 错误化为 false，S/plan.rs 的 settle_verify 可重新排整项 | 检查器断线、退出码缺失、断言失败分别重放 | 沿原运行续验，区分失败、验证故障、证据不足、未知 |
| S/tools.rs 的普通 plans_tool 接受 verify，S/workshop_chat.rs 看退出码。自主活动另有限制 | 命令成功但交付物错误 | 历史仅作弱证据，独立冻结验收器绑定本次产物与运行 |
| H/surf_agent.rs 的 fit_request 裁史、截正文，另有摘图、坏参数重问，host/llm/transport.rs 再做网络重试。S/agent.rs 的 record_usage 只见最终结果 | 首次请求计费后重试，末次无 usage | 每次尝试记录实发输入摘要和实报、估算或未知费用 |
| S/loops.rs 的 fire_due_reminder 先发，H/surf_entry.rs 再 save_background。transport_result 会折叠不确定投递 | 受理后落库前崩溃，迟到回执 | 先按出现实例登记并预占，历史未决一律未知，查原键，禁止换路重发 |
| S/outreach.rs 按私聊退避，两次延长、第三次静默，委托提醒独立 | 同人两设备、两目标同时问候，另有明确提醒 | 按核验主体聚合并预占打扰额度，委托单列，停联优先 |

### 当前约束

只使用合成设备和数据。时间分事件发生、可见、决策截点和回执结算，原始记录的业务时间使用 Unix 分钟与显式偏移。模拟观测、实验读数、独立封存验收逐级区分。独立通过才允许存入有条件的配方。模拟成功无权生成生产凭据。相同世界的分支同组切分，不用后来结果反填决策输入。
