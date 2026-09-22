#!/usr/bin/env bash
#
# 第 5 步的基准线：**她手上有工具的时候，用不用。**
#
# # 为什么要单独一条命令
#
# §9.164 量到"22 个工具 7 天只用了 4 个"，§9.165 想算比值却**算错了分母**——
# 把"工具结果回来的那一轮"（`tool_follow_up`）也算成了"机会"（§9.166）。所以这条脚本
# 把口径写死在代码里：
#
#   机会 = `tools_offered` 非空 **且** 路径里没有 `tool_follow_up`
#          （follow-up 是上一轮调用的结果回灌，按设计**不需要再调**）
#
# 它同时打出三样，缺一样就说明不了问题：
#
#   ① 工具用了哪些（日志里的 `tool=<名字>`，含成功与失败）
#   ② 机会数 / 调用数（审计两列 + 上面那个口径）
#   ③ 没调的那些回合，她**写了多长的正文**（语料里的回复；空正文说明那一轮她没开口）
#
# 用法: scripts/verify-tool-use.sh ["7 days"]
set -euo pipefail

window="${1:-7 days}"

host="${KOVI_VERIFY_HOST:-}"
port="${KOVI_VERIFY_PORT:-22}"
config_file="$(dirname "${BASH_SOURCE[0]}")/../server-login"
if [ -z "$host" ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
  host="${DEPLOY_HOST:-}"
  port="${KOVI_VERIFY_PORT:-${DEPLOY_PORT:-22}}"
fi
if [ -z "$host" ] && [ -z "${KOVI_VERIFY_DATABASE_URL:-}" ]; then
  echo "没有目标主机：设置 KOVI_VERIFY_HOST，或在仓库根放 server-login" >&2
  exit 2
fi

ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" \
  "$host" "KOVI_WINDOW=$(printf '%q' "$window") bash -s" <<'REMOTE'
set -uo pipefail
window="${KOVI_WINDOW:-7 days}"
release_dir="$(readlink -f /home/ubuntu/kovi-bot/current)"
database_url="$(sudo grep -h -m1 '^DATABASE_URL=' "$release_dir/.env" | cut -d= -f2- | tr -d '"')"
if [ -z "$database_url" ]; then echo "取不到 DATABASE_URL" >&2; exit 1; fi
q() { psql "$database_url" -At -F'|' -c "$1" 2>&1; }

echo "窗口：$window   release：$(basename "$release_dir" | cut -c1-7)"
echo
echo "--- ① 她用过的工具（日志里 tool=名字；含失败）---"
sudo journalctl -u kovi-bot --since "$window ago" --no-pager 2>/dev/null \
  | grep -oE "tool action finished: tool=[a-z_.]+" | sed 's/.*tool=//' \
  | sort | uniq -c | sort -rn | head -20

echo
echo "--- ② 机会 / 调用（**机会排除了 follow-up 轮**，§9.166）---"
q "SELECT
     count(*) FILTER (WHERE tools_offered <> '{}' AND NOT ('tool_follow_up' = ANY(turn_paths))) AS 机会数,
     count(*) FILTER (WHERE tools_offered <> '{}' AND NOT ('tool_follow_up' = ANY(turn_paths))
                        AND tool_calls <> '{}')                                                AS 调用数,
     count(*) FILTER (WHERE 'tool_follow_up' = ANY(turn_paths) AND tools_offered <> '{}')     AS follow_up轮_不算机会,
     count(*) FILTER (WHERE 'tool' = ANY(turn_paths) AND tools_offered <> '{}')               AS 工具轮合计
   FROM yunxi_wire_audits WHERE occurred_at > now() - interval '$window';"

echo
echo "--- ③ 那几次机会的明细（含她写了多长的正文）---"
q "SELECT to_char(a.occurred_at,'MM-DD HH24:MI') AS 时刻,
          array_length(a.tools_offered,1)          AS 给了几个,
          coalesce(array_to_string(a.tool_calls,'+'),'(没调)') AS 调了,
          coalesce(length(d.reply), 0)             AS 正文字数,
          coalesce(array_to_string(
            ARRAY(SELECT p FROM unnest(a.turn_paths) p
                   WHERE p IN ('addressed','ambient','plain_round','tool')), '+'), '-') AS 路径
     FROM yunxi_wire_audits a
     LEFT JOIN yunxi_dialogue_samples d ON d.turn_id = a.event_id::text
    WHERE a.occurred_at > now() - interval '$window'
      AND a.tools_offered <> '{}' AND NOT ('tool_follow_up' = ANY(a.turn_paths))
    ORDER BY a.occurred_at DESC LIMIT 12;"

echo
echo "--- ④ 口径自检 ---"
opportunities="$(q "SELECT count(*) FROM yunxi_wire_audits
                     WHERE occurred_at > now() - interval '$window'
                       AND tools_offered <> '{}'
                       AND NOT ('tool_follow_up' = ANY(turn_paths))")"
if [ "${opportunities:-0}" -gt 0 ] && [ "${opportunities:-0}" -lt 20 ]; then
  echo "⚠️ 机会数只有 $opportunities —— **样本太小，不要下结论**（§9.166 的教训："
  echo "   n=2 时'1/2'与'0/2'之间没有统计学差别）。继续攒。"
fi
REMOTE
