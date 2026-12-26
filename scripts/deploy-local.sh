#!/usr/bin/env bash
#
# 本地快速发布：Mac 上交叉编译 → 直连服务器上传 → 复用服务端原子发布与回滚。
#
# 为什么需要它：GitHub Runner 在境外，把 12~15 MB 的 release 包 scp 到国内服务器要
# 跨境走一趟，慢且不稳定。现在 GitHub Actions 只跑 CI，发布走这条本地通道；真正的
# 切换、readiness 校验和失败回滚仍然是服务端那套逻辑，发布语义没有变。
#
# 发布包包含 kovi-bot 与 yunxi-agent、PAIR、REVISION 和仅用于提示缺键的配置模板：
#   - .env / kovi.conf.toml / kovi.plugin.toml / bot.conf.toml 由服务端从上一版
#     release 复制继承，本机不需要保存生产密钥；
#   - KOVI_DEPLOY_REVISION 在服务端就地改写，readiness 文件因此仍能校验新版本。
# 需要改配置时直接改服务器上的 current（**不要用 GitHub Actions**：那条路会按模板整份
# 重生成配置，包括访问名单；与本地发布通道的实际配置不一致）。
#
# 首次使用：
#   1) ssh-copy-id -p 22 ubuntu@<服务器>          # 装一次本机公钥，之后免密
#   2) 在仓库根目录写 server-login（已被 .gitignore 忽略）：
#        DEPLOY_HOST=ubuntu@<服务器>
#        DEPLOY_PORT=22
#   3) ./scripts/deploy-local.sh
#
# 常用参数见 --help。默认允许在工作区有未提交改动时发布，此时 revision 会带上
# -dirty.<时间戳> 后缀，方便快速迭代；要严格对齐提交请加 --require-clean。
set -euo pipefail

# shellcheck source=log-problem-pattern.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/log-problem-pattern.sh"

# 服务端布局与 systemd 单元、sudo 规则绑定，三者必须一致；不要在这里改动。
REMOTE_APP_DIR="/home/ubuntu/kovi-bot"
DEFAULT_TARGET="x86_64-unknown-linux-gnu"
DEFAULT_SSH_PORT="22"

step() { printf '\n==> %s\n' "$*"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '    [警告] %s\n' "$*" >&2; }
die() { printf '\n错误: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
用法: scripts/deploy-local.sh [选项]

选项:
  --host <user@host>   发布目标，默认取 server-login 或环境变量 DEPLOY_HOST
  --port <n>           SSH 端口，默认 22
  --target <triple>    交叉编译目标，默认 x86_64-unknown-linux-gnu
  --no-build           校验并复用最近一次本脚本构建的同版本双进程产物
  --require-clean      工作区有未提交改动时拒绝发布
  --install-service    同步 systemd 单元与 sudoers（需要交互输入服务器 sudo 密码）
  --password-auth      不用公钥，改为交互输入服务器密码（只需输一次，连接复用）
  --dry-run            只编译、打包、校验，保留本地包，不上传不切换
  --keep-archive       保留本地打包出的 tar.gz（同一 revision 只保留最新包）
  -h, --help           显示本帮助

发布流程:
  1. git rev-parse HEAD 作为 revision（脏工作区追加 -dirty.<时间戳>）
  2. cargo zigbuild -p kovi-bot -p yunxi-agent --release --locked --target <triple>
  3. 打包含二进制与 REVISION，scp 到 <app_dir>/incoming/
  4. 服务端解包、继承上一版配置、原子切换 current、重启并等待 readiness
  5. 未就绪则整体回滚到上一版 release，并保留最近 5 个 release
EOF
}

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
script_start="$(date +%s)"

# ---------------------------------------------------------------- 参数解析
config_file="$repo_root/server-login"
offline=0
for option in "$@"; do
  if [ "$option" = --dry-run ]; then offline=1; fi
