#!/usr/bin/env bash
# 安装每日自我维护 timer（root；只装一次）。B 方案：服务以 ubuntu 跑，工坊可自部署。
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
dry=0
[ "${1:-}" = "--dry-run" ] && dry=1
[ "$dry" -eq 1 ] && { echo "将安装 kovi-workshop-review.service/.timer（每日 04:30）"; exit 0; }

scp -q -P "$port" "$root/scripts/workshop/self-review.sh" "$host:/home/ubuntu/kovi-bot/workshop/self-review.sh"
ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" bash -s <<'REMOTE'
set -euo pipefail
chmod +x /home/ubuntu/kovi-bot/workshop/self-review.sh
sudo tee /etc/systemd/system/kovi-workshop-review.service >/dev/null <<'UNIT'
[Unit]
Description=Kovi workshop daily self-review
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
User=ubuntu
Group=ubuntu
Environment=HOME=/home/ubuntu
Environment=PATH=/home/ubuntu/.cargo/bin:/usr/local/bin:/usr/bin:/bin
WorkingDirectory=/home/ubuntu/kovi-bot
ExecStart=/home/ubuntu/kovi-bot/workshop/self-review.sh
TimeoutStartSec=5400
Nice=19
IOSchedulingClass=best-effort
IOSchedulingPriority=7
StandardOutput=journal
StandardError=journal
UNIT
sudo tee /etc/systemd/system/kovi-workshop-review.timer >/dev/null <<'UNIT'
[Unit]
Description=Daily kovi workshop self-review (04:30)

[Timer]
OnCalendar=*-*-* 04:30:00
Persistent=true
RandomizedDelaySec=300

[Install]
WantedBy=timers.target
UNIT
sudo systemctl daemon-reload
sudo systemd-analyze verify /etc/systemd/system/kovi-workshop-review.service >/dev/null
sudo systemctl enable --now kovi-workshop-review.timer
systemctl list-timers kovi-workshop-review.timer --no-pager
REMOTE
