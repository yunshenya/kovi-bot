# mc-agent：芸汐的 Minecraft 具身后端

让她以**真实玩家身份**进服：kovi-bot 通过 `mc_bot_*` 工具读写她的状态和动作，
她自己则靠生存反射和自主循环在游戏里活着。

```
QQ → kovi-bot（surf agent）→ mc_bot_* 工具 → mc-agent（本目录）→ minecraft.yunshen.life
```

## 前置条件

- Linux 主机，Node.js **22 LTS**（`/opt/node` 或任意 PATH）。
- **一个独立的正版微软账号**（服务器 `online-mode=true`，离线号进不去）。
- 账号在 Xbox 隐私设置里允许「加入多人游戏」。
- sidecar 只监听回环地址；kovi-bot 与它同机或经私网访问。

## 安装

从本仓库根目录执行，复制全部顶层 `*.js` 运行模块、依赖声明和 systemd 单元。
`agent.js` 会导入多个本地模块，渲染模块还会间接导入 `png.js`，只复制入口和登录脚本无法启动：

```bash
mkdir -p ~/mc-agent
cp deploy/mc-agent/*.js deploy/mc-agent/package.json \
  deploy/mc-agent/mc-agent.service ~/mc-agent/
cd ~/mc-agent
npm install --no-audit --no-fund
```

国内机器建议：

```bash
npm config set registry https://registry.npmmirror.com
```

## 首次登录（device code）

```bash
MC_USERNAME=yunxi node login.js
```

控制台会打印：

```
DEVICE_CODE_URL https://www.microsoft.com/link
DEVICE_CODE XXXXXXXX
```

用**那个正版账号**在浏览器打开链接、输入码、授权。成功后 token 缓存在
`~/.mc-agent/auth/`（目录 0700），之后 `agent.js` 复用，不用重复登录。

> `MC_USERNAME` 只是 token 缓存的键，不是游戏内名字；游戏内名字由账号档案决定。

## 运行

```bash
node agent.js
```

systemd：

```bash
sudo install -m 644 mc-agent.service /etc/systemd/system/mc-agent.service
sudo systemctl daemon-reload
sudo systemctl enable --now mc-agent
```

环境变量放在 `~/.mc-agent/env`（0600）：

```bash
MC_HOST=minecraft.yunshen.life
MC_PORT=25565
MC_VERSION=1.21.4             # 别改回 1.21.11：那版 mineflayer 走不动，见「已知问题」
MC_USERNAME=yunxi
AGENT_PORT=6097
MC_OWNER_NAME=WeissHymmnos  # 只有这个 MC 名能让她做动作

# sidecar 不调模型：这两项只用来把游戏聊天交给 kovi-bot 那颗脑子
MC_EVENT_URL=http://127.0.0.1:6098/api/mc/event
MC_EVENT_TOKEN=...          # /home/ubuntu/kovi-bot/runtime/.yunxi-admin-token

# 单脑决策：状态 → 情境卡 → POST /api/mc/tick（同一个 owner 私聊会话）
BRAIN_ENABLED=1
TICK_URL=http://127.0.0.1:6098/api/mc/tick
TICK_TOKEN=...              # 同上，.yunxi-admin-token
TICK_MAX_PER_HOUR=20        # 硬上限；实际目标 5–8 次/小时
TICK_IDLE_SECS=300          # 空闲多久问一次（180=闲不住，600=爱发呆）
TICK_MIN_GAP_SECS=90        # 两次打扰的最小间隔，防事件连发

# 本地模型已删除：留这个变量只是为了明确关掉，不再有第二个人格
LLM_ENABLED=0
```

> `TICK_TOKEN` 与 `MC_EVENT_TOKEN` 是同一个文件（`runtime/.yunxi-admin-token`）。
> 两个入口都要求 `Authorization: Bearer` + `x-mc-token`，且只监听回环。

## HTTP 接口

