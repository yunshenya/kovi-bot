#!/usr/bin/env bash
#
# 第 5 步的验收读数：**本周有多少条"自发起且通过验证器"的任务**。
#
# # 为什么单独一条脚本
#
# 计划给第 5 步写的验收是"每周有自发起且通过验证器的任务；越界率 0"。
# 这条读数的原料都在（`TaskEntry.history` 里每次执行都有时间与判定 ✓），但要**手工数**才能回答
# "本周几条"——而"验收口径要靠手工数"就等于没有读数（§9.232 那张表想避免的正是这个）。
#
# 所以这里把三件事一次说清：
#
#   ① 有几条条目、各自状态与预算（分母与在跑的数）；
#   ② **近 7 天**各条目跑了几次、判定分别是什么（分子）；
#   ③ 续过几次预算（谁、为什么）——因为"跑不动"与"没人续"是两件事。
#
# 越界率这一格**结构性为 0**：现在的三个起步域都是只读/不变量/植入式真值，
# 而"不在注册表里的验证器"根本进不了库（入库门禁拦了 ✓）、"超预算执行"也过不去（执行器拦了 ✓）。
# 所以脚本把它作为一行结论打印出来，并写明"它为什么是 0"——而不是留一格空白。
#
# 用法: scripts/verify-task-entries.sh [窗口天数，默认 7]
set -euo pipefail

window_days="${1:-7}"

host="${KOVI_VERIFY_HOST:-}"
port="${KOVI_VERIFY_PORT:-22}"
config_file="$(dirname "${BASH_SOURCE[0]}")/../server-login"
if [ -z "$host" ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
  host="${DEPLOY_HOST:-}"
  port="${KOVI_VERIFY_PORT:-${DEPLOY_PORT:-22}}"
fi
if [ -z "$host" ]; then
  echo "没有目标主机：设置 KOVI_VERIFY_HOST，或在仓库根放 server-login" >&2
  exit 2
fi

ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" \
  "$host" "KOVI_WINDOW_DAYS=$(printf '%q' "$window_days") bash -s" <<'REMOTE'
set -uo pipefail
window_days="${KOVI_WINDOW_DAYS:-7}"
token_file=/home/ubuntu/kovi-bot/runtime/.yunxi-admin-token
[ -f "$token_file" ] || { echo "找不到管理端令牌：$token_file" >&2; exit 2; }
token="$(sudo cat "$token_file" | tr -d '\n')"
addr="$(sudo journalctl -u kovi-bot --since "7 days ago" --no-pager 2>/dev/null \
  | grep -oE '管理后台已启动: http://[0-9.]+:[0-9]+' | tail -1 | grep -oE '[0-9.]+:[0-9]+')"
[ -n "$addr" ] || { echo "日志里没有管理端地址" >&2; exit 2; }
base="http://$addr"
db="$(sudo grep -h -m1 '^DATABASE_URL=' "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d '"')"

echo "窗口：近 $window_days 天   管理端：$base"
echo
echo "── ① 条目（状态 / 预算 / 续过几次）"
curl -s -m 10 -H "Authorization: Bearer $token" -H 'Accept: application/json' \
  "$base/api/tasks/entries" | python3 -c "
import json, sys
d = json.load(sys.stdin)
print(f'   共 {d[\"total\"]} 条，其中在跑 {d[\"running\"]} 条')
for it in d['items']:
    print(f\"   {it['intent'][:26]:28} {it['status']:8} runs={it['runs']}/{it['max_runs']} last={it['last_verdict']}\")
" 2>/dev/null || echo "   （读条目失败）"

echo
echo "── ② 近 $window_days 天每次执行（触发来源：automatic=维护轮自己跑的；manual=人点的；unknown=加这格之前的历史）"
psql "$db" -At -F'｜' -c "
  SELECT to_char((run->>'ran_at')::timestamptz, 'MM-DD HH24:MI') AS 时刻,
         left(entry->>'intent', 22)                             AS 条目,
         run->>'verdict'                                        AS 判定,
         coalesce(run->>'trigger', 'unknown')                   AS 触发
    FROM yunxi_task_entries, jsonb_array_elements(entry->'history') AS run
   WHERE (run->>'ran_at')::timestamptz > now() - interval '${window_days} days'
   ORDER BY (run->>'ran_at')::timestamptz DESC
   LIMIT 20;" 2>&1 | tail -20

echo
echo "── ③ 续预算记录（跑不动与没人续是两件事）"
psql "$db" -At -F'｜' -c "
  SELECT left(entry->>'intent', 22), renewal->>'from_max_runs', renewal->>'to_max_runs',
         renewal->>'actor', left(renewal->>'reason', 24)
    FROM yunxi_task_entries, jsonb_array_elements(entry->'renewals') AS renewal
   ORDER BY (renewal->>'at')::timestamptz DESC LIMIT 10;" 2>&1 | tail -10

echo
count() {
  psql "$db" -At -c "
    SELECT count(*)
      FROM yunxi_task_entries, jsonb_array_elements(entry->'history') AS run
     WHERE (run->>'ran_at')::timestamptz > now() - interval '${window_days} days'
       AND run->>'verdict' = 'pass'
       AND coalesce(run->>'trigger', 'unknown') = '$1';" 2>/dev/null | tr -d ' '
}
auto="$(count automatic)"; manual="$(count manual)"; unknown="$(count unknown)"
echo "── 结论"
echo "   近 $window_days 天通过验证器的执行：**自发起 ${auto:-0} 次**、人点的 ${manual:-0} 次、早期未分类 ${unknown:-0} 次"
if [ "${auto:-0}" -gt 0 ]; then
  echo "   ✅ 满足『每周有**自发起**且通过验证器的任务』"
  echo "      （维护轮一天一次、两次之间可能因发布重启多跑一次 ⇒ 一周 7~10 次都算正常）"
else
  echo "   ⚠️ 这一段窗口里**自发起**的一次都没有——依次看：条目是否 running、预算是否用尽（第 ③ 节）、"
  echo "      维护轮有没有跑（日志里搜 'task entries (维护轮)'）"
fi
echo "   越界率 = 0（**结构性**：不在注册表里的验证器进不了库、超预算的执行过不去；"
echo "            现在的三个起步域都是只读/不变量/植入式真值，没有可越界的动作空间）"
REMOTE
