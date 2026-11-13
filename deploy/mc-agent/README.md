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

```bash
mkdir -p ~/mc-agent && cd ~/mc-agent
# 把本目录的 agent.js / login.js / package.json 拷进来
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
MC_VERSION=1.21.11
MC_USERNAME=yunxi
AGENT_PORT=6097
AGENT_AUTONOMY=1

# LLM 在环（游戏内聊天）；关掉就只保留规则驱动的自主循环
LLM_ENABLED=1
LLM_BASE_URL=https://api.deepseek.com
LLM_MODEL=deepseek-flash
LLM_API_KEY=...             # 与 kovi-bot 的 BOT_API_TOKEN 同一个 key，只放 0600 文件
MC_OWNER_NAME=WeissHymmnos  # 只有这个 MC 名能让她做动作
LLM_MAX_PER_HOUR=30

# 把游戏事件转给 kovi-bot（同一份记忆）：配了这两项就不再走本地模型
MC_EVENT_URL=http://127.0.0.1:6098/api/mc/event
MC_EVENT_TOKEN=...          # /home/ubuntu/kovi-bot/runtime/.yunxi-admin-token
```

## HTTP 接口

除 `/health` 外都要求 `Authorization: Bearer <token>`，token 首次启动生成在
`~/.mc-agent/api-token`（0600）。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/health` | 连接状态 |
| GET | `/state` | 坐标、血量、饥饿、背包、在线玩家、最近敌对生物、最近聊天 |
| POST | `/action` | `{action, args}`：`say` / `goto` / `follow` / `mine` / `place` / `attack` / `equip` / `drop` / `jump` / `look` / `wait` / `stop` |
| GET | `/goal` | 当前自主目标与开关 |
| POST | `/goal` | `{kind:"gather",block:"oak_log",count:16}` 设目标；`{clear:true}` 清空 |

`attack` 拒绝玩家目标；`mine` 走 `collectBlock`，不做地形破坏。

## 自主循环

没有 QQ 指令时（`busy == 0`）每 2.5 秒推进一步：

1. **目标优先级**：主人通过 `mc_bot_goal`（或 `POST /goal`）下的目标优先；没有就按本能：
   背包木头 < 16 → 采集 `oak_log`，否则在 8–24 格内探索（`GoalXZ`，失败会掉头脱困）。
2. **目标持久化**：`~/.mc-agent/goal.json`，重启后继续；带 `note` 的目标标记 `owner: true`。
3. **做不动时绕行**：主人目标连续失败 3 次**不丢弃**，先去附近转 60 秒找资源/路，再回来试；
   本能目标连续失败 3 次则切探索。
4. **像人一点的节奏**：每步之后有 1/4 概率歇 3–8 秒、转视角看四周；有玩家走到 10 格内
   会转头打招呼（同一人 15 分钟一次）；有玩家在线时，完成一趟采集会说一句
   （5 分钟最多一次，避免变成刷屏）。
5. **状态可读**：`GET /state` 的 `activity`（砍树/探索/打架/逃命/歇一会儿）、`goal`、
   `autonomy` 会跟着变，问「你在干嘛」可以直接答。

**生存反射**（每 0.6 秒，优先于自主循环）：

- 3 格内敌对生物 → 换最好的武器攻击；
- 血量 ≤ 6 且 5 格内有怪 → 转身逃跑 1.2 秒；
- 饥饿 ≤ 16 且有食物 → 自动吃；
- 血量 ≤ 8 时即使正在执行动作也允许反射介入。

`AGENT_AUTONOMY=0` 可整体关闭自主循环（只保留显式动作与反射）。

## LLM 在环（游戏内聊天）

游戏里有人叫到她的名字（`芸汐` / `yunxi4869` / `yunxi`），或主人（`MC_OWNER_NAME`）
说话时，sidecar 会把这批聊天交给「一颗脑子」，由它决定「回一句」还是「做个动作」。

两种模式：

- **转发给 kovi-bot**（`MC_EVENT_URL` + `MC_EVENT_TOKEN`，并把 `LLM_ENABLED=0`）：
  事件进**主人私聊那颗脑子**，共用同一份会话、记忆与人格；回复由它调 `mc_bot_chat`
  发回游戏。推荐。
- **本地模型**（`LLM_ENABLED=1`，不配事件入口）：响应更快，但和 QQ 那边是两颗脑子。

- **工具**：`say`（所有人可用）、`follow` / `gather` / `stop`（**只有主人**能触发）；
  非主人让她做事，工具直接返回「只有主人能让你做动作」，她只能回话。
- **动作优先**：主人明确下令（跟着我/过来/砍 X/停下）但模型只回话没调工具时，
  会再补一轮「你还没调用工具」的纠正，避免嘴上答应、身体不动。
- **频率**：2.5 秒合并窗口、同一玩家 15 秒冷却、全局每小时 30 次（`LLM_MAX_PER_HOUR`）。
- **注入边界**：聊天是不可信输入，系统提示明确「只有主人能让你做动作」；回复会去掉
  颜色码、换行并截断到 200 字。
- **调试**：`POST /react {from, text}` 可以模拟一条聊天，不用真的开游戏客户端。

成本：每次反应约 1–2k token，按 `LLM_MAX_PER_HOUR` 封顶；`LLM_ENABLED=0` 可整体关掉。

## 安全

- **不要把 sidecar 暴露到公网**：`agent_url` 只应指向 `127.0.0.1`。
- `~/.mc-agent/api-token`、`~/.mc-agent/auth/` 是凭据，权限 0600/0700，不要提交。
- 账号密码不经过本服务：登录走微软 device code，本服务只保存 token。

## 已知问题

| 现象 | 原因 / 处理 |
|---|---|
| `does the account own minecraft?` | 账号没有 Java 版，或登错了账号 |
| `Profile not found, please restart your launcher` | 新档案，sessionserver 还没同步；启动一次官方客户端或等 10–60 分钟 |
| 进服几秒被踢（26.3+） | mineflayer 不发 `client_tick_end`，26.3 起会被踢；1.21.11 不受影响 |
| 聊天被拒 / secure profile | 服务端 `enforce-secure-profile=true` 时可能拒绝；必要时关掉（安全权衡） |
| 她反复死亡 | 没有装备/食物时正常；反射只保证「会反击、会跑、会吃」，不保证活 |

## 边界

- 不做复杂建造、红石、PVP；寻路只保证走到，不保证优雅。
- 一个账号只能跑一个实例；重复登录会互踢。
- 自主循环是**规则驱动**的（采集/探索/生存），不是 LLM 每步决策；
  需要她「想」做什么时，通过 kovi-bot 的 `mc_bot_*` 工具或 `/goal` 下目标。
