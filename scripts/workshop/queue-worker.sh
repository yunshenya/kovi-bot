#!/usr/bin/env bash
# 工坊队列 worker：串行处理 workshop/queue 里的任务。
# 每个任务调用 run-host.sh（默认自部署）；run-host 的全局锁保证与每日自检不并发。
#
# 用法：queue-worker.sh [--once]
set -euo pipefail
ROOT="/home/ubuntu/kovi-bot"
QUEUE="$ROOT/workshop/queue"
RUNNING="$ROOT/workshop/running"
DONE="$ROOT/workshop/done"
FAILED="$ROOT/workshop/failed"
RUN_HOST="$ROOT/workshop/run-host.sh"
mkdir -p "$QUEUE" "$RUNNING" "$DONE" "$FAILED"
chmod 700 "$QUEUE" "$RUNNING" "$DONE" "$FAILED"

once=0
[ "${1:-}" = "--once" ] && once=1

# 上次 worker 若在任务中途退出，running/ 里会留下 .json；放回队列重跑。
shopt -s nullglob
for stale in "$RUNNING"/*.json; do
  mv "$stale" "$QUEUE/$(basename "$stale")"
done
shopt -u nullglob

finish_task() {
  local id="$1" rc="$2" log="$3"
  local target="$DONE"
  [ "$rc" -eq 0 ] || target="$FAILED"
  python3 - "$RUNNING/$id.json" "$target/$id.json" "$rc" "$log" <<'PY'
import json, sys, time
src, dst, rc, log = sys.argv[1:5]
with open(src, encoding="utf-8") as handle:
    task = json.load(handle)
task["status"] = "done" if int(rc) == 0 else "failed"
task["exit_code"] = int(rc)
task["finished_at_ms"] = int(time.time() * 1000)
task["log"] = log
with open(dst, "w", encoding="utf-8") as handle:
    json.dump(task, handle, ensure_ascii=False, indent=2)
    handle.write("\n")
PY
  rm -f "$RUNNING/$id.json"
}

while true; do
  file="$(find "$QUEUE" -maxdepth 1 -type f -name '*.json' -print | sort | head -1)"
  if [ -z "$file" ]; then
    [ "$once" -eq 1 ] && exit 0
    sleep 5
    continue
  fi
  id="$(basename "$file" .json)"
  mv "$file" "$RUNNING/$id.json"
  log="$RUNNING/$id.log"
  task="$(python3 - "$RUNNING/$id.json" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    task = json.load(handle)
parts = [
    "你是芸汐的工坊 agent。只做下面这个目标的最小改动；不改生产配置/密钥/部署 supervisor；不做破坏性数据库操作；先补/改能复现的测试；跑 fmt、针对 crate 的测试，外层还会跑全量 clippy/test/release。",
    "",
    "目标：",
    task.get("goal", ""),
    "",
    "验收：",
    task.get("acceptance", ""),
    "",
    "理由/证据：",
    task.get("reason", ""),
    "",
    "来源：" + task.get("source", ""),
]
print("\n".join(parts))
PY
)"
  echo "[queue] start $id" | tee "$log"
  set +e
  "$RUN_HOST" --task "$task" --minutes 35 --max-rounds 28 >>"$log" 2>&1
  rc=$?
  set -e
  if [ "$rc" -eq 3 ]; then
    mv "$RUNNING/$id.json" "$QUEUE/$id.json"
    echo "[queue] busy, requeue $id" | tee -a "$log"
    [ "$once" -eq 1 ] && exit 3
    sleep 10
    continue
  fi
  finish_task "$id" "$rc" "$log"
  echo "[queue] finish $id rc=$rc"
  [ "$once" -eq 1 ] && exit 0
done
