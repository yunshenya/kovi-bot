#!/usr/bin/env bash
# 一次性安装 root-owned 自部署 supervisor（A 方案的安全带）。
#
# 由 owner 在自己的机器上执行；通过 server-login 的 DEPLOY_HOST 走 SSH。
# 安装内容：
#   /usr/local/sbin/kovi-self-deploy        root:root 0755
#   /etc/sudoers.d/kovi-self-deploy         ubuntu 仅可执行上面这一条（含参数）
#   /home/ubuntu/kovi-bot/incoming/         ubuntu:ubuntu 0700
#   /var/log/kovi-self-deploy.log           root:root 0600
#
# 用法：
#   scripts/install-self-deploy-supervisor.sh --dry-run
#   scripts/install-self-deploy-supervisor.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config_file="$root/server-login"
if [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
fi
host="${DEPLOY_HOST:-}"
port="${DEPLOY_PORT:-22}"
[ -n "$host" ] || { echo "没有 DEPLOY_HOST（server-login 或环境变量）" >&2; exit 1; }

dry_run=0
for arg in "$@"; do
  case "$arg" in
  --dry-run) dry_run=1 ;;
  -h | --help) sed -n '2,22p' "$0"; exit 0 ;;
  *) echo "未知参数: $arg" >&2; exit 2 ;;
  esac
done

supervisor="$root/scripts/kovi-self-deploy.sh"
smoke="$root/scripts/kovi-self-smoke.sh"
[ -f "$supervisor" ] || { echo "缺少 $supervisor" >&2; exit 1; }
[ -f "$smoke" ] || { echo "缺少 $smoke" >&2; exit 1; }
bash -n "$supervisor"
bash -n "$smoke"

if [ "$dry_run" -eq 1 ]; then
  echo "将安装 $supervisor -> /usr/local/sbin/kovi-self-deploy"
  echo "将写入 /etc/sudoers.d/kovi-self-deploy（ubuntu NOPASSWD）"
  echo "将创建 /home/ubuntu/kovi-bot/incoming 与 /var/log/kovi-self-deploy.log"
  exit 0
fi

remote_tmp="/tmp/kovi-self-deploy.$$"
remote_smoke="/tmp/kovi-self-smoke.$$"
scp -q -P "$port" "$supervisor" "$host:$remote_tmp"
scp -q -P "$port" "$smoke" "$host:$remote_smoke"

ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" \
  bash -s -- "$remote_tmp" "$remote_smoke" <<'REMOTE'
set -euo pipefail
tmp="$1"
smoke_tmp="$2"
trap 'rm -f "$tmp" "$smoke_tmp"' EXIT

sudo install -o root -g root -m 0755 "$tmp" /usr/local/sbin/kovi-self-deploy
sudo install -o root -g root -m 0755 "$smoke_tmp" /usr/local/sbin/kovi-self-smoke

sudo install -d -o ubuntu -g ubuntu -m 0700 /home/ubuntu/kovi-bot/incoming
if [ ! -e /var/log/kovi-self-deploy.log ]; then
  sudo install -o root -g root -m 0600 /dev/null /var/log/kovi-self-deploy.log
else
  sudo chown root:root /var/log/kovi-self-deploy.log
  sudo chmod 0600 /var/log/kovi-self-deploy.log
fi

tmp_sudoers="$(mktemp)"
cat >"$tmp_sudoers" <<'SUDOERS'
# kovi 自部署：ubuntu 只能执行这一条 supervisor；参数由脚本校验。
ubuntu ALL=(root) NOPASSWD: /usr/local/sbin/kovi-self-deploy *
SUDOERS
sudo install -o root -g root -m 0440 "$tmp_sudoers" /etc/sudoers.d/kovi-self-deploy
rm -f "$tmp_sudoers"
sudo visudo -cf /etc/sudoers.d/kovi-self-deploy >/dev/null

echo "[install] supervisor: $(sudo /usr/local/sbin/kovi-self-deploy --status | head -1)"
echo "[install] sudoers check:"
sudo -u ubuntu sudo -n /usr/local/sbin/kovi-self-deploy --status | head -3
REMOTE