done
if [ "$offline" = 0 ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
fi

host="${DEPLOY_HOST:-}"
port="${DEPLOY_PORT:-$DEFAULT_SSH_PORT}"
target="${KOVI_DEPLOY_TARGET:-$DEFAULT_TARGET}"
do_build=1
require_clean=0
dry_run=0
keep_archive=0
install_service_flag=0
password_auth=0

while [ $# -gt 0 ]; do
  case "$1" in
  --host)
    [ $# -ge 2 ] || die "--host 需要参数"
    host="$2"
    shift 2
    ;;
  --host=*)
    host="${1#*=}"
    shift
    ;;
  --port)
    [ $# -ge 2 ] || die "--port 需要参数"
    port="$2"
    shift 2
    ;;
  --port=*)
    port="${1#*=}"
    shift
    ;;
  --target)
    [ $# -ge 2 ] || die "--target 需要参数"
    target="$2"
    shift 2
    ;;
  --target=*)
    target="${1#*=}"
    shift
    ;;
  --no-build)
    do_build=0
    shift
    ;;
  --require-clean)
    require_clean=1
    shift
    ;;
  --dry-run)
    dry_run=1
    shift
    ;;
  --keep-archive)
    keep_archive=1
    shift
    ;;
  --install-service)
    install_service_flag=1
    shift
    ;;
  --password-auth)
    password_auth=1
    shift
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    usage >&2
    die "未知参数: $1"
    ;;
  esac
done

# ---------------------------------------------------------------- 预检
step "预检"

if [ "$dry_run" = 0 ]; then
[ -n "$host" ] || die "没有配置发布目标。请在仓库根目录创建 server-login（已被 .gitignore 忽略）：
    DEPLOY_HOST=ubuntu@<服务器>
    DEPLOY_PORT=22
  或者用 --host ubuntu@<服务器> 指定。"

case "$host" in
*@*) ;;
*) die "--host 需要 user@host 形式，当前是 $host" ;;
esac
host_name="${host##*@}"
host_user="${host%@*}"
case "$host_name" in
*[!A-Za-z0-9._-]*) die "服务器名含非法字符: $host_name" ;;
esac
case "$host_user" in
*[!A-Za-z0-9._-]*) die "登录用户含非法字符: $host_user" ;;
esac
case "$port" in
*[!0-9]* | "") die "端口必须是数字: $port" ;;
esac

  for tool in ssh scp; do command -v "$tool" >/dev/null || die "缺少命令 $tool"; done
  info "目标: $host_user@$host_name:$port  发布目录 $REMOTE_APP_DIR"
fi
case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu) ;;
  *) die "不支持的 Linux 目标 $target" ;;
esac
for tool in git cargo python3 install file; do
  command -v "$tool" >/dev/null 2>&1 || die "缺少命令 $tool"
done
if [ "$do_build" = 1 ]; then
  command -v cargo-zigbuild >/dev/null 2>&1 ||
    die "缺少 cargo-zigbuild，请先 cargo install cargo-zigbuild"
  command -v zig >/dev/null 2>&1 || die "缺少 zig，请先 brew install zig"
fi

if command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }
elif command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum "$1" | awk '{print $1}'; }
else
  die "缺少 shasum 或 sha256sum，无法校验发布包"
fi

info "交叉编译目标: $target"

# SSH 连接复用：一次握手贯穿后面所有 ssh/scp；配 --password-auth 时也就只问一次密码。
ctl_dir="$(mktemp -d "${TMPDIR:-/tmp}/kovi-ssh.XXXXXX")"
control_path="$ctl_dir/master"
work_dir=""

cleanup_all() {
  if [ "$dry_run" = 0 ] && [ -S "$control_path" ]; then
    ssh -O exit -o ControlPath="$control_path" -p "$port" "$host" >/dev/null 2>&1 || true
  fi
  rm -rf "$ctl_dir"
  [ -n "${work_dir:-}" ] && rm -rf "$work_dir"
  return 0
}
trap cleanup_all EXIT

ssh_opts=(-o ConnectTimeout=10 -o ServerAliveInterval=15 \
  -o StrictHostKeyChecking=accept-new \
  -o ControlMaster=auto -o ControlPath="$control_path" -o ControlPersist=60)
if [ "$password_auth" = 1 ]; then
  info "认证方式: 交互输入服务器密码（--password-auth，只问一次）"
else
  ssh_opts+=(-o BatchMode=yes)
fi

if [ "$dry_run" = 0 ]; then
ssh_ok=0
if [ "$password_auth" = 1 ]; then
  ssh "${ssh_opts[@]}" -p "$port" "$host" true && ssh_ok=1 || ssh_ok=0
else
  ssh "${ssh_opts[@]}" -p "$port" "$host" true 2>/dev/null && ssh_ok=1 || ssh_ok=0
