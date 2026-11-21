# Production deployment bootstrap

生产发布统一使用 [`scripts/deploy-local.sh`](../../scripts/deploy-local.sh)：在开发机交叉编译，
直连服务器上传，再完成解包、原子切换、readiness 校验与失败回滚。

**禁止使用 GitHub Actions 发布到生产。** `Deploy production` 只保留手动触发后的禁用提示，
不会构建、上传或生成生产配置。旧实现会按模板整份重写配置，可能收窄现有好友与群白名单；
修改 GitHub Secrets 也不会应用到当前本地发布通道。

## 1. 创建专用应用账号

以下示例与仓库中的 systemd 单元均使用现有的 `ubuntu` 账号和 `/home/ubuntu/kovi-bot`。
本地发布脚本、systemd 单元和 sudo 规则必须保持这两个值一致。

```bash
sudo install -d -o ubuntu -g ubuntu -m 0750 /home/ubuntu/kovi-bot
sudo install -d -o ubuntu -g ubuntu -m 0700 \
  /home/ubuntu/kovi-bot/incoming /home/ubuntu/kovi-bot/releases /home/ubuntu/kovi-bot/runtime
```

开发机通过 SSH 公钥或 `--password-auth` 交互密码登录。登录目标保存在本机被忽略的
`server-login` 中，密码不需要写进 GitHub Secrets；账号应只拥有发布所需权限。

## 2. 准备服务权限

首次接入或服务文件漂移时，本地发布加 `--install-service`，交互输入服务器 sudo 密码，
安装并校验 [kovi-bot.service](kovi-bot.service) 和 [kovi-bot.sudoers](kovi-bot.sudoers)。
之后 `ubuntu` 可以按 sudo 规则无密码重启服务。普通发布只提示服务文件差异，不会自动同步；
脚本不会安装系统软件包。

本地发布依赖已有 release 中的配置。首次部署前需在服务器手工准备可供继承的 `.env`、
`bot.conf.toml`、`kovi.conf.toml` 和 `kovi.plugin.toml`；没有可继承的完整配置时脚本会拒绝发布。

## 3. PostgreSQL 连接配置

在服务器 release 的 `.env` 中配置完整的 `DATABASE_URL`，数据库名和账号按实际环境填写；
不要把 schema 名当作数据库名，密码中的特殊字符应进行 URL 百分号编码。例如：

```text
DATABASE_URL=postgresql://bot_user:encoded-password@127.0.0.1:5432/bot_database
```

本地发布继承既有 `.env`，不会根据 `POSTGRES_PASSWORD` 自动生成连接串。
PostgreSQL、Redis 和 NapCat 应仅监听回环地址或受控私网，生产环境通过防火墙限制相关端口。

## 4. 生产配置与密钥

- `bot.conf.toml`：仓库跟踪的是不含密钥的发布基准，键说明见
  [`bot.conf.example.toml`](../../bot.conf.example.toml)。配置时保留现有人格和提示词，
  不要用模板整份覆盖服务器配置。
- `kovi.conf.toml`：所有者 QQ 和 OneBot 连接参数；Token 必须与 NapCat 一致。
- `kovi.plugin.toml`：好友与群的访问白名单。修改时保留既有授权，空白名单会拒绝消息。
- `.env`：数据库、Redis 和模型 API 密钥等环境变量。模型配置的 `api_key_env` 必须指向
  对应密钥变量；生产模型 ID 应是服务端实际提供的值。
- `runtime/bot.conf.override.toml`：部署专属覆盖，不随 release 重写。服务器上的已有配置和
  环境变量由下一次本地发布继承，不从 Actions Secrets 或 Variables 重新生成。

运行中的授权群名单由管理员命令维护，保存在 PostgreSQL 的 `kovi_bot_authorized_groups` 表；
首次初始化从静态群列表迁移，之后以数据库内容为准。动态副管理员保存在
`kovi_bot_authorized_admins` 表，配置中的 `admins` 在首次初始化时迁移。

修改模型地址、Token 或白名单时，应备份并修改服务器当前配置或 runtime 覆盖，再按需重载或
重启服务；不要切回 Actions 发布。发布前核对配置 schema，移除已删除的键，避免后台保存因未知键拒收。