除 `/health` 外都要求 `Authorization: Bearer <token>`，token 首次启动生成在
`~/.mc-agent/api-token`（0600）。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/health` | 连接状态 |
| GET | `/state` | 坐标、血量、饥饿、背包、在线玩家、最近敌对生物、天/时刻、当前目标与失败次数、最近动作、脑状态 |
| POST | `/action` | `{action, args}`：`say` / `goto` / `follow` / `mine` / `stop` / `goal` / `craft` / `smelt` / `place` / `dig` / `tunnel` / `container` / `give` / `sleep` / `wake` / `fish` / `mount` / `dismount` / `plant` / `pillar` / `bridge` / `attack` / `equip` / `drop` / `jump` / `look` / `wait`，，`screenshot`（`mode=view` 第一人称画面 / `mode=map` 俯视地形图，返回 PNG 的 base64；bot 侧负责发到 QQ），以及两个诊断动作 `walk` / `debug_path`（后者只读） |
| GET | `/goal` | 当前目标、失败次数与 stalled 状态 |
| POST | `/goal` | `{kind:"gather",block:"oak_log",count:16}` 设目标；`{clear:true}` 清空 |

`attack` 对生物和玩家一视同仁（`times` 可连打，玩家会真掉血），不做友伤过滤；
`mine` 走 `collectBlock`（只采自然方块，`ignoreNoPath`），精确拆指定坐标用 `dig`——
`dig` 能拆玩家放的方块，但 GriefPrevention 领地内会被服务端拒绝。

## 单脑决策（tick）

**只有一颗脑子**：kovi-bot 的 owner 私聊会话。QQ 聊天、游戏聊天、每步自主决策
全部走它，人格/记忆/工具完全复用；sidecar 不再调模型。

```
状态 diff / 事件
  → 拼情境卡（tick.js）
  → POST /api/mc/tick  {card}
  → kovi-bot 注入 owner 私聊会话（同一个 prompt 人格）
  → 她读人格 + 记忆 + 卡，调一个 mc_bot_* 动作
  → 返回 {delivered, reason}；sidecar 按结果排下一次