fi
if [ "$ssh_ok" = 1 ]; then
  info "SSH 登录正常"
else
  die "无法登录 ${host}。两种办法：
    1) 装公钥（推荐，之后免密）: ssh-copy-id -p $port $host
    2) 每次输密码: $0 --password-auth"
fi
fi

if [ "$do_build" = 0 ]; then
  info "跳过编译（--no-build）"
fi

# ---------------------------------------------------------------- revision
step "确定发布版本"

head_sha="$(git rev-parse HEAD)"
case "$head_sha" in
*[!0-9a-f]* | "") die "git rev-parse HEAD 结果异常: $head_sha" ;;
esac
[ "${#head_sha}" -eq 40 ] || die "git rev-parse HEAD 不是完整 SHA: $head_sha"

pending="$(git status --porcelain)"
revision="$head_sha"
if [ -n "$pending" ]; then
  if [ "$require_clean" = 1 ]; then
    printf '%s\n' "$pending" >&2
    die "工作区有未提交改动，--require-clean 拒绝发布"
  fi
  # 新模块可能仍未跟踪。不要给带本地修改的产物标上干净的提交号。
  revision="$head_sha-dirty.$(date +%s)"
  warn "工作区有未提交改动，revision 记为 $revision"
else
  info "工作区干净，revision = $revision"
fi

# ---------------------------------------------------------------- 编译
step "交叉编译 release 二进制"

release_dir="${CARGO_TARGET_DIR:-target}/$target/release"
build_seconds=0
if [ "$do_build" = 1 ]; then
  build_start="$(date +%s)"
  cargo zigbuild --release --locked -p kovi-bot -p yunxi-agent --target "$target"
  build_seconds=$(( $(date +%s) - build_start ))
  info "编译耗时 ${build_seconds} 秒"
elif [ -n "$pending" ]; then
  die "无法证明脏工作区与复用产物一致，去掉 --no-build 后重新构建"
fi

protocol="$(sed -nE 's/^pub const DELIVERY_PROTOCOL[[:space:]]*:[[:space:]]*u16[[:space:]]*=[[:space:]]*([0-9]+);.*/\1/p' crates/yunxi-contracts/src/delivery.rs)"
[[ "$protocol" =~ ^[1-9][0-9]*$ ]] || die "无法确认投递协议版本"
state_dir="$REMOTE_APP_DIR/shared/runtime/jarvis"

for name in kovi-bot yunxi-agent; do
  binary="$release_dir/$name"
  [ -s "$binary" ] || die "缺少 $binary，请重新编译"
  file_desc="$(file -b "$binary")"
  case "$target:$file_desc" in
    x86_64-*:*"ELF 64-bit LSB"*x86-64*|aarch64-*:*"ELF 64-bit LSB"*"ARM aarch64"*) ;;
    *) die "$name 架构不符: $file_desc" ;;
  esac
  info "$name: $file_desc"
done

bridge_sha="$(sha256_of "$release_dir/kovi-bot")"
agent_sha="$(sha256_of "$release_dir/yunxi-agent")"
manifest="$(printf 'revision=%s\nprotocol=%s\nstate_dir=%s\nkovi-bot=%s\nyunxi-agent=%s\n' \
  "$revision" "$protocol" "$state_dir" "$bridge_sha" "$agent_sha")"
if [ "$do_build" = 1 ]; then
  printf '%s\n' "$manifest" >"$release_dir/PAIR.$$"
  mv -f "$release_dir/PAIR.$$" "$release_dir/PAIR"
elif [ ! -f "$release_dir/PAIR" ] || [ "$manifest" != "$(cat "$release_dir/PAIR")" ]; then
  die "双进程清单与版本、协议、状态目录或文件摘要不一致，请重新编译"
fi

# ---------------------------------------------------------------- 打包
step "打包 release"

mkdir -p "$repo_root/target"
work_dir="$(mktemp -d "$repo_root/target/.kovi-deploy.XXXXXXXXXXXX")"
# revision 标记源码，attempt 区分同一份源码的多次打包和发布。
attempt="${work_dir##*.}"
[[ "$attempt" =~ ^[a-zA-Z0-9]{12}$ ]] || die "发布尝试编号无效"
staging_dir="$work_dir/release"
archive="$work_dir/kovi-release-$revision.tar.gz"

