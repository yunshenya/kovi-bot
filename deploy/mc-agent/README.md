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

1. **本能目标**：背包木头 < 16 → 采集 `oak_log`；否则 → 在 8–24 格内随机探索（`GoalXZ`，只认水平坐标；失败会掉头脱困）。
2. **目标持久化**：`~/.mc-agent/goal.json`，重启后继续。
3. **连续失败 3 次** → 切到探索，避免卡在一个采不到的点。

**生存反射**（每 0.6 秒，优先于自主循环）：

- 3 格内敌对生物 → 换最好的武器攻击；
- 血量 ≤ 6 且 5 格内有怪 → 转身逃跑 1.2 秒；
- 饥饿 ≤ 16 且有食物 → 自动吃；
- 血量 ≤ 8 时即使正在执行动作也允许反射介入。

`AGENT_AUTONOMY=0` 可整体关闭自主循环（只保留显式动作与反射）。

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
