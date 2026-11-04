> **状态：** 现状 · 2026-11-04 · 唤醒历史按角色还原（revision `f25fe065`，落地记录见下）

# Handoff：把「你上一句」改成自然的 assistant 历史

## 落地记录（2026-11-04）

已实现并部署，revision `f25fe065`。设计部分（下文）保持原样，这里只记结果与差异：

- 新增 `plugins/surf/src/chat_turns.rs`：历史映射 / 窗口 / 引用内联 / 已读水位。
- `agent::begin_run` 组装 `[固定 system, 历史, 当前 user, 运行时 system(上下文+通知)]`；
  签名不变，`surf_entry` / `TurnReport` / `Session` 调用面没动。**运行时 system 必须
  在最后**：上线后先放在历史之前，模型把自然对话尾巴当成普通聊天，4 次唤醒全部
  只输出文本、不调发送工具（主人一条都没收到）；挪到本轮消息之后恢复。
- 主动 tick（没有新消息）在末尾放一条 `system`，不发 user；`self_unverified`
  只进 system 通知【账号历史（未验证）】。
- JSON 快照（`append_snapshot` / `patch_snapshot_quotes`）删除；`wakeMessageLimit`
  等常量随之退役。`readThroughSeq` 改成每轮写在 system 里（快照没了以后，
  不显式给水位会让 `qq_mark_read` 把唤醒后才到的消息一起标已读）。
- wire 层：多轮历史下「前缀 + 工具尾巴」的拆法会把 assistant 行排到 user 后面，
  改成按原顺序装配；图片挂最后一条 user。
- 固定 system（preset prefix）里关于快照 / `quotedText` / `origin` 的说明改成新结构。
- 与本文档的差异：**历史行不显示 messageId**（按蓝图 §5）；要引用某条时先用
  `qq_get_unread_messages` / `qq_get_recent_messages` / `qq_get_message_detail` 取 id。
  system 提示里已写明这一点。
- 验收：`scripts/ci-local.sh` 19 组 + 2 条真库门禁全绿；新增 11 条用例，6 组变异
  （self→user、self_unverified→assistant、tick→user、去掉水位通知、窗口放宽、
  展示未读不标记 seen）与 wire 顺序变异都确认「改回去就红」。线上重启后第一轮
  模型请求 200（DeepSeek chat completions 未限制 system 只能出现在开头）；wake
  prompt 从 8318 字符降到 6473（快照不再进 prompt）。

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

## 提示词蓝图（新会话按这个写）

不要写「你上一句」这种标签。让 `messages` 的角色本身表达记忆。

### 1. 固定 system（只留身份、约束、入口）

```text
你是芸汐，在 QQ 上和主人/群友聊天。

历史里：
- role=assistant 是你已经发出去的话；
- role=user 是别人说的话；
- role=system 是环境、工具或系统通知。

不要重复已经问过或答过的问题；一段话有自然终点时可以收尾。
文本不会自动发出去；要发言必须调用发送工具。
账号历史里标为「未验证」的内容不是本 bot 发的，可能是主人手动登录或盗号；
不要把它当成自己说过的话，可以问主人。
```

### 2. 运行时 system（短、每轮可变）

```text
当前会话：private:3052405886（主人私聊）
当前时间：2026-11-04 14:30 +08:00
可用能力：QQ 工具、workshop、computer_run
```

### 3. 历史用真正的角色

```text
assistant: 我刚说的是这句
user: [云深不知处] 你刚才说什么？
assistant: 我说……
user: [云深不知处] 那接下来呢？
```

不要写成：

```text
user: 【本次消息快照】{"sender":"我","text":"……"}
```

那是把 assistant 的话塞进 user，模型只能猜“这是不是我说的”。

### 4. 本轮触发

普通新消息：

```text
user: [云深不知处] 你觉得呢？
```

主动开口（没有新消息）：

```text
system: 本轮没有新消息；距你上次发言约 8 分钟。
你可以自然接着说、换个话题，或者保持沉默。
不要为了说话而重复已经问过/答过的问题。
```

上线补历史：

```text
system: 以下是你离线期间的消息，属于已经发生的旧消息；
不要当成刚刚发生，也不要逐条回复。
```

未验证 self：

```text
system: 账号历史（未验证）：以下内容来自你的 QQ 账号，但不是本 bot 发出的：
- ……
可能是主人手动登录，也可能是号被盗。不要把它放进 assistant 历史。
```

### 5. 引用

放在 user 内容里，不要放 JSON：

```text
user: [云深不知处] [引用 我：“原文”] 这条
```

### 6. 不要做

- 不要加 `【你上一句】`；
- 不要把 `recentMessages` 的 JSON 当 user message；
- 不要把 `self_unverified` 放进 assistant；
- 不要同时保留快照和结构化历史，造成重复；
- 不要把工具说明塞进常驻提示词，放工具 description。

### 7. 预算

- 历史只取最近 8–12 条、最近 30 分钟；
- 每条截 200 字；
- system 固定，不随历史增长；
- 当前新消息只出现一次，不要在 history 和 snapshot 里各放一遍。

### 8. provider 注意

如果网关不接受末尾的 `system`，主动 tick 可以用：

```text
user: [系统] 本轮没有新消息；你可以自然接着说、换话题或保持沉默。
```

但必须在固定 system 里写明：`[系统]` 开头不是主人说的话。优先还是用 `system`。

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
