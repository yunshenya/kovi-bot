> **状态：** 设计快照 · 2026-11-04 · 交接：把「你上一句」改为自然 assistant 历史；不是现状

# Handoff：把「你上一句」改成自然的 assistant 历史

## 当前状态（2026-11-04）

- 生产 revision：`2cc3cbd0`（带 `【你上一句】` 的版本）
- 本次改动：
  - `da664687`：同一会话单 drive + `qq_set_wake_config` 成功/失败都结束回合
  - `8b420bdf`：wake prompt 注入 `【你上一句】`
  - `c5ebb43c`：revert `8b420bdf`
- 部署 `c5ebb43c` 后，生产会回到单 drive + wake 收尾，不再有 `【你上一句】`。

## 为什么 `【你上一句】` 是错的

- 真人不是看到一条「你上一句」的系统提示，而是**会话历史里本来就有自己说过的话**。
- 当前 `surf::agent::begin_run` 只接收一个 `prompt: &str`，内部是：
  - `system` 一条；
  - `user` 一条（整段 wake prompt + JSON 快照）。
- 她已发送的消息只存在于 JSON 快照里，**不是 chat 的 `assistant` turn**。
- 所以模型没有真正的多轮对话结构；加标签会让连续性显得机械，也不能根治重复问/答。

## 目标

把最近会话还原成**结构化 chat history**：

```text
system: 人格 + 工具 + 必要约束
assistant: 她上一句（已验证 self）
user: 主人/群友这一句
assistant: 她再上一句
user: 当前新消息
```

而不是：

```text
system: ...
user: 一大段 wake prompt，里面 JSON 快照写着 sender=我
```

## 建议实现

1. **扩展 `begin_run`**
   - 现在：`begin_run(host, key, prompt: &str, qq, now, options)`
   - 目标：接受 `history: &[ChatMessage]`，或新增 `begin_run_with_history`；
   - `LiveLoop.messages` 初始为：
     ```text
     [system, ...history, user current]
     ```
   - 保留现有单条 `prompt` 入口给旧调用/测试。

2. **把消息映射成角色**
   - `recentMessages` 里：
     - `isSelf && origin != self_unverified && !identityUncertain` → `assistant`
     - `isOwner` / 其他人 → `user`（内容前缀 sender，避免混淆）
     - `origin == self_unverified` → **不要**放 assistant；放 `system` 的「账号历史」说明，或直接不进 chat history
   - 只取最近 N 条（建议 8–12 条）和最近 30 分钟，避免 token 膨胀。
   - 当前「最新一条 incoming」保留在末尾 `user`，不要重复塞进 history。

3. **拆 wake prompt**
   - `wake_prompt` 继续负责人格、工具、状态、引用、snapshot 等**系统上下文**；
   - 历史消息不再以 JSON 形式塞进 user prompt，而是作为 `ChatMessage` 列表；
   - `【本次消息快照】` 可以保留给未读/新消息，但不要把已发送的 self 再塞一遍。

4. **保持现有硬约束**
   - `DriveSlot` 的单会话单 drive；
   - `agentBusy`/`pendingWait` 检查；
   - `qq_set_wake_config` 成功/失败立即结束回合；
   - `self_unverified` 不能冒充 assistant；
   - 群聊/非主人不能拿到 workshop 工具。

5. **测试**
   - 单测：`begin_run` 的 messages 顺序是 `system, assistant, user, assistant, user(current)`；
   - 单测：`self_unverified` 不进 assistant；
   - 单测：只取最近 N 条/30 分钟；
   - 变异：把 self 从 assistant 改成 user，测试应红；
   - 手工：一次问答后触发主动 wake，日志/请求里能看到上一轮 assistant 内容，不再重复问/答。

## 关键文件

- `plugins/surf/src/agent.rs`：`begin_run`、`LiveLoop`、`ChatMessage`
- `plugins/model/src/surf_entry.rs`：`drive_chain` 调用点
- `plugins/surf/src/wake_prompt.rs`：wake 上下文/快照
- `plugins/surf/src/social.rs` / `history.rs`：消息字段、来源
- `plugins/surf/src/pg/session.rs`：发件账本
- `plugins/surf/tests/`：回归测试

## 验收

- 一次问答后，下一次主动 wake 使用上一轮 assistant 历史；
- 不再出现“答过又问/再答一遍”；
- `self_unverified` 不会被当成 assistant；
- 单会话单 drive、wake 收尾、发件账本仍然生效；
- `scripts/ci-local.sh` 全绿，部署后观察日志。

## 不做

- 不再加类似 `【你上一句】` 的文本补丁；
- 不在 user prompt 里用 JSON 模拟 assistant 历史；
- 不把未验证 self 塞进 assistant。
