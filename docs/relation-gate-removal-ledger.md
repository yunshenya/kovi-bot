# 台账：拆掉"被点名按关系概率静默"这道机械门 + 给她一个查关系的工具

> **状态：** 台账 · 2026-09-16 · 拆关系概率门的收口记录；行号按 639cfc5

> 用途：换会话时直接照这份台账开工，不必重新侦察。
> 所有行号都是 **`639cfc5`（当时的 HEAD）** 上的位置；工作区若已被人改动，以**符号名**为准。

## 0. 为什么要做（用户口径，2026-09-16）

用户原话的意思是：**"这样设计不好，很像概率机器……应该是她回复前默认调用工具查询那个人的好感度，
通过一个工具查询，然后她就能知道这个人和她关系好不好、该不该回，而不是这种机械性的，太冰冷了。"**

已确认的两条决定：

1. **方案 A**：给她一个"查关系"的工具 + "拿不准时先查"的习惯（ReAct）。
   **保留**每轮零成本的那句关系语气提示（`affect_tone_guidance`，见 `plugins/model/src/yunxi/core_model.rs`
   的 `affect_tone_guidance`：喜欢/有好感/生分/还不熟）作为底。
2. **彻底拆掉概率门**：关系只作她判断的依据，不再"因关系差而随机静默"。
   **限流、reply gap、群级冷却（GROUP_COOLING）、纯图片静默全部保留**——那是防刷屏与防冷群打扰，
   不是关系策略。

## 1. 当前状态（截至 2026-09-16 23:2x）

### 1.1 已完成并验证：止血（可逆的一条配置，**不是**真正的修法）

- 服务器 `current/bot.conf.toml` 的 `[group_interjection]` 里加了
  `addressed_reply_probability_floor = 1.0`（并写明"拆门后连同参数一起删除"）。
- 语义依据：`chance = clamp(floor + 好感权重·好感 + 熟悉权重·熟悉 − 张力权重·张力, MIN, 1.0)`
  （`config/group_interjection.rs` 的 `addressed_reply_chance`）。floor = 1.0 → clamp 后恒为 1.0
  → **这道门不可能再静默任何人**。
- 生效验证：`POST /api/config/reload` 返回 `ok:true`，生效值 = 1.0。
- 行为验证：23:15 之后日志里 `群聊被点名但按关系概率保持静默` **0 条**，`[send]` 5 条。
- 配置备份：`/var/backups/kovi-bot-toml-20260916-225114`、`/var/backups/kovi-bot-toml-20260916-231506`。

**结论：用户"叫她不理"的体感问题已经解决。剩余工作没有用户可见效果（是清理 + 能力）。**

### 1.2 生产与仓库

| 项 | 值 |
|---|---|
| 线上 revision | `639cfc5b0dd269e311f6daf825992f4a01f7c933`（起服 22:58:59，PID 以 `systemctl show kovi-bot -p MainPID --value` 为准） |
| 部署路径 | `/home/ubuntu/kovi-bot/current`（symlink 到 `releases/<sha>`） |
| 生产主配置 | `current/bot.conf.toml`（**注意**：`--no-build` 发布时继承上一版配置，改动会延续） |
| 运行时覆盖 | `runtime/bot.conf.override.toml`（**不随发布重写**，适合放部署专属覆盖） |
| 后台 | `http://127.0.0.1:6098`，登录 `GET /?token=$(cat runtime/.yunxi-admin-token)`，热加载 `POST /api/config/reload`（**返回生效后的合并配置，是最好的验证手段**） |
| 仓库 HEAD | `639cfc5`，已推送 origin/main |

**发布只走本地通道**：`./scripts/deploy-local.sh`（`--dry-run` 只编译打包；`--no-build` 跳过编译）。
**禁止用 GitHub Actions 发布**：`.github/workflows/deploy.yml` 已按仓库策略加了守卫（任何 dispatch
立刻 `exit 1`），因为那条路会用模板整份重生成 `bot.conf.toml` 并写入 `[model.access_list]`，而仓库里
`KOVI_ALLOWED_FRIENDS` / `KOVI_ALLOWED_GROUPS` 未配置 → 白名单会被收成"只有主人、群为空"。

