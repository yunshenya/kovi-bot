#!/usr/bin/env bash
# 安装沙箱外的 workshopd（chat 编码后端；不是 timer/queue）。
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
  echo "将安装 kovi-workshopd.service（ubuntu，Unix socket）"
  exit 0
fi
scp -q -P "$port" "$root/workshop/workshopd.py" "$root/workshop/agent.py" "$host:/home/ubuntu/kovi-bot/workshop/"
ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" bash -s <<'REMOTE'
set -euo pipefail
chmod +x /home/ubuntu/kovi-bot/workshop/workshopd.py
install -d -o ubuntu -g ubuntu -m 0700 /home/ubuntu/kovi-bot/workshop/chat-jobs
sudo rm -f /home/ubuntu/kovi-bot/runtime/workshop.sock
sudo tee /etc/systemd/system/kovi-workshopd.service >/dev/null <<'UNIT'
[Unit]
Description=Kovi workshop coding backend (sandbox-external)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ubuntu
Group=ubuntu
Environment=HOME=/home/ubuntu
Environment=PATH=/home/ubuntu/.cargo/bin:/usr/local/bin:/usr/bin:/bin
WorkingDirectory=/home/ubuntu/kovi-bot
ExecStart=/usr/bin/python3 /home/ubuntu/kovi-bot/workshop/workshopd.py
Restart=always
RestartSec=3
Nice=10
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemd-analyze verify /etc/systemd/system/kovi-workshopd.service >/dev/null
sudo systemctl enable kovi-workshopd.service
sudo systemctl restart kovi-workshopd.service
sleep 1
systemctl is-active kovi-workshopd.service
ls -l /home/ubuntu/kovi-bot/runtime/workshop.sock
REMOTE
