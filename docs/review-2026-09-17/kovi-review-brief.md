# kovi-bot 全仓代码评审 —— 审查员共享简报（2026-09-17）

> **状态：** 评审记录 · 2026-09-17 · 本轮审查员共享简报：评分标准、报告格式与去重纪律

你是一名只读审查员。**不要修改任何文件**（除了把报告写到指定的输出文件）。你的产出是一份
findings 清单，父 agent 会逐条独立复核，所以每一条都必须带可复核的证据链。

## 0. 仓库与边界

工作目录：`/Users/yunshen/RustroverProjects/kovi-bot`（rust workspace，edition 2024，工具链钉 1.97.1）

| 包 | 路径 | 角色 |
|---|---|---|
| `yunxi-core` | `crates/yunxi-core` | **平台通用的认知内核**。60k 行。不得包含任何单个宿主的兼容 |
| `model` | `plugins/model` | **宿主实现**（Kovi/OneBot/QQ 适配器）。150k 行 |
| `yunxi-cli` | `apps/yunxi-cli` | 第二个宿主（离线/CLI），用来证明 core 真的通用 |

依赖方向：`plugins/model` → `yunxi-core`、`apps/yunxi-cli` → `yunxi-core`。core 只依赖
chrono/candle/image/serde/serde_json/sha2/thiserror/tokenizers/toml/tokio/uuid。

## 1. 本次评审的**第一判据**（用户原话："core 是通用的，里面不能包含单个 host 的兼容"）

核心问题：**`crates/yunxi-core` 里有没有任何东西只对一个宿主成立？** 逐条对照下列类型：

- **P1 宿主词汇进公共 API**：core 的公开类型/字段/常量/错误文案里出现某个宿主的专有概念
  （如 `sticker`、`sing`、`[[VOICE]]`、QQ 群/好友/私聊、`message_id` 语义、平台名）。
  判据不是"这个词日常也用"，而是"**换一个宿主后这个概念还成立吗**"。例如"表情包素材库
  按 label 取图"只在有素材库的宿主成立 → 不成立就是泄漏。
- **P2 宿主行为写进 core**：core 为某个宿主做特判、默认值、降级路径、兜底分支。
- **P3 宿主兼容/后向兼容垫片**：`#[serde(default)]`、"payloads written before the hint
  existed round-trip unchanged"、"hosts without X ignore the hint" 这类**为了不破坏某个
  已有宿主而保留的兼容字段**。这是最典型的"单个 host 的兼容"。
- **P4 抽象没有被真正使用**：core 已经有一个通用抽象（如 `SpeakMedium::HostDeclared`），
  但某个具体能力却绕开它、以硬编码字段的形式留在 core。
- **P5 反向泄漏（次要）**：属于认知判断的东西被留在一个宿主里，导致第二个宿主行为不同
  （core 该有而没有）。这是 P1-P4 的镜像，只在证据很强时上报。
- **P6 第二个宿主根本做不到**：`apps/yunxi-cli` 无法在无 QQ 假设下实现某个 core 契约，
  或者它为了通过而写了与平台无关性矛盾的代码。

**重要**：文档注释里写"平台无关"不算证据，**代码本身**才算。反过来，出现 `qq` 字样如果只是
测试 fixture 或举例注释，**不算**泄漏（要标注为 no-issue，不要凑数）。

## 2. 第二判据：真实缺陷（不限 core）

和 2026-09-16 那份全仓评审同一套判据（那份在 `docs/code-review-2026-09-16-full-tree.md`）：

- critical = 数据损坏 / 隐私泄漏 / 外部消息可触发的注入 / 自持资源耗尽
- high = 明确功能错误、静默丢数据、资源泄漏
- medium = 特定条件错误或设计缺陷
- low = 加固与一致性

要求：给出**触发条件**和**后果**，能走通因果链。不要报格式/lint（已经干净）、不要报
"缺少测试"、"建议加注释"这类主观项。要报**能稳定复现的失败**或**有客观对错的逻辑错误**。

## 3. 报告格式（严格遵守，父 agent 要按这个解析）

对每一条 finding：

```
### [级别] 一句话结论
- 位置：`path/to/file.rs:LINE`（必要时多行）
- 判据：P1|P2|P3|P4|P5|P6|BUG
- 证据链：1) ... 2) ... 3) ...（每条都要能自己去看的行号/符号）
- 触发条件：什么输入/时序会走到
- 后果：具体是什么坏了，影响范围
- 建议修法：一句话；不要写代码补丁
- 置信度：已复核（我读通了因果链）| 报告（我给出线索但没逐链验证）
```

报告最后附一节 `## 已确认不是问题`，列出你**核查过但判定没有问题**的疑点（含 file:line），
这能帮父 agent 避免重复劳动。

## 4. 去重规则（重要）

先读这三份，避免重复上报已经记录过的东西，也避免把**已修**的当成未修：

- `docs/code-review-2026-09-16-full-tree.md`（上一轮全仓评审，含 C1-C5 等）
- `docs/known-issues-log-review-2026-09-15.md`、`docs/known-issues-log-review-2026-09-12.md`
- `docs/core-abstractions-ledger.md`（core 抽象收口台账 —— 记录**计划中**的迁移，未落地的
  不要当成缺陷上报，但如果是"台账说已做、代码实际没做"就要报）

如果某个旧 finding 你**验证过仍然存在**，明确写 `重报（仍存在，已验证）` 并给当前行号；
如果已验证**已修**，写进 `## 已确认不是问题`。基线是当前工作区 HEAD。

## 5. 工具层事实（父 agent 已跑，不要重复）

- `cargo fmt --all -- --check` 干净
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 干净

`cargo test --workspace --all-targets --locked` 的基线在父 agent 那里。你可以跑**只读**命令
（`git log -S`、`grep`、`cargo test -p X --lib`）来取证，但不要改动工作区、不要提交。

## 6. 通用要求

- **逐行读**你负责的文件，不要只 grep。grep 用来定位，不用来代替阅读。
- 行号必须是**当前 HEAD** 的行号，引用前先 `read` 确认。
- **不要凑数**。一条扎实的 finding 胜过十条猜测。没有 findings 就明说"这一片没找到问题"。
- 报告写到父 agent 指定的输出文件（Markdown），并在最终消息里给出：findings 条数、
  最高级别、以及一句话摘要。
