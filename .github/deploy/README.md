# 本地发布与回滚

仅使用 [deploy-local.sh](../../scripts/deploy-local.sh)。GitHub Actions 只承担 CI。**部署单位是一对程序**，在同一个 `current` 目录中运行桥接和大脑。

## 离线验包

准备 Rust Linux 目标、cargo-zigbuild、Zig 和本机 Python 3 标准库。下列命令不读取 `server-login`、不登录远程主机，也不切换服务。

```bash
./scripts/deploy-local.sh --dry-run
./scripts/deploy-local.sh --help
```

本地归档在 `target/kovi-release-*.tar.gz`，包含 `kovi-bot`、`yunxi-agent`、`REVISION`、`PAIR` 和仅用于缺键提示的 `bot.conf.example.toml`。打包时逐项读取这五个文件，用固定时间、属主和权限创建归档，不附加扩展属性。同一打包环境下，五个文件内容相同即可重现压缩包摘要。PAIR 记录协议、状态目录和两个程序的 SHA-256。未提交改动会产生 dirty 版本。只有干净工作区且清单与两个文件都一致才允许 `--no-build`。

## 上线前核对

以下均相对于服务器的 `/home/ubuntu/kovi-bot`，服务账号为 `ubuntu`。先备份上一版程序、配置和完整状态目录。要得到一致的状态备份，先停止写入或使用文件系统的一致快照。

| 路径 | 含义 |
|---|---|
| `current` | 指向 `releases/` 内一个可回退的目录。必须已有两个可执行文件、版本文件、`.env`、`kovi.conf.toml`、`kovi.plugin.toml` 和 `bot.conf.toml` |
| `shared/runtime/jarvis` | 大脑状态、权重、发件箱、媒体和默认令牌。部署不删除该目录 |
| `shared/` | 大脑 `--config-dir`。根据实际配置准备 `bot.conf.toml` 或 `bot.conf.override.toml`，以及可选的 `kovi-bot.env` |
| `runtime/ready` | 桥接确认双向回环与 OneBot 在线后写入的版本标记 |
| `incoming/`、`releases/` | 私有上传包和解包目录，按发布尝试区分同一提交的多次部署 |

旧部署只有一个二进制时，先在维护窗口核实大脑的真实启动路径并准备可恢复的完整上一版，脚本会在缺少回滚程序时拒绝切换。旧版缺少 PAIR 或新探活字段时，即使已指回旧版也不能自动证明恢复，需人工核实。程序回滚不会回退已写入的状态，也不会撤销已经发送的消息。不能将未确认的发件箱直接恢复成待发送。

核对 [桥接单元](kovi-bot.service)、[大脑单元](../../deploy/yunxi-jarvis.service) 和 [sudoers](kovi-bot.sudoers)。两者必须共享同一有效大脑令牌。桥接使用 `current/.env`，大脑使用 `shared/kovi-bot.env`，显式令牌应一致。未显式指定时由大脑在状态目录生成令牌。探活固定访问 `127.0.0.1:6098`，大脑默认端口为 7098。服务器需要 Python 3、curl、flock、GNU coreutils 和 systemd。

## 经授权后执行

开发机的 `server-login` 仅保存目标和端口，或用 `--host` 与 `--port`。使用 SSH 公钥或 `--password-auth`。首次安装或同步服务文件需显式指定 `--install-service`，会请求服务器 sudo 密码并更新两个单元及成对重启权限。

```bash
./scripts/deploy-local.sh --require-clean
```

脚本按以下顺序完成切换。

1. 检查目标和权限，上传到本次独立路径，独占部署锁。
2. 在临时目录核对归档与双文件摘要、程序架构、版本、协议和 systemd 启动路径。从实际的 `current` 继承配置，改写桥接版本号。大脑的共享配置保持原样。
3. 原子切换软链接，按单元依赖顺序重启大脑和桥接。要求两个服务均 active、两个进程的 `/proc/<pid>/exe` 指向本次目录、标记匹配且 `/healthz` 报告 QQ 模式、相同版本与协议、有效鉴权、下行回环和平台在线。
4. 未就绪时指回上一目录并重启两个服务，复用相同标准检查回滚。回滚后本次发布仍失败。若回滚验证也失败，立即检查 `current`、两个单元日志及平台对账数据，不要反复重启或清空状态。

```bash
systemctl status yunxi-jarvis.service kovi-bot.service
journalctl -u yunxi-jarvis.service -u kovi-bot.service --since "15 min ago"
curl --noproxy '*' --silent --show-error http://127.0.0.1:6098/healthz
```

`/livez` 只说明监听有效。需要暂停 QQ 时停止 `kovi-bot.service`，上线前检查待投递提醒与未知回执。更多说明见 [项目首页](../../README.md)。