```

触发（`tick.js`，状态 diff 而不是固定定时）：

| 触发 | 说明 |
|---|---|
| 掉血 ≥ 3、敌对进 12 格、目标进度变化、天亮/天黑、玩家进出 | 有最小间隔（默认 90 秒） |
| 死亡、目标完成、目标做不动了 | 立即，不等最小间隔 |
| 空闲到 `TICK_IDLE_SECS` | 没人找她时，每 3–5 分钟自己看一眼 |

节流与保护：

- `TICK_MAX_PER_HOUR=20` 是硬上限，用完就完全不再注入，只留反射；
- 主人最近 3 分钟说过话、或还有未读时，bot 那一侧直接跳过（返回
  `delivered=false, reason=owner-active/unread-pending`），不打扰也不占预算；
- `busy` 会 15 秒后重试（最多两次），重试不占预算；
- 沉默配额：最近 10 次 tick 最多开口 2 次，用尽时卡里会写「这轮先别开口」
  （危险、被叫、承诺完成时不限）。

回合口径（在 bot 里硬保证，不靠提示词）：只给 `mc_bot_*` 动作工具、最多执行
一个动作、输出 ≤ 200 token、正文不进 QQ、不查 `mc_bot_status`、不调 `qq_*`。

**上下文不随 tick 增长**：tick 的卡是「运行时 system」消息，不进会话历史；
历史只有最近 12 轮 QQ 对话（超过 700k token 时按 user 边界丢最早的回合）。

### 目标执行器（只执行，不决策）

`mc_bot_goal` / `POST /goal` 下的目标持久化在 `~/.mc-agent/goal.json`，每 2.5 秒
推进一步：

目标有四种：

| kind | 参数 | 执行器怎么推 |
|---|---|---|
| `gather` | `block` `count` | 每 2.5 秒采一格，`done/count` |
| `build` | `block` `x,y,z` `w,d,h` `door` | 空心小屋逐块补（地板+四壁，正面留 2 格门洞），最多 400 块；位置被占先挖掉 |
| `tunnel` | `x,y,z` | 开挖掘寻路走过去（会刨开挡路方块） |
| `farm` | `crop` `size`（可选 `x,y,z`） | 一格一格翻土 + 下种 |

- 目标完成 → 记 `goal_done`（立即触发一次 tick），目标清空；
- 连续失败 3 次 → 标 `stalled`、记 `goal_failed`（立即触发），**不自己绕路、
  不自己换目标**：把失败写进卡里，让那颗脑子决定换做法还是先放下。

规则不再自己挑目标（原来的「先攒木头→探索」和随机歇着已删除）：那是第二个决策者。

### 生存反射（每 0.6 秒，优先于一切动作）

- 3 格内敌对生物 → 换最好的武器攻击；
- 血量 ≤ 6 且 5 格内有怪 → 转身逃跑 1.2 秒；
- 饥饿 ≤ 16 且有食物 → 自动吃；
- 血量 ≤ 8 时即使正在执行动作也允许反射介入。

## 游戏聊天（只转发）

游戏里有人叫到她的名字（`芸汐` / `yunxi4869` / `yunxi`），或主人（`MC_OWNER_NAME`）
说话时，sidecar 把这句话 `POST /api/mc/event` 交给 kovi-bot 的**主人私聊那颗脑子**，
共用同一份会话、记忆与人格；回不回应、说什么，都由它调 `mc_bot_chat` 决定。

- **转发频率**：同一玩家 15 秒冷却；她要不要理、理几句由那颗脑子决定。
- **不做的事**：sidecar 不调模型、不写人格提示、不自己开口（「走近打招呼」与
  「自言自语」这两条规则已删除——那是第二个声音）。
- **非主人的动作请求**：聊天是不可信输入，只有主人能让她做事；这条门禁在 bot 的
  `mc_bot_*` 工具里（`Host::owner_private`），不在提示词里。
- **调试**：`POST /react {from, text}` 可以模拟一条聊天，不用真的开游戏客户端。

## 安全

- **不要把 sidecar 暴露到公网**：`agent_url` 只应指向 `127.0.0.1`。
- `~/.mc-agent/api-token`、`~/.mc-agent/auth/` 是凭据，权限 0600/0700，不要提交。
- 账号密码不经过本服务：登录走微软 device code，本服务只保存 token。

## 第一人称画面：两套引擎

`screenshot` 的默认引擎是**自带光线投射**（`render.js`，零依赖、几何一定正确、
方块是近似纯色）。可选引擎是 `prismarine-viewer` + headless Chromium（`viewer.js`，
真实材质），开关：

```bash
VIEWER_ENGINE=viewer   # 或调用时传 engine=viewer；失败会自动退回光线投射
CHROME_PATH=/home/ubuntu/.mc-agent/chrome/chrome/linux-131.0.6778.204/chrome-linux64/chrome
```

> **这套依赖默认不装**（见 `package.json`：prismarine-viewer / puppeteer / canvas 都不在里面）。
> 服务器上曾经装过一轮（约 1 GB node_modules + 240 MB Chromium），因为几何问题没解决、
> 平时用不上，已清掉。要用时按下文自己装回来。

安装（这台机器到 Google Storage 只有十几 KB/s，Chromium 建议本地下好再传）：

```bash
cd ~/mc-agent
# 三个依赖要手工加回来（默认不在 package.json 里）
npm install --no-audit --no-fund prismarine-viewer@1 puppeteer@23 canvas
sudo apt-get install -y build-essential libcairo2-dev libpango1.0-dev libjpeg-dev \
  libgif-dev librsvg2-dev libpixman-1-dev   # node-canvas 要编译
