#!/bin/bash
# 固定 :99 跑 Xvfb：xvfb-run -a 每次会挑不同的 display，x11vnc 没办法稳定接上。
# 有头是硬要求——抖音对无头浏览器直接返回「验证码中间页」。
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
export DISPLAY="${DOUYIN_SPARK_DISPLAY:-:99}"
if ! pgrep -f "^/usr/bin/Xvfb ${DISPLAY}" >/dev/null; then
  /usr/bin/Xvfb "$DISPLAY" -screen 0 1280x900x24 -nolisten tcp &
  sleep 1
fi
exec "$SCRIPT_DIR/.venv/bin/python" "$SCRIPT_DIR/agent.py" serve