install -d -m 700 "$staging_dir"
for name in kovi-bot yunxi-agent; do
  install -m 0755 "$release_dir/$name" "$staging_dir/$name"
done
test "$(sha256_of "$staging_dir/kovi-bot")" = "$bridge_sha" || die "打包时桥接产物变更"
test "$(sha256_of "$staging_dir/yunxi-agent")" = "$agent_sha" || die "打包时大脑产物变更"
printf '%s\n' "$manifest" >"$staging_dir/PAIR"
printf '%s\n' "$revision" >"$staging_dir/REVISION"
# 模板只是给服务端做“继承来的配置缺不缺新键”的提示用，解包后即删除（仓库公开文件，不含密钥）。
install -m 0644 bot.conf.example.toml "$staging_dir/bot.conf.example.toml"
# 只从白名单文件读取内容。重新构造 USTAR 头，避免携带本机属主、时间和 macOS 扩展属性。
python3 -I - "$staging_dir" "$archive" <<'PY_ARCHIVE'
import gzip
import os
from pathlib import Path
import sys
import tarfile

staging = Path(sys.argv[1])
programs = ("kovi-bot", "yunxi-agent")
with open(sys.argv[2], "xb") as output, gzip.GzipFile(
    fileobj=output, filename="", mode="wb", compresslevel=6, mtime=0
) as compressed, tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as package:
    for name in (*programs, "PAIR", "REVISION", "bot.conf.example.toml"):
        with (staging / name).open("rb") as source:
            entry = tarfile.TarInfo("./" + name)
            entry.size = os.fstat(source.fileno()).st_size
            entry.mode = 0o755 if name in programs else 0o644
            package.addfile(entry, source)
PY_ARCHIVE
rm -rf "$staging_dir"

archive_bytes="$(wc -c <"$archive" | tr -d ' ')"
archive_mb="$(awk -v b="$archive_bytes" 'BEGIN { printf "%.1f", b / 1048576 }')"
archive_sha="$(sha256_of "$archive")"
info "包大小 $archive_mb MiB  sha256 $archive_sha"

if [ "$dry_run" = 1 ] || [ "$keep_archive" = 1 ]; then
  # 上传始终使用本次私有路径。保留包用原有文件名，原子替换不影响并发上传。
  kept_archive="$repo_root/target/${archive##*/}"
  ln "$archive" "$work_dir/keep"
  mv -f "$work_dir/keep" "$kept_archive"
  info "本地包保留在 $kept_archive"
fi

if [ "$dry_run" = 1 ]; then
  step "dry-run 结束"
  info "已跳过上传与切换"
  exit 0
fi

# ---------------------------------------------------------------- 可选：同步服务文件
if [ "$install_service_flag" = 1 ]; then
  step "同步 systemd 单元与 sudo 规则（需要 sudo 密码）"
  remote_tmp="$(ssh -n "${ssh_opts[@]}" -p "$port" "$host" 'mktemp -d /tmp/kovi-bot-deploy.XXXXXXXXXXXX')"
  [[ "$remote_tmp" =~ ^/tmp/kovi-bot-deploy\.[a-zA-Z0-9]{12}$ ]] || die "远端临时目录异常"
  scp "${ssh_opts[@]}" -P "$port" \
    .github/deploy/kovi-bot.service deploy/yunxi-jarvis.service .github/deploy/kovi-bot.sudoers \
    "$host:$remote_tmp/"
  # 将安装脚本作为单个命令参数传递。ssh -t 的标准输入必须留给交互式 sudo。
  install_command="$(cat <<'INSTALL_UNITS'
set -euo pipefail
src="$1"
visudo -cf "$src/kovi-bot.sudoers"
install -o root -g root -m 0644 "$src/kovi-bot.service" /etc/systemd/system/kovi-bot.service
install -o root -g root -m 0644 "$src/yunxi-jarvis.service" /etc/systemd/system/yunxi-jarvis.service
install -o root -g root -m 0440 "$src/kovi-bot.sudoers" /etc/sudoers.d/kovi-bot-deploy
visudo -cf /etc/sudoers.d/kovi-bot-deploy
systemctl daemon-reload
systemctl enable yunxi-jarvis.service kovi-bot.service
INSTALL_UNITS
)"
  [[ "$install_command" != *"'"* ]] || die "安装脚本含不可直接引用的单引号"
  ssh -t "${ssh_opts[@]}" -p "$port" "$host" \
    "sudo bash -c '$install_command' install-units '$remote_tmp'"
  ssh -n "${ssh_opts[@]}" -p "$port" "$host" \
    "cd '$remote_tmp' && rm -f kovi-bot.service yunxi-jarvis.service kovi-bot.sudoers && rmdir '$remote_tmp'"
