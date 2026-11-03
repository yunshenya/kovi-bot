#!/usr/bin/env bash
# 部署后 smoke（canary-lite）：等 15 秒，确认服务/readiness，并检查本次启动后的
# ERROR 级日志。失败由 supervisor 回滚。
#
# 用法（supervisor 调用）：kovi-self-smoke <unix_seconds_deploy_start>
set -euo pipefail
SERVICE="kovi-bot.service"
READY="/home/ubuntu/kovi-bot/runtime/ready"
since="${1:-$(date +%s)}"

sleep 15
systemctl is-active --quiet "$SERVICE"
[ -f "$READY" ] || { echo "readiness 文件不存在" >&2; exit 1; }

errors="$(journalctl -u "$SERVICE" --since "@$since" -p err --no-pager --output=cat 2>/dev/null \
  | grep -v '^[[:space:]]*$' | head -20 || true)"
if [ -n "$errors" ]; then
  echo "部署后出现 ERROR 级日志：" >&2
  printf '%s\n' "$errors" >&2
  exit 1
fi
echo "smoke ok (since=$since)"
