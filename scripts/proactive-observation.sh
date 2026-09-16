#!/usr/bin/env bash
#
# 主动链路观测（只读）：按动机聚合"开口次数 / 占比 / 被冷却与日上限拦下次数"。
#
# 为什么要它：好奇（curiosity）那一支要调参，得先有数据。计数落在
# `yunxi_metrics_daily`（键名 `proactive_speak_*` / `proactive_blocked_*`，由
# `proactive_chat::observation` 在每次主动尝试后写），但后台的用量卡是**策展**的
# （只渲染 `Metric::ALL`），不显示这些键——所以这里给一条可重跑的只读查询，把数字
# 按动机摊平，避免下次调参又靠肉眼翻日志。
#
# 口径（每一项都能从同一批计数复算）：
#   - 开口次数      : proactive_speak_<motive>
#   - 占比          : 该动机开口 / 全部动机开口之和
#   - 被冷却拦下    : proactive_blocked_<motive>_cooldown
#   - 被日上限拦下  : proactive_blocked_<motive>_daily_limit
#   - 被好奇子配额拦下: proactive_blocked_curiosity_quota（`[proactive] curiosity_share_percent`）
#   - motive=none   : 被拦下、但补算不出动机（当时没有"有据可依"的理由），单独一行
#
# 两点已知边界，读数字时别误判：
#   1. 分母只含**私聊**：动机（`ProactiveMotive`）只存在于私聊路径，群聊走
#      `topic_generator`、没有动机可归属。
#   2. 被拦下的那些，动机是**事后只读补算**出来的（门禁跑在动机计算之前），
#      所以它回答的是"本来会是什么"，不是"已经决定了什么"。
#
# 只读：只有 SELECT。不改任何东西、不写任何状态、不占主动额度。
#
# 用法:
#   scripts/proactive-observation.sh              # 最近 7 天
#   scripts/proactive-observation.sh 14           # 最近 14 天
#   scripts/proactive-observation.sh --host user@ip
#
# 目标主机与 SSH 约定跟 scripts/deploy-local.sh 一致（先读 server-login）；
# DATABASE_URL 取服务器上 current/.env，不在本机落任何凭据。
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
remote_base="/home/ubuntu/kovi-bot"
DEFAULT_SSH_PORT="22"
days=7

info() { printf '\033[32m[信息]\033[0m %s\n' "$*"; }
die() {
  printf '\033[31m[错误]\033[0m %s\n' "$*" >&2
  exit 1
}

config_file="$repo_root/server-login"
if [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
fi

while [ $# -gt 0 ]; do
  case "$1" in
    --host)
      DEPLOY_HOST="${2:?--host 需要一个 user@host}"
      shift 2
      ;;
    --port)
      DEPLOY_PORT="${2:?--port 需要一个端口}"
      shift 2
      ;;
    -h|--help)
      sed -n '2,32p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    ''|*[!0-9]*)
      die "无法识别的参数: $1（用法见 --help）"
      ;;
    *)
      days="$1"
      shift
      ;;
  esac
done

[ -n "${DEPLOY_HOST:-}" ] || die "缺少目标主机：写 server-login 或传 --host user@ip"
[ "$days" -ge 1 ] || die "天数必须大于 0"

port="${DEPLOY_PORT:-$DEFAULT_SSH_PORT}"
info "读取最近 ${days} 天的主动观测（只读，主机 ${DEPLOY_HOST}）"

ssh -o BatchMode=yes -o "ConnectTimeout=10" -p "$port" "$DEPLOY_HOST" \
  "REMOTE_BASE='$remote_base' DAYS='$days' bash -s" <<'REMOTE'
set -euo pipefail
set -a
# shellcheck disable=SC1091
. "$REMOTE_BASE/current/.env"
set +a

psql "$DATABASE_URL" -X -q -v days="$DAYS" <<'SQL'
WITH raw AS (
    SELECT metric, sum(amount)::bigint AS amount
    FROM yunxi_metrics_daily
    WHERE day > CURRENT_DATE - make_interval(days => :days)
      AND metric LIKE 'proactive\_%'
    GROUP BY metric
),
speaks AS (
    SELECT regexp_replace(metric, '^proactive_speak_', '') AS motive, amount
    FROM raw
    WHERE metric LIKE 'proactive\_speak\_%'
),
blocks AS (
    SELECT regexp_replace(metric, '^proactive_blocked_(.*)_(cooldown|daily_limit|curiosity_quota)$', '\1') AS motive,
           regexp_replace(metric, '^proactive_blocked_(.*)_(cooldown|daily_limit|curiosity_quota)$', '\2') AS reason,
           amount
    FROM raw
    WHERE metric LIKE 'proactive\_blocked\_%'
),
motives AS (
    SELECT motive FROM speaks
    UNION
    SELECT motive FROM blocks
)
SELECT m.motive AS 动机,
       coalesce(s.amount, 0) AS 开口,
       round(100.0 * coalesce(s.amount, 0)
             / nullif(sum(coalesce(s.amount, 0)) OVER (), 0), 1) AS 占比,
       coalesce(bc.amount, 0) AS 被冷却拦下,
       coalesce(bd.amount, 0) AS 被日上限拦下,
       coalesce(bq.amount, 0) AS 被好奇子配额拦下
FROM motives m
LEFT JOIN speaks s USING (motive)
LEFT JOIN blocks bc ON bc.motive = m.motive AND bc.reason = 'cooldown'
LEFT JOIN blocks bd ON bd.motive = m.motive AND bd.reason = 'daily_limit'
LEFT JOIN blocks bq ON bq.motive = m.motive AND bq.reason = 'curiosity_quota'
ORDER BY coalesce(s.amount, 0) DESC, m.motive;

\echo ''
\echo '=== 汇总（仅私聊路径）==='
SELECT :days AS 窗口天数,
       coalesce(sum(amount) FILTER (WHERE metric LIKE 'proactive\_speak\_%'), 0) AS 开口总数,
       coalesce(sum(amount) FILTER (WHERE metric = 'proactive_speak_curiosity'), 0) AS 其中好奇,
       coalesce(sum(amount) FILTER (WHERE metric LIKE 'proactive\_blocked\_%\_cooldown'), 0) AS 被冷却拦下,
       coalesce(sum(amount) FILTER (WHERE metric = 'proactive_blocked_curiosity_quota'), 0) AS 被好奇子配额拦下,
       coalesce(sum(amount) FILTER (WHERE metric LIKE 'proactive\_blocked\_%\_daily\_limit'), 0) AS 被日上限拦下
FROM yunxi_metrics_daily
WHERE day > CURRENT_DATE - make_interval(days => :days);

\echo ''
\echo '（若全是 0：要么窗口内没跑过主动循环，要么还没重启到带观测的版本。）'
SQL
REMOTE
