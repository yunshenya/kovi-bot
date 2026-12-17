# 连续感知行动环单向停机切换方案（WP-C）

> **状态：** 已拍板方案 · 2026-12-18 · 对应 [v2.1 范围收窄与人味架构定稿](yunxi-autonomous-agent-architecture-v2.1-scope.md) WP-C；实际切换须在 WP-F 影子对拍通过后由用户另行批准

## 1. 为什么不用在线双向交接

单机单主人部署不需要第二版第 16.4 节的 7 步在线双向交接。一次停机窗口完成单向切换、配合**代次围栏（`GenerationFence`）**拦截旧代次写入，复杂性更低且不存在双脑并发抢写的灰区。

## 2. 代次围栏口径

- 每次正式切换将全局 `active_generation` 单调加 1（见 `crates/yunxi-contracts/src/identity.rs::GenerationFence`）。
- 新旧二进制的所有持久化写入、内心便签与外部发信前均校验 `generation == active_generation`；不匹配一律返回 `StaleGenerationError` 并丢弃动作（见 `crates/yunxi-runtime/src/continuous/replay_suite.rs` 场景 `S16`）。

## 3. 切换前检查清单

1. **旧 Surf 冻结基线**：记录旧二进制 SHA-256、当前 Git commit 与 `current/bot.conf.toml` 备份路径（`/var/backups/kovi-bot-toml-<时间戳>`）。
2. **WP-F 验收全部通过**：`yunxi-agent loop --benchmark` 16/16 场景全绿；隔离库影子对拍与旧 Surf 硬约束零差异。
3. **停机切流（< 30 秒）**：停旧进程 → 推进代次围栏 → 切 symlink 到新二进制 → 启动并校验 readiness 与 `/api/status`。
4. **观察窗口（首 24 小时）**：重点盯直呼首答时延 P95、群聊每千条发言密度、硬约束拒绝日志与代次围栏零旧写入。

## 4. 回退路径

回退等于再做一次单向切换：停新进程 → 切回冻结旧二进制 symlink → 推进代次围栏（或恢复切前备份）→ 启动并确认 `/api/status` 恢复正常。