### 1.3 ⚠️ 工作区有**非本次工作**的未提交改动（开工前必须先处理）

`git status` 显示 9 个文件被改动，**不是本台账作者改的**（作者的改动全部已提交，最后一个是 `639cfc5`）：

```
bot.conf.example.toml                          plugins/model/src/lib.rs
bot.conf.toml                                  plugins/model/src/model/group.rs
plugins/model/src/admin/config_docs.json       plugins/model/src/model/mod.rs
plugins/model/src/config/group_interjection.rs plugins/model/src/yunxi/bridge.rs   (+164 行)
plugins/model/src/yunxi/core_model.rs
```

判据：`bridge.rs` 里门仍在（`apply_addressed_reply_gate` / `按关系概率保持静默` 共 16 处命中）、
没有 `relation.lookup`、`group_interjection` 的概率字段仍在；diff 主要落在 `model/group.rs`、`lib.rs`、
`model/mod.rs`、两个 `bot.conf`、`config_docs.json`——像是**另一条线**的工作。

**开工前先问清这批改动怎么办**（保留 / 提交 / 丢弃），否则会在同一批文件上互相覆盖
（2026-09-16 已发生过两次覆盖）。

## 2. 待办 1–6（按顺序做；①+② 一次落地，③+④ 一次落地）

### ① 拆门（代码）

文件 `plugins/model/src/yunxi/bridge.rs`：

- 删 `fn apply_addressed_reply_gate`（`639cfc5` 上 4664–4697）与 `fn log_addressed_reply_gate_silence`
  （4701–4708）。
- 唯一生产调用点：**4226** `let (effective_addressed, recent_agent_reply) = apply_addressed_reply_gate(...)`。
  拆门后语义 = "点名就是点名"：直接用 `message.addressed_to_agent`（以及 `recent_agent_reply` 的既有
  来源），不再有任何抽签。
- 连带清理：
  - `InboundMessage.addressed_reply_gate` 字段（约 2320 的文档段 + 字段本身）与它的**抽签点**
    （`classify_group` 内，约 460 附近的注释指向处）；
  - `FamiliarityCache::admits_addressed_reply`（约 1719–1737）——只为这道门存在，连同它的缓存一起删；
  - 4710 那句 "`effective_addressed` 是**概率闸门之后**的点名结论" 的注释要改写；
  - 测试调用点 8 处：5420 / 5467 / 5472 / 5509 / 5514 / 5519 / 5524 / 5538 / 5553。

文件 `plugins/model/src/config/group_interjection.rs`：

- 删 4 个字段：95 `addressed_reply_probability_floor`、100 `addressed_reply_affinity_weight`、
  108 `addressed_reply_familiarity_weight`、112 `addressed_reply_tension_weight`；
- 删 `fn addressed_reply_chance`（290–303）；
- 删 ConfigSetting 四条（428–441）、默认值（512–515）、参数有界校验与两条测试
  （542–630：`addressed_reply_chance_is_driven_by_the_relation_dimensions`、
  `addressed_reply_probability_parameters_are_bounded`）。
- **保留**：`addressed_reply_gap_secs`（177）、`addressed_reply_rate_limit`（191）及其校验/测试。

### ② 配置清理（**必须与①同批落地**）

字段从 schema 删掉后，配置里残留的键会被**往返判据**（commit `c372871`）判成未知键 →
每次启动告警、后台保存**拒收**。所以同一批必须：

- `bot.conf.example.toml`：删 299–308 那四个键；
- 服务器 `current/bot.conf.toml`：删临时键 `addressed_reply_probability_floor = 1.0`（含其上方三行注释），
  以及若存在的其它三个键；
- 重新生成文档：`python3 tools/admin-docs/extract_config_docs.py`（产出
  `plugins/model/src/admin/config_docs.json`；新嵌套结构要在脚本的 `STRUCT_TO_SECTION` 里登记）。

### ③ 新增工具 `relation.lookup`