else
  # 单元文件漂移只提示，不擅自改；需要时用 --install-service。文件是 0644，普通用户可读。
  remote_unit="$(ssh "${ssh_opts[@]}" -p "$port" "$host" \
    'cat /etc/systemd/system/kovi-bot.service 2>/dev/null || true')"
  if [ -n "$remote_unit" ] && [ "$remote_unit" != "$(cat .github/deploy/kovi-bot.service)" ]; then
    warn "线上 systemd 单元与仓库内 .github/deploy/kovi-bot.service 不一致，需要时运行 --install-service"
  fi
  remote_agent="$(ssh "${ssh_opts[@]}" -p "$port" "$host" \
    'cat /etc/systemd/system/yunxi-jarvis.service 2>/dev/null || true')"
  if [ "$remote_agent" != "$(cat deploy/yunxi-jarvis.service)" ]; then
    warn "请确认大脑 systemd 单元的状态目录与仓库一致，需要时运行 --install-service"
  fi
fi

# ---------------------------------------------------------------- 上传
step "上传到服务器"

ssh "${ssh_opts[@]}" -p "$port" "$host" bash -s -- "$REMOTE_APP_DIR" "$host_user" <<'REMOTE'
set -euo pipefail
app_dir="$1"
deploy_user="$2"
test "$app_dir" = "/home/ubuntu/kovi-bot"
test "$(id -un)" = "$deploy_user"
install -d -m 0700 "$app_dir/incoming"
install -d -m 0700 "$app_dir/runtime" "$app_dir/shared/runtime/jarvis"
install -d -m 0750 "$app_dir/releases"
# 清理一天前的失败残留，成功路径会在激活后删掉本次包。
find "$app_dir/incoming" -mindepth 1 -maxdepth 1 -type f -name '*.tar.gz' -mtime +1 -delete
echo "[deploy] 当前 release: $(readlink -f "$app_dir/current" 2>/dev/null || echo 无)"
# 切换前先确认 sudo 免密 restart 还在（规则由 .github/deploy/kovi-bot.sudoers 安装）。
command -v python3 >/dev/null
command -v curl >/dev/null
sudo -n -l /usr/bin/systemctl restart yunxi-jarvis.service kovi-bot.service >/dev/null || {
  echo "缺少双服务重启权限，请先同步服务与 sudoers" >&2
  exit 1
}
REMOTE

upload_start="$(date +%s)"
scp "${ssh_opts[@]}" -P "$port" "$archive" \
  "$host:$REMOTE_APP_DIR/incoming/$revision.$attempt.tar.gz"
upload_seconds=$(( $(date +%s) - upload_start ))
[ "$upload_seconds" -gt 0 ] || upload_seconds=1
info "上传耗时 ${upload_seconds} 秒（$(awk -v b="$archive_bytes" -v s="$upload_seconds" \
  'BEGIN { printf "%.2f", b / 1048576 / s }') MiB/s）"

# ---------------------------------------------------------------- 激活
step "服务端原子切换并等待 readiness"

ssh "${ssh_opts[@]}" -p "$port" "$host" bash -s -- \
  "$REMOTE_APP_DIR" "$revision" "$host_user" "$attempt" "$archive_sha" <<'REMOTE'
set -euo pipefail
app_dir="$1"
revision="$2"
deploy_user="$3"
attempt="$4"
archive_sha="$5"
[[ "$attempt" =~ ^[a-zA-Z0-9]{12}$ ]]
[[ "$archive_sha" =~ ^[0-9a-f]{64}$ ]]
test "$app_dir" = "/home/ubuntu/kovi-bot"
case "$revision" in
  [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]*)
    # 前 8 位必须是十六进制（防呆），其余只允许小写字母、数字、点、连字符：
    # 本地脚本在脏工作区会拼出 `<sha>-dirty.<时间戳>`，只收 [0-9a-f.-] 会把
    # "dirty" 里的 r/t/y/i 判成非法，脏发布这条路径直接走不通（真发生过）。
    case "$revision" in
      *[!0-9a-z.-]*) echo "非法 revision: $revision" >&2; exit 1 ;;
    esac
    ;;
  *) echo "非法 revision: $revision" >&2; exit 1 ;;
