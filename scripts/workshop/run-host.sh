#!/usr/bin/env bash
# 在生产机本机直接跑工坊（无容器）。B 方案：服务器直接给她，工坊与机器共用资源。
#
# 默认：coding loop 改代码 → 本机跑 fmt/clippy/test/release → 通过后自部署。
# 加 --no-deploy 只跑门禁，不切 current。
#
# 用法（服务器上，ubuntu 用户）：
#   scripts/workshop/run-host.sh --task "把 ... 改成 ..." [--no-deploy] [--minutes 30]
set -euo pipefail
ROOT="/home/ubuntu/kovi-bot"
SOURCE="$ROOT/source.git"
RUNS="$ROOT/workshop/runs"
AGENT="$ROOT/workshop/agent.py"
SELF_DEPLOY="/usr/local/sbin/kovi-self-deploy"
INCOMING="$ROOT/incoming"
AUDIT="$ROOT/workshop/audit.jsonl"

audit() {
  local event="$1"
  local revision="${2:-}"
  python3 - "$AUDIT" "$id" "$event" "$revision" <<'PY'
import datetime, json, sys
path, run_id, event, revision = sys.argv[1:5]
record = {
    "ts": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    "run": run_id,
    "event": event,
}
if revision:
    record["revision"] = revision
with open(path, "a", encoding="utf-8") as handle:
    handle.write(json.dumps(record, ensure_ascii=False) + "\n")
PY
}

task=""
deploy=1
minutes=30
max_rounds=24
while [ $# -gt 0 ]; do
  case "$1" in
  --task) [ $# -ge 2 ] || { echo "--task 需要参数" >&2; exit 2; }; task="$2"; shift 2 ;;
  --no-deploy) deploy=0; shift ;;
  --minutes) [ $# -ge 2 ] || exit 2; minutes="$2"; shift 2 ;;
  --max-rounds) [ $# -ge 2 ] || exit 2; max_rounds="$2"; shift 2 ;;
  -h | --help) sed -n '2,12p' "$0"; exit 0 ;;
  *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done
[ -n "$task" ] || { echo "缺少 --task" >&2; exit 2; }
mkdir -p "$ROOT/workshop"
LOCK="$ROOT/workshop/run.lock"
exec 8>"$LOCK"
if ! flock -n 8; then
  echo "[workshop] 已有工坊/自检任务在跑" >&2
  exit 3
fi
[ -d "$SOURCE" ] || { echo "缺少源码镜像 $SOURCE" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "缺少 $AGENT" >&2; exit 1; }

export PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null 2>&1 || { echo "没有 cargo（先装 Rust 1.97.1）" >&2; exit 1; }

id="$(date +%Y%m%d-%H%M%S)"
run="$RUNS/$id"
mkdir -p "$RUNS" "$INCOMING"
[ ! -e "$run" ] || { echo "run 目录已存在: $run" >&2; exit 1; }

git clone --quiet "$SOURCE" "$run"
git -C "$run" checkout -q -b "workshop/$id" main
git -C "$run" config user.name "yunxi-workshop"
git -C "$run" config user.email "workshop@kovi.local"
audit start

key="$(grep -h -m1 '^BOT_API_TOKEN=' "$ROOT/current/.env" | cut -d= -f2- | tr -d '"')"
[ -n "$key" ] || { echo "current/.env 缺少 BOT_API_TOKEN" >&2; exit 1; }

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export RUSTUP_TOOLCHAIN=1.97.1
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_NET_RETRY=3
export CARGO_TARGET_DIR="$ROOT/workshop/target"
export WORKSHOP_WORKSPACE="$run"
export WORKSHOP_API_KEY="$key"
export WORKSHOP_TASK="$task"
export WORKSHOP_MODEL="${WORKSHOP_MODEL:-deepseek-v4-flash}"
export WORKSHOP_MAX_ROUNDS="$max_rounds"
export WORKSHOP_MAX_SECONDS="$((minutes * 60))"

log_dir="$ROOT/workshop/logs/$id"
mkdir -p "$log_dir"
agent_log="$log_dir/agent.log"
gate_log="$log_dir/gates.log"
echo "[workshop] run=$run"
echo "[workshop] logs=$log_dir"
echo "[workshop] task=$task"
echo "[workshop] rust=$(rustc --version)"
set +e
nice -n 15 python3 "$AGENT" 2>&1 | tee "$agent_log"
agent_status=${PIPESTATUS[0]}
set -e
[ "$agent_status" -eq 0 ] || { echo "[workshop] agent 失败（$agent_status）" >&2; exit "$agent_status"; }

if git -C "$run" diff --quiet && git -C "$run" diff --cached --quiet; then
  echo "[workshop] agent 没有改任何文件，结束（不部署）。"
  audit no_changes
  exit 0
fi
git -C "$run" add -A
git -C "$run" commit -q -m "workshop: $task"
revision="$(git -C "$run" rev-parse HEAD)"
echo "[workshop] commit=$revision"
audit committed "$revision"

gate() {
  echo "[workshop] gate: $*" | tee -a "$gate_log"
  local status
  set +e
  ( cd "$run" && nice -n 19 timeout 1800 "$@" ) 2>&1 | tee -a "$gate_log"
  status=${PIPESTATUS[0]}
  set -e
  [ "$status" -eq 0 ] || { echo "[workshop] gate 失败（$status）: $*" >&2; exit "$status"; }
}
gate cargo fmt --all -- --check
gate cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
gate cargo test --workspace --all-targets --locked
gate cargo build --release --locked

git -C "$run" push --quiet origin "HEAD:refs/heads/workshop/$id"
echo "[workshop] branch pushed: workshop/$id"
audit gates_passed "$revision"

if [ "$deploy" -eq 0 ]; then
  echo "[workshop] 门禁通过；未部署（--no-deploy）。"
  audit gates_passed_no_deploy "$revision"
  exit 0
fi

binary="${CARGO_TARGET_DIR:-$ROOT/workshop/target}/release/kovi-bot"
[ -x "$binary" ] || { echo "缺少 $binary" >&2; exit 1; }
sha="$(sha256sum "$binary" | awk '{print $1}')"
staged="$INCOMING/kovi-bot-$revision-$sha"
cp "$binary" "$staged"
chmod 0644 "$staged"
echo "[workshop] 自部署 revision=$revision sha=$sha"
sudo -n "$SELF_DEPLOY" --binary "$staged" --sha256 "$sha" --revision "$revision"
rm -f "$staged"

# 部署成功后再把 main 快进：失败时 main 保持旧提交，下一次从旧 main 重试。
if ! git -C "$run" push --quiet origin "HEAD:refs/heads/main"; then
  echo "[workshop] 部署成功但 main 快进失败；保留分支 workshop/$id" >&2
  exit 1
fi
echo "[workshop] main 已快进到 $revision"
audit deployed "$revision"