- **定义**：`plugins/model/src/model/tool_access.rs`（现有 30 个工具同一风格；可参考
  `group.members.search`（607）、`private.contacts.search`（666）的写法）。
  建议：参数为可选 person（默认当前说话人），描述里写明"用于在拿不准该不该回/该用什么语气时
  先看看你和这个人的关系"。
- **执行器**：读现成的关系投影（`plugins/model/src/yunxi/peer_context.rs` 的 `relation()`，
  返回 `RelationSnapshot`），输出**五维**（好感/信任/熟悉/自在/张力）+ 一句人话解读
  （例："好感偏正面、信任一般、眼下有点生分"）。
- **约束**：结果**不得把 QQ 号写进正文**（`CORE_MEMORY_IDENTITY_INSTRUCTION` 已写死：号只用于认人）；
  工具只影响"该不该开口/用什么语气"，不进任何身份判定。
- 可用条件：群聊与私聊都可用。

### ④ 提示词一句（不是硬策略）

`plugins/model/src/yunxi/core_model.rs` 的群聊指令（与 `CORE_MEMORY_IDENTITY_INSTRUCTION` 同区）：

> 被点名要回应；拿不准该不该接时，可以先查一下你和这个人的关系再自己决定；
> **不要因为关系冷就假装没看见。**

（③ 做完后这句里的"查一下"才有落点；若先只做 ①②，这句应写成不带工具的版本。）

### ⑤ 验证

- 单测：工具返回五维；点名消息不再被关系门丢弃；`cargo test -p model --lib` + `cargo clippy
  -p model --all-targets --all-features -- -D warnings`（仓库 CI 同款）。
- 发布：`./scripts/deploy-local.sh`（**本地通道**）。
- 上线后看日志：`群聊被点名但按关系概率保持静默` 不再出现；被点名时回复率上升。
- 建议再用 `POST /api/config/reload` 取一次生效值，确认配置里那四个键已彻底消失且无未知键告警。

### ⑥ 提交与汇报

- 分两次提交：`①+②`（清死机器，行为不变）、`③+④`（把判断权交给她）。
- 提交信息写清"改了什么 + 为什么"，跟随仓库既有中文风格；**只 commit，push 需用户明确要求**。
- 汇报：动了什么 → 为什么 → 对外行为变化 → 怎么验证 → commit hash。

## 3. 未决问题（开工时一并问用户）

1. **另一处随机**：`config/group_interjection.rs:20` 的 `response_probability_percent`（默认 45）是
   **未点名**消息是否进入语义评估的抽样概率——同一类"机械概率"，但管的是未点名场景、涉及抽样成本。
   按用户口径大概率也要改（改成"给她信息 + 她自己判断"或提高确定性），**未获确认前不要动**。
2. 工作区那 9 个文件怎么处理（见 §1.3）。

## 4. 背景知识（新会话必读，避免踩已踩过的坑）

- **关系五维的用途**：`亲和/熟悉` 决定群聊**未点名**消息是否确定性放行（`bridge.rs` 的 `admits_sampling`，
  生产阈值：熟悉 ≥ 0.8 / 好感 ≥ 0.5）；`信任` 决定主动私聊候选（`peer_context.rs`，门限 2/9−0.001）；
  `张力` ≥ 0.6 触发群聊静默门控（与本次要拆的"概率门"**不是同一道门**，拆门**不要顺手拆它**）。
- **认人只比号**：记忆行是 `[HH:MM:SS] 群成员 QQ=<号> 群名片="…" QQ昵称="…": 正文`（commit `56e4e49`）；
  提示词要求默认用 `QQ昵称` 称呼，昵称不像个称呼（emoji/括号/过长）时用群名片（commit `639cfc5`）。
- **配置判据**：未知键用"反序列化再序列化"的往返判据（`config/mod.rs` 的 `unknown_keys_in_source`，
  commit `c372871`）；改 schema 必须同批清配置，否则告警/拒收。
- **今天是数据清空日**：关系五维与记忆今天被清零过，所以"关系值接近 0"是当前所有人的常态——
  这也是那道概率门在当前显得格外冷的原因。