## Intrinsic 模型资产

Core 默认构建不包含本地 Intrinsic 权重后端。需要 MiniMind / SigLIP 时，编译命令须显式传入
`--features yunxi-core/local-inference`；仅安装权重不会启用该能力。

本地发布包不包含 Intrinsic 权重，发布流程也不会自动下载模型。启用本地推理后，如果服务器
没有预装完整 bundle，`model.intrinsic.asset_dir` 找不到 `manifest.toml` 时会按设计退回 deterministic fallback。

如果生产需要本地 Intrinsic 推理，应从固定 revision 的模型发行地址下载 text 或 full bundle，
校验其中 manifest 的文件大小和 SHA-256，再安装到稳定目录
`/home/ubuntu/kovi-bot/models/yunxi-intrinsic/minimind-3o`。不要把权重放进
`current` 或某个具体的 `releases/<sha>`，也不要直接从可变的 `main`、`latest` 或未经校验的
URL 复制。本地发布会在每个 release 下创建 `models` 到稳定目录的软链接，因此原子切换、
回滚和旧 release 清理都不会影响已安装的 bundle；升级模型后应重新校验 manifest 并重启服务。
只使用远程 OpenAI-compatible 模型时则无需下载本地 bundle。

本地手动安装可以在源码目录执行：

```bash
./scripts/download-model.sh --variant text
# 或：./scripts/download-model.sh --variant full
```

## 5. 本地快速发布

首次准备开发机连接（各一次）：

```bash
ssh-copy-id -p 22 ubuntu@<DEPLOY_HOST>      # 安装开发机公钥，之后免密
cat > server-login <<'EOF'                  # 仓库根目录，已被 .gitignore 忽略
DEPLOY_HOST=ubuntu@<DEPLOY_HOST>
DEPLOY_PORT=22
EOF
```

工具链需要 `cargo-zigbuild`、`zig` 与 `x86_64-unknown-linux-gnu` 目标（`rustup target add
x86_64-unknown-linux-gnu`）。脚本在上传前会校验 Linux x86-64 二进制的架构。

```bash
./scripts/deploy-local.sh                     # 编译 → 打包 → 上传 → 切换 → 等 readiness
./scripts/deploy-local.sh --dry-run           # 跳过上传与切换，仍有 SSH 预检
./scripts/deploy-local.sh --no-build          # 复用已有产物，最快
./scripts/deploy-local.sh --password-auth     # 不装公钥，改为输一次服务器密码（连接复用）
./scripts/deploy-local.sh --require-clean     # 工作区有未提交改动就拒绝发布
./scripts/deploy-local.sh --install-service   # 同步单元/sudo 规则（要交互输入 sudo 密码）
```

约定与边界：

- 发布包包含 `kovi-bot`、`REVISION` 和仅用于缺键提示的 `bot.conf.example.toml`；
  服务端提示检查后删除模板，不用它生成生产配置。
- `.env`、`bot.conf.toml`、`kovi.conf.toml` 和 `kovi.plugin.toml` 从上一版 release 继承，
  服务端只就地改写 `KOVI_DEPLOY_REVISION`，开发机不需要保存生产密钥。
- 工作区有未提交的已跟踪改动时 revision 记为 `<sha>-dirty.<时间戳>`，这些改动会进二进制；
  要严格对齐提交请先 commit 或加 `--require-clean`。
- 继承来的配置缺少模板新增键时只打印提示，不会自动补，也不会覆盖服务器上已有的值。
- systemd 单元或 sudo 规则与仓库不一致时只提示；加 `--install-service` 才会同步。

## 6. 发布与回滚

PR 和 `main` 推送运行 `CI`；生产发布仍需显式执行本地发布脚本。

每次本地发布创建 `releases/<revision>`，再原子切换 `current` 软链接。进程完成数据库初始化
和事件注册后会将当前 revision 写入 readiness 文件；发布只有同时看到 systemd active 和
匹配的 revision 才判定成功。失败时整体切回上一版 release，恢复其二进制、配置和环境变量。
上传临时包会清理，成功后最多保留最近五个 release（当前版与回滚目标不会被误删）。
