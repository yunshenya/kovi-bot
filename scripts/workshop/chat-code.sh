#!/usr/bin/env bash
# 主人私聊触发的编码会话：在后台跑 workshop/agent.py；deploy 模式再跑门禁+自部署。
# 参数：<workspace> <plan|apply|deploy> <instruction-file> <job-dir>
set -uo pipefail
ROOT="$1"
MODE="$2"
INSTRUCTION_FILE="$3"
JOB_DIR="$4"

mkdir -p "$JOB_DIR"
trap 'rc=$?; printf "%s\n" "$rc" > "$JOB_DIR/exit"; exit "$rc"' EXIT

case "$MODE" in
plan | apply | deploy) ;;
*) echo "未知 mode: $MODE" >&2; exit 2 ;;
esac
[ -d "$ROOT" ] || { echo "工作区不存在: $ROOT" >&2; exit 2; }
if [ "$MODE" = "deploy" ] && [ ! -d "$ROOT/.git" ]; then
  echo "deploy 需要 git 仓库: $ROOT" >&2
  exit 2
fi
[ -f "$INSTRUCTION_FILE" ] || { echo "缺少 instruction: $INSTRUCTION_FILE" >&2; exit 2; }

ENV_FILE="/home/ubuntu/kovi-bot/current/.env"
KEY="$(grep -h -m1 '^BOT_API_TOKEN=' "$ENV_FILE" | cut -d= -f2- | tr -d '"')"
[ -n "$KEY" ] || { echo "current/.env 缺少 BOT_API_TOKEN" >&2; exit 1; }

case "$MODE" in
plan)
  PREFIX="只读分析：读相关代码和日志，给出具体问题、证据和候选修改；不要写文件、不要提交。"
  MAX_ROUNDS=10
  MAX_SECONDS=600
  ;;
apply)
  PREFIX="直接实施：按下面的目标做最小修改，先补/改能复现的测试，跑针对 crate 的测试；改完调用 finish 汇总。不要部署。"
  MAX_ROUNDS=28
  MAX_SECONDS=1800
  ;;
deploy)
  PREFIX="直接实施：按下面的目标做最小修改，先补/改测试，跑针对 crate 的测试；外层会再跑全量门禁并自部署。改完调用 finish 汇总。"
  MAX_ROUNDS=32
  MAX_SECONDS=2400
  ;;
esac
TASK="$PREFIX

$([ -s "$INSTRUCTION_FILE" ] && cat "$INSTRUCTION_FILE")"

export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
export HOME="/home/ubuntu"
export CARGO_HOME="$HOME/.cargo"
export RUSTUP_HOME="$HOME/.rustup"
export RUSTUP_TOOLCHAIN=1.97.1
export CARGO_BUILD_JOBS=2
if [ "$(realpath "$ROOT")" = "/home/ubuntu/kovi-bot/workshop/chat/self" ]; then
  export CARGO_TARGET_DIR="/home/ubuntu/kovi-bot/workshop/target"
else
  unset CARGO_TARGET_DIR
fi
export WORKSHOP_WORKSPACE="$ROOT"
export WORKSHOP_API_KEY="$KEY"
export WORKSHOP_MODEL="${WORKSHOP_MODEL:-deepseek-v4-flash}"
export WORKSHOP_MAX_ROUNDS="$MAX_ROUNDS"
export WORKSHOP_MAX_SECONDS="$MAX_SECONDS"
export WORKSHOP_TASK="$TASK"

echo "[chat] workspace=$ROOT mode=$MODE rounds=$MAX_ROUNDS"
python3 /home/ubuntu/kovi-bot/workshop/agent.py
rc=$?
if [ "$rc" -ne 0 ]; then
  echo "[chat] agent 失败 rc=$rc" >&2
  exit "$rc"
fi

if [ "$MODE" = "deploy" ]; then
  if [ "$(realpath "$ROOT")" != "/home/ubuntu/kovi-bot/workshop/chat/self" ]; then
    echo "[chat] deploy 只允许 kovi-bot 的 self 工作区" >&2
    exit 2
  fi
  echo "[chat] 进入门禁/自部署"
  if ! /home/ubuntu/kovi-bot/scripts/workshop/chat-deploy.sh "$ROOT" "$(cat "$INSTRUCTION_FILE")"; then
    echo "[chat] 门禁/自部署失败" >&2
    exit 1
  fi
fi