PUPPETEER_SKIP_DOWNLOAD=1 npm install
# 然后把 chrome-linux64.zip 放到 ~/.mc-agent/chrome/chrome/linux-131.0.6778.204/ 解开
```

**当前状态**：真实材质能出图（960×540、约 200KB），但 prismarine-viewer 在
1.21.4 上的区块几何是错的——方块会飘在天上，所以默认没启用它。

默认的光线投射引擎现在也**带真实贴图**（`minecraft-assets` 的 16×16 PNG，
按命中点 UV 最近邻取样），并加了两件事：

- **天光**：每列最高实心方块记在快照里，露天的方块按昼夜给足光、地洞里压暗
  （夜里洞内留 0.34 的下限，否则截图是一片纯黑）；
- **点光源**：快照里收集火把/灯笼/萤石/岩浆（≤48 个），按距离衰减补光。

**已知差别**：`minecraft-assets` 每个方块只给一张贴图（`grass_block` 给的是侧面，
所以草地顶面看着像泥土）；要按面贴图得解析 `blocksModels`，那是另一件事。诊断入口：
`/action viewer_status`，以及日志里的 `VIEWER_RATIO`（每帧"非天空像素"占比，
用来判断世界到底画出来没有）。

## 已知问题

| 现象 | 原因 / 处理 |
|---|---|
| `does the account own minecraft?` | 账号没有 Java 版，或登错了账号 |
| `Profile not found, please restart your launcher` | 新档案，sessionserver 还没同步；启动一次官方客户端或等 10–60 分钟 |
| 进服几秒被踢（**服务端** 26.3+） | mineflayer 不发 `client_tick_end`，26.3 起会被踢；本服（服务端 1.21.11）不受影响，客户端版本另见下一行 |
| 聊天被拒 / secure profile | 服务端 `enforce-secure-profile=true` 时可能拒绝；必要时关掉（安全权衡） |
| 能算路但一格不动（`walk` 位移为 0、`goto` 一律超时） | `MC_VERSION` 写成了 `1.21.11`：mineflayer 4.39 在该版本的碰撞/物理数据对不上，路径算得出来（`debug_path` 返回 `path_status: success`）但客户端推不动人。改成 `MC_VERSION=1.21.4`（服务器有 ViaVersion，老客户端能进）即恢复，**别改回去**，详见下节 |
| 她反复死亡 | 没有装备/食物时正常；反射只保证「会反击、会跑、会吃」，不保证活 |
| 完全没有自主动作 | 看 `TICK_DISABLED`：`BRAIN_ENABLED=1`、`TICK_URL`、`TICK_TOKEN` 缺一不可；再看 `~/.mc-agent/ticks.jsonl` 里最近几次的 `delivered`/`skip` |

### 协议版本必须用 1.21.4（2026-11-13 实测）

现象：她站在平地上、`physics: true`、目标就在两格外，`goto` 却 20–60 秒超时；
`/action walk {"ms":1500}` 前后坐标完全一样（`moved: false`），而同一个目标
`/action debug_path` 返回 `path_status: success, path_len: 4`——**路是通的，人不动**。

根因是协议版本：`MC_VERSION=1.21.11` 时 mineflayer 4.39 的物理/碰撞判定对不上，
客户端每帧都认为站不住，水平移动全被吃掉。改成 `MC_VERSION=1.21.4` 后同一条
`walk` 立刻位移 1.2 格，建造随之正常（3×3 小屋真实砌出 13 块，逐块核过）。

排查"走不动"时按顺序跑这两条，别先去调寻路参数：

```bash
TOKEN=$(cat ~/.mc-agent/api-token)
# ① 裸前进：moved=false ⇒ 版本/物理问题；moved=true ⇒ 才轮到查寻路
curl -sS -X POST http://127.0.0.1:6097/action -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"action":"walk","args":{"ms":1500}}'
# ② 路径本身：status=success 但 ① 不动 ⇒ 客户端物理，不是寻路
curl -sS -X POST http://127.0.0.1:6097/action -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"action":"debug_path","args":{"x":33,"y":66,"z":-289}}'
```

同一个根因的下游症状（不要逐个当独立 bug 修）：`goto` 报 `no path` /
`Took to long to decide path to goal!` / `go-near timeout`，`bridge` 返回
`{"bridge":0}`，采集类动作反复 `no path`。

## 边界

- 不做复杂建造、红石、PVP；寻路只保证走到，不保证优雅。
- 一个账号只能跑一个实例；重复登录会互踢。
- 她的「想做什么」全部来自 kovi-bot 的 owner 私聊会话（`mc_bot_*` 工具或 tick 卡）；
  sidecar 只负责执行、生存反射和按节奏打扰。