esac
test "$(id -un)" = "$deploy_user"

archive="$app_dir/incoming/$revision.$attempt.tar.gz"
releases_dir="$app_dir/releases"
release="$releases_dir/$revision.$attempt"
staging="$release.tmp"
ready_file="$app_dir/runtime/ready"
# 只清理本次新建的暂存目录。已有的 release 即使源码相同也可能是回滚目标。
mkdir -m 0750 "$staging"
cleanup_upload() {
  rm -f -- "$archive"
  if test -d "$staging"; then
    find "$staging" -depth -delete
  fi
}
trap cleanup_upload EXIT

# 在读取 current 前串行化切换，直到就绪或回滚完成。
exec 9>"$app_dir/runtime/deploy.lock"
flock -n 9 || { echo "另一轮发布正在切换，请稍后重试" >&2; exit 1; }
test ! -e "$release" && test ! -L "$release" || { echo "发布尝试编号冲突" >&2; exit 1; }
previous=""
if test -L "$app_dir/current"; then
  previous="$(readlink -f "$app_dir/current")"
  case "$previous" in
    "$releases_dir"/*) ;;
    *) previous="" ;;
  esac
fi

make_service_read_only() {
  target="$1"
  case "$target" in
    "$releases_dir"/*) ;;
    *) echo "拒绝改动 releases 之外的权限: $target" >&2; exit 1 ;;
  esac
  find "$target" -type d -exec chmod 0750 {} +
  find "$target" -type f -exec chmod 0640 {} +
  chmod 0600 "$target/.env"
  chmod 0550 "$target/kovi-bot" "$target/yunxi-agent"
  test -z "$(find "$target" ! -type l \( -perm -0020 -o -perm -0002 \) -print -quit)"
}

ensure_model_link() {
  target="$1"
  case "$target" in
    "$releases_dir"/*) ;;
    *) echo "拒绝改动 releases 之外的路径: $target" >&2; exit 1 ;;
  esac
  model_path="$target/models"
  if test -L "$model_path"; then
    test "$(readlink "$model_path")" = "$app_dir/models" || {
      echo "release 里的 models 链接指向异常: $target" >&2
      exit 1
    }
  elif test -e "$model_path"; then
    echo "拒绝覆盖已存在的 models 目录: $target" >&2
    exit 1
  else
    ln -s "$app_dir/models" "$model_path"
  fi
}

prepare_release() {
  test -f "$archive" || { echo "缺少上传包: $archive" >&2; exit 1; }
  printf '%s  %s\n' "$archive_sha" "$archive" | sha256sum --check -
  tar --no-same-owner -xzf "$archive" -C "$staging"
  test "$(cat "$staging/REVISION")" = "$revision"
  protocol="$(sed -nE 's/^protocol=([1-9][0-9]*)$/\1/p' "$staging/PAIR")"
  [[ "$protocol" =~ ^[1-9][0-9]*$ ]]
  state_dir="$app_dir/shared/runtime/jarvis"
  test -d "$state_dir"
  host_arch="$(uname -m)"
  for name in kovi-bot yunxi-agent; do
    test -x "$staging/$name" && test ! -L "$staging/$name" || exit 1
    binary_format="$(file -b "$staging/$name")"
    case "$host_arch:$binary_format" in
      x86_64:*"ELF 64-bit LSB"*x86-64*|aarch64:*"ELF 64-bit LSB"*"ARM aarch64"*|arm64:*"ELF 64-bit LSB"*"ARM aarch64"*) ;;
      *) echo "二进制架构与主机不符: $name host=$host_arch binary=$binary_format" >&2; exit 1 ;;
    esac
  done
  bridge_sha="$(sha256sum "$staging/kovi-bot" | cut -d' ' -f1)"
  agent_sha="$(sha256sum "$staging/yunxi-agent" | cut -d' ' -f1)"
  expected="$(printf 'revision=%s\nprotocol=%s\nstate_dir=%s\nkovi-bot=%s\nyunxi-agent=%s\n' \
    "$revision" "$protocol" "$state_dir" "$bridge_sha" "$agent_sha")"
  test "$(cat "$staging/PAIR")" = "$expected" || { echo "双进程清单校验失败" >&2; exit 1; }
  # 只能从实际的 current 继承。不要将某次失败的残留版本当成回退目标。
  inherit_from="$previous"
  test -n "$previous" && test -x "$previous/kovi-bot" && test -x "$previous/yunxi-agent" &&
    test -s "$previous/REVISION" || { echo "缺少可回滚的上一对程序，未切换" >&2; exit 1; }
  for unit in kovi-bot.service yunxi-jarvis.service; do
    cmd="$(systemctl show -p ExecStart --value "$unit")"
    if test "$unit" = yunxi-jarvis.service; then
      [[ "$cmd" == *"$app_dir/current/yunxi-agent jarvis "* && "$cmd " == *"--state-dir $state_dir "* ]] ||
        { echo "大脑单元不匹配或状态目录错误" >&2; exit 1; }
    else
      [[ "$cmd " == *"$app_dir/current/kovi-bot "* ]] || { echo "桥接单元不匹配" >&2; exit 1; }
    fi
  done
  for name in .env kovi.conf.toml kovi.plugin.toml bot.conf.toml; do
    test -s "$inherit_from/$name" || { echo "上一版 release 缺少 $name" >&2; exit 1; }
    cp -p -- "$inherit_from/$name" "$staging/$name"
  done
  chmod 0600 "$staging/.env"
  chmod 0640 "$staging"/*.toml
  if grep -q '^KOVI_DEPLOY_REVISION=' "$staging/.env"; then
    sed -i "s|^KOVI_DEPLOY_REVISION=.*$|KOVI_DEPLOY_REVISION=$revision|" "$staging/.env"
  else
    printf 'KOVI_DEPLOY_REVISION=%s\n' "$revision" >>"$staging/.env"
  fi
  grep -Fqx "KOVI_DEPLOY_REVISION=$revision" "$staging/.env" || {
    echo "无法把 KOVI_DEPLOY_REVISION 改写为 $revision" >&2
    exit 1
  }

  # 继承来的配置可能缺少这次代码新加的键：只提示，不擅自覆盖。
  if test -s "$staging/bot.conf.example.toml"; then
    example_keys="$(mktemp)"
    config_keys="$(mktemp)"
    # 排序必须与 `comm` 用**同一套字节序**：`comm` 按 C 序比较，而 `sort` 默认跟随
    # LANG（en_US.UTF-8 下 `_` 的权重与字节序不同，于是 `allow_non_loopback` 与
    # `allowed_callers` 这类键在两边的先后正好相反）。不一致时 comm 以 1 退出，
    # 而这整块只是"提示"——在 set -e + pipefail 下却会把整次发布挡死
    # （2026-12-03 就是这么发的：解包完成、comm 一响、发布中止）。
    { grep -oE '^[a-z_][a-z0-9_]*[[:space:]]*=' "$staging/bot.conf.example.toml" || true; } |
      tr -d ' =' | LC_ALL=C sort -u >"$example_keys"
    { grep -oE '^[a-z_][a-z0-9_]*[[:space:]]*=' "$staging/bot.conf.toml" || true; } |
      tr -d ' =' | LC_ALL=C sort -u >"$config_keys"
    missing_keys="$(LC_ALL=C comm -23 "$example_keys" "$config_keys" | tr '\n' ' ' || true)"
    rm -f -- "$example_keys" "$config_keys" "$staging/bot.conf.example.toml"
    if test -n "$missing_keys"; then
      echo "[deploy] 提示: 继承的配置缺少模板里的键（最多列 12 个）: $(echo "$missing_keys" | cut -d' ' -f1-12)" >&2
      echo "[deploy] 这些键不会被本地发布带上去；需要时直接改服务器上的 current（Actions 发布已禁用）。" >&2
    fi
  fi

  make_service_read_only "$staging"
  mv -T "$staging" "$release"
  echo "[deploy] 解包完成，配置继承自 $(basename "$inherit_from")"
}

prepare_release
ensure_model_link "$release"
if test -n "$previous" && test -d "$previous"; then
  ensure_model_link "$previous"
fi
make_service_read_only "$release"
test -x "$release/yunxi-agent"
test -x "$release/kovi-bot"
test "$(cat "$release/REVISION")" = "$revision"
test -s "$release/.env"
test -s "$release/kovi.conf.toml"
test -s "$release/kovi.plugin.toml"
test -L "$release/models"
test "$(readlink "$release/models")" = "$app_dir/models"

switch_pair() {
  local next="$1"
  rm -f -- "$app_dir/current.next" "$ready_file" || return 1
  ln -s "$next" "$app_dir/current.next" || return 1
  mv -Tf "$app_dir/current.next" "$app_dir/current"
}

check_pair() {
  local target="$1" wanted="$2" version="$3"
  systemctl is-active --quiet kovi-bot.service && systemctl is-active --quiet yunxi-jarvis.service || return 1
  test -f "$ready_file" && grep -Fqx "$wanted" "$ready_file" || return 1
  # 同一提交可有多次发布。通过 PID 对应的可执行文件再确认两边均已切换。
  local unit pid name
  for unit in kovi-bot.service yunxi-jarvis.service; do
    pid="$(systemctl show -p MainPID --value "$unit")" || return 1
    [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
    name=kovi-bot
    if test "$unit" = yunxi-jarvis.service; then name=yunxi-agent; fi
    test "$(readlink -f "/proc/$pid/exe")" = "$target/$name" || return 1
  done
  curl --noproxy '*' --silent --show-error --fail --max-time 2 http://127.0.0.1:6098/healthz |
    python3 -c '
import json, sys
report = json.load(sys.stdin)
ok = (report.get("revision") == sys.argv[1] and report.get("mode") == "qq"
      and str(report.get("protocol")) == sys.argv[2]
      and all(report.get(k) is True for k in ("ok", "listening", "authenticated_sse",
                                              "compatible", "downlink", "onebot_online")))
sys.exit(0 if ok else 1)
' "$wanted" "$version"
}

restart_pair() {
  local target="$1" wanted version
  wanted="$(cat "$target/REVISION")" || return 1
  sudo -n /usr/bin/systemctl restart yunxi-jarvis.service kovi-bot.service || return 1
  # 旧单元没有新协议清单时也重启，但不能宣称回退验证通过。
  version="$(sed -nE 's/^protocol=([1-9][0-9]*)$/\1/p' "$target/PAIR")" || return 1
  [[ "$version" =~ ^[1-9][0-9]*$ ]] || return 1
  for _ in $(seq 1 90); do
    if check_pair "$target" "$wanted" "$version"; then return 0; fi
    sleep 1
  done
  return 1
}

rollback() {
  trap - HUP INT TERM
  if switch_pair "$previous" && restart_pair "$previous"; then
    echo "[deploy] 新版本未就绪，已回滚并验证双服务 $(basename "$previous")" >&2
  else
    echo "[deploy] 回滚未通过就绪验证，请人工检查两个服务及 current" >&2
  fi
  exit 1
}

trap rollback HUP INT TERM
switch_pair "$release"
restart_pair "$release" || rollback
trap - HUP INT TERM

mapfile -t old_releases < <(
  find "$releases_dir" -mindepth 1 -maxdepth 1 -type d \
    ! -name '*.tmp' -printf '%T@ %p\n' | sort -nr | tail -n +6 | cut -d' ' -f2-
)
for candidate in "${old_releases[@]}"; do
  case "$candidate" in
    "$releases_dir"/*)
      if test "$candidate" != "$release" && test "$candidate" != "$previous"; then
        find "$candidate" -depth -delete
      fi
      ;;
  esac
done
echo "[deploy] $revision 已切换并写入 readiness"
REMOTE

# ---------------------------------------------------------------- 结果
step "发布完成"

ssh "${ssh_opts[@]}" -p "$port" "$host" \
  "systemctl --no-pager --full -n 0 status kovi-bot.service yunxi-jarvis.service; \
   printf '\n[diag] 本次启动以来的 WARN/ERROR 条数: '; \
   journalctl -u kovi-bot.service --since \"\$(systemctl show -p ActiveEnterTimestamp --value kovi-bot.service)\" --no-pager -o cat 2>/dev/null \
     | grep -ciE '${LOG_PROBLEM_GREP}' || true" || true

info "revision: $revision"
info "总耗时 $(( $(date +%s) - script_start )) 秒（编译 $(( ${build_seconds:-0} )) 秒 + 上传 ${upload_seconds} 秒，其余是服务端切换与 readiness）"
info "回滚目标: $REMOTE_APP_DIR/releases/ 里的上一个 release（或把 current 指回去后同时重启大脑和桥接）"
