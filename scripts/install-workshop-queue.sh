#!/usr/bin/env bash
# 安装工坊队列 worker（systemd，ubuntu 用户，串行跑 queue/*.json）。
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config_file="$root/server-login"
if [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
fi
host="${DEPLOY_HOST:-}"
port="${DEPLOY_PORT:-22}"
[ -n "$host" ] || { echo "没有 DEPLOY_HOST" >&2; exit 1; }
if [ "${1:-}" = "--dry-run" ]; then
  echo "将安装 kovi-workshop-queue.service（ubuntu，串行 worker）"
  exit 0
fi

scp -q -P "$port" "$root/scripts/workshop/queue-worker.sh" \
  "$host:/home/ubuntu/kovi-bot/workshop/queue-worker.sh"
ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" bash -s <<'REMOTE'
set -euo pipefail
install -d -o ubuntu -g ubuntu -m 0700 \
  /home/ubuntu/kovi-bot/workshop/queue \
  /home/ubuntu/kovi-bot/workshop/running \
  /home/ubuntu/kovi-bot/workshop/done \
  /home/ubuntu/kovi-bot/workshop/failed
chmod +x /home/ubuntu/kovi-bot/workshop/queue-worker.sh
/usr/bin/sudo tee /etc/systemd/system/kovi-workshop-queue.service >/dev/null <<'UNIT'
[Unit]
Description=Kovi workshop queue worker
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ubuntu
Group=ubuntu
Environment=HOME=/home/ubuntu
Environment=PATH=/home/ubuntu/.cargo/bin:/usr/local/bin:/usr/bin:/bin
WorkingDirectory=/home/ubuntu/kovi-bot
ExecStart=/home/ubuntu/kovi-bot/workshop/queue-worker.sh
Restart=always
RestartSec=5
Nice=19
IOSchedulingClass=best-effort
IOSchedulingPriority=7
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemd-analyze verify /etc/systemd/system/kovi-workshop-queue.service >/dev/null
sudo systemctl enable --now kovi-workshop-queue.service
systemctl is-active kovi-workshop-queue.service
REMOTE
