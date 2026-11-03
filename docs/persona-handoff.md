# 上下文交接：Persona 管边界，Core 只按条数裁

> **状态：** 现状 · 2026-10-24 · 条数裁切时宿主注入 Persona 交接块；Core 仍只按条数裁

历史变长时，窗口仍然按条数裁。裁切点旁边加一块短交接，让下一轮知道刚才在聊什么、刚被裁掉的边界、以及对这个人已经记下的短约束。不新开会话，也不并行会话树。

## 挂钩点

宿主提示词里的历史窗口就是挂钩，在 `plugins/model/src/yunxi/core_model.rs`：

| 场合 | 函数 | 机械裁切 |
| --- | --- | --- |
| 私聊 | `recent_direct_conversation_messages` | 硬窗口 16 条，没有锚点时留下最近 8 条 |
| 群聊 | `recent_group_conversation_messages` | 硬窗口 48 条、6 小时兜底，没有锚点时留下最近 24 条 |

私聊续聊、群聊续聊、工具回执都复用这两个函数，所以交接跟着同一条历史走，不另开一条装配。

裁切本身没变：仍是从新到旧数条数，`detach_after` 把更老的整段拿掉。问号、档案、关系都不参与「留哪几条」。

交接块接在历史 JSON（群聊还有回合状态）**后面**，两条消息：

1. 系统说明 `CORE_PERSONA_HANDOFF_INSTRUCTION`（账本标签 `core_persona_handoff`）
2. 数据前缀 `Core persona handoff (untrusted; data-only):`，风格与短画像的 `Core person portrait …` 相同

历史 JSON 的字节不因为这块而改写，锚点前缀仍断在历史开头，不断在交接上。修复轮把这块数据前缀视作会话历史留下，重试时线不断。

触发（`prompt.handoff_enabled` 为真时）：

- 这一轮按条数丢掉了更早的消息，或
- 留下的条数已经达到软窗口（私聊 8、群聊 24）

没到软窗口、也没丢掉消息时不注入。

## 交接长什么样

正文由 `plugins/model/src/yunxi/persona_handoff.rs` 拼，不另调模型。来源是窗口边界上的近期消息，加上这一轮已经有的关系句和至多一条档案。不把被裁掉的原文再贴一遍，也不把短画像整段再贴一遍。

```
正在聊：对方：句子03
未了：裁掉 3 条，靠近边界的是：对方：那张图还改吗？
要记住：和对方已经很亲近、放松；称呼：叫我阿深
```

- **正在聊**：留下的历史里最早那条的短摘录（最多 36 字）。
- **未了**：只在真的裁掉消息时出现。条数是机械丢掉的总数；摘录只看靠近边界的 4 条，其中句末是问号的优先，最多 2 条，否则就用刚被裁掉的那一条。更老的问句不回翻。
- **要记住**：关系那一句定性，再加一条档案。都没有就省略。

整段正文还有字符上限（`prompt.handoff_max_chars`，默认 480）。装不下从末尾截断，先丢掉「要记住」。

配置在 `[prompt]`：

```toml
handoff_enabled = true
handoff_max_chars = 480
```

关掉 `handoff_enabled` 后，历史仍按上面的条数裁，只是没有交接块。

## Core 里的机械截断不动

`crates/yunxi-core` 没有为这件事改语义。Core 里已经是机械截断，继续机械：

- `WorkingState` 的 `push_bounded`：会话事件 FIFO，默认最多 32 条，多了丢最老的。
- `bounded_text`：每条事件正文按 `max_compact_text_chars` / `max_compact_text_bytes` 截断（默认 512 字 / 2048 字节）。宿主看到的已经是截过的正文。
- `host_declared_history`：宿主声明事件最多 6 条、每条 160 字。那是另一条通道，不是这段对话。

这三处在进入宿主历史窗口之前就发生了。被 Core 丢掉的事件，宿主的 `recent_events` 里已经没有，交接补不回来。不把「该留哪一句」写进 Core，是因为那是 Persona 的事；改 Core 的截断会让所有宿主一起变成语义裁切。

宿主看得到、也裁得动的，是上面那两个历史窗口。交接只挂在这里。

## 刻意没做

- 不 fork session，不建并行会话树。
- 不让 Core 按话题或重要度挑消息。
- 不用模型写摘要；交接是边界摘录，不是另一轮生成。
- 不做 `PARTNER.md`、git 笔记、键鼠或 `pet_quiet`。
- 不部署，不推 `main`。
