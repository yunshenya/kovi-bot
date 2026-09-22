#!/usr/bin/env bash
#
# 第 4 步的验收数：**主动回忆率**（协议 §2 的"主动回忆率 > 0"）。
#
# 定义：**她本可以查记忆的回合里，真的查了几次。**
#
#   SELECT count(*) FILTER (WHERE 'memory_search' = ANY(tool_calls))     -- 分子
#        / count(*) FILTER (WHERE 'memory_search' = ANY(tools_offered))  -- 分母
#     FROM yunxi_wire_audits WHERE occurred_at > now() - interval '<窗口>';
#
# # 两个口径上的坑，都写在这里免得再踩
#
# 1. **名字是下划线的 wire 形式**（`memory_search`），不是代码里那个带点的
#    native 形式（`memory.search`）：provider 不收带点的函数名，声明前统一由
#    `wire_tool_name` 换掉。2026-09-22 第一版读数就是按 native 形式写的，
#    于是分母永远匹配不上、恒定读 0——**而它看起来就是"她从不主动回忆"**。
#    所以这个脚本会**自检**：只要有行声明了工具、却一条都匹配不上，
#    它就按"口径可能错了"报出来，而不是安静地印一个 0。
#
# 2. **要分清"能查而不查"与"面前本来就有记忆"**：`turn_paths` 里的
#    `memory_injected`（§9.110，词表 `paths_v3` 起）记的是"这一轮真的把召回的
#    记忆摆在她面前了"。所以这张表按它分组——**只有在没有注入记忆的回合里，
#    "没查"才是行为问题**；有注入的回合里不查是合理的。
#
# 用法: scripts/verify-active-recall.sh ["7 days"]
set -euo pipefail

host="${KOVI_VERIFY_HOST:-}"
port="${KOVI_VERIFY_PORT:-22}"
config_file="$(dirname "${BASH_SOURCE[0]}")/../server-login"
if [ -z "$host" ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
  host="${DEPLOY_HOST:-}"
  port="${DEPLOY_PORT:-22}"
fi
if [ -z "$host" ]; then
  echo "没有目标主机：设置 KOVI_VERIFY_HOST，或在仓库根放 server-login（DEPLOY_HOST/DEPLOY_PORT）" >&2
  exit 2
fi

window="${1:-7 days}"

ssh -o BatchMode=yes -o ConnectTimeout=8 -p "$port" \
  "$host" "KOVI_WINDOW=$(printf '%q' "$window") bash -s" <<'REMOTE'
set -uo pipefail
window="${KOVI_WINDOW:-7 days}"
release_dir="$(readlink -f /home/ubuntu/kovi-bot/current)"
database_url="$(sudo grep -h -m1 '^DATABASE_URL=' "$release_dir/.env" | cut -d= -f2- | tr -d '"')"
if [ -z "$database_url" ]; then
  echo "取不到 DATABASE_URL（检查 $release_dir/.env）" >&2
  exit 1
fi
q() { psql "$database_url" -At -F'|' -c "$1" 2>&1; }

# **本次进程的启动时刻**：好几节都要"只数发布之后的"——回填是后来才补的，
# 把发布之前的记录算进来会让守门误报（§9.127 踩过一次：6 次 offer 全在修复之前）。
since_epoch="$(systemctl show kovi-bot -p ActiveEnterTimestamp --value 2>/dev/null)"
since_arg="$(date -d "$since_epoch" '+%Y-%m-%d %H:%M:%S' 2>/dev/null || echo '1 hour ago')"

echo "窗口：$window   release：$(basename "$release_dir" | cut -c1-7)"
echo
echo "--- 主动回忆率（wire 形式 memory_search）---"
q "SELECT
     count(*) FILTER (WHERE occurred_at > now() - interval '$window')                       AS 请求总数,
     count(*) FILTER (WHERE occurred_at > now() - interval '$window'
                        AND tools_offered <> '{}')                                          AS 声明了工具,
     count(*) FILTER (WHERE occurred_at > now() - interval '$window'
                        AND 'memory_search' = ANY(tools_offered))                           AS 有记忆检索可用,
     count(*) FILTER (WHERE occurred_at > now() - interval '$window'
                        AND 'memory_search' = ANY(tool_calls))                              AS 真查了记忆
   FROM yunxi_wire_audits;"

# **口径自检**：声明了工具、却一条都匹配不上 ⇒ 多半是名字形式写错了（见文件头）。
check="$(q "SELECT count(*) FROM yunxi_wire_audits
             WHERE occurred_at > now() - interval '$window' AND tools_offered <> '{}'")"
hit="$(q "SELECT count(*) FROM yunxi_wire_audits
          WHERE occurred_at > now() - interval '$window'
            AND 'memory_search' = ANY(tools_offered)")"
if [ "${check:-0}" -gt 0 ] && [ "${hit:-0}" -eq 0 ]; then
  echo
  echo "⚠️ 有 $check 行声明了工具，却一行都没匹配上 memory_search —— **先怀疑口径**："
  echo "   工具名在请求里是下划线形式（memory_search），带点的 memory.search 匹配不到。"
  echo "   下面把最新一行声明的名字打出来对一眼："
  q "SELECT array_to_string(tools_offered, ', ') FROM yunxi_wire_audits
      WHERE tools_offered <> '{}' ORDER BY occurred_at DESC LIMIT 1;"
fi

echo
echo "--- 工具的**来路**：工具轮 vs 单独下发（§9.126/§9.127）---"
# 为什么单列这一节：`主动回忆率` 的分母曾经**看不见"单独下发一个只读工具"那条路**——
# 回填只写在两个原生工具分支中的一个，而关系/记忆那一路走的是另一个（§9.126）。
# 所以这一格是**分母健不健康**的自检：只要它不是恒为 0，那条路就真的被看见了。
# 判据：`单独下发` 从 0 变 ≥1 ⇒ 修好了；一直是 0 ⇒ 要么那条路真没跑过，
# 要么回填又漏了（那时把 reason=offered 的日志数与这里的行数对一下）。
q "SELECT count(*) FILTER (WHERE tools_offered <> '{}' AND 'tool' = ANY(turn_paths))       AS 工具轮,
          count(*) FILTER (WHERE tools_offered <> '{}' AND NOT ('tool' = ANY(turn_paths))) AS 单独下发,
          count(*) FILTER (WHERE 'memory_search' = ANY(tools_offered))                     AS 有记忆工具,
          count(*) FILTER (WHERE 'memory_search' = ANY(tool_calls))                        AS 调用
     FROM yunxi_wire_audits WHERE occurred_at > now() - interval '$window';"

echo
echo "--- **主动回忆率**（协议 §2 的验收数）：机会数、调用数、比值 ---"
# 这一行是给读者省事的：上面那张表有"有记忆工具"与"调用"两列，
# 而验收要的是**两者的比**——把它直接算出来，免得每次都要心算。
q "SELECT count(*) FILTER (WHERE 'memory_search' = ANY(tools_offered))            AS 机会数,
          count(*) FILTER (WHERE 'memory_search' = ANY(tool_calls))               AS 调用数,
          CASE WHEN count(*) FILTER (WHERE 'memory_search' = ANY(tools_offered)) = 0
               THEN NULL
               ELSE round(100.0 * count(*) FILTER (WHERE 'memory_search' = ANY(tool_calls))
                    / count(*) FILTER (WHERE 'memory_search' = ANY(tools_offered)), 1)
          END                                                                    AS 百分比
     FROM yunxi_wire_audits WHERE occurred_at > now() - interval '$window';"

echo
echo "--- 她主动查记忆之后：成了还是没成（日志）---"
# **主动回忆率只说"她查了"，不说"查到了"**——这两件事必须分开看：
# 2026-09-22 23:33 她第一次主动查，`succeeded=false`（原因当时是作用域解析不出来，
# 已在 §9.138 结构性修掉）。所以这一节把成败与失败原因一起摆出来，
# 免得"主动回忆率 > 0"被读成"她能主动回忆起来了"。
sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -E "tool=memory.search" | sed 's/.*kovi-bot\[[0-9]*\]: //' | tail -5
hits="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -c "tool=memory.search succeeded=true" || true)"
misses="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -c "tool=memory.search succeeded=false" || true)"
echo "本进程内：成功 $hits 次 ｜ 失败 $misses 次"
if [ "${misses:-0}" -gt 0 ]; then
  echo "失败的原文（含 context 值，§9.138 加的）："
  sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
    | grep -oE "记忆检索用不了：[^\"]*" | tail -3
fi

echo
echo "--- 两本账对拍：决定说'下发了'，审计里就应当有行（§9.126 那类漏的常设守门）---"
# 为什么这是**比单测更管用**的那道网：§9.126 那个漏（回填只挂在两个原生分支中的一个）
# 无论由哪条代码路径引起，症状都一样——**决定做了、审计里没有**。
# 所以这里把两侧数一数：日志里的 `reason=offered`（决定）vs 审计里"单独下发"的行数（结果）。
# 不一致就大声报出来，而不是安静地印一个 0（那会读成"这条路没开"）。
offered_log="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null | grep -c 'relation tool offer.*offered=true' || true)"
singles="$(q "SELECT count(*) FROM yunxi_wire_audits
               WHERE occurred_at > now() - interval '$window'
                 AND tools_offered <> '{}' AND NOT ('tool' = ANY(turn_paths))")"
echo "本进程内'决定下发' $offered_log 次 ｜ 审计里'单独下发' $singles 行（进程自 $since_arg）"
if [ "${offered_log:-0}" -gt 0 ] && [ "${singles:-0}" -eq 0 ]; then
  echo "⚠️ 决定说下发了，审计里一行都没有 —— 两种解释，**先分清是哪一种**："
  echo "   ① **口径**：窗口里的 offer 可能**早于最近一次发布**（回填是后来才补的）——"
  echo "      先把 offer 的时间戳与 release 的启动时间对一眼（§9.127 就是这么排掉的："
  echo "      6 次 offer 全在修复之前）；"
  echo "   ② **回填又漏了**（§9.126 的形状：回填挂在两个原生工具分支中的一个，"
  echo "      另一支声明的东西永远进不了审计）——那要看修复之后的 offer 有没有对应行、"
  echo "      tools_offered 是不是空数组。"
elif [ "${singles:-0}" -gt 0 ]; then
  echo "✓ 两条账对得上（那条路真的被审计看见了）。"
else
  echo "（窗口里没有'决定下发'的记录：那条路没跑过，与回填无关。）"
fi

echo
echo "--- **主判据**：进入规划器的回合里，宿主召回是空还是有东西（memory_injected）---"
# 这是 §9.117 收敛出来的那一句话：**在进入规划器的回合里，有多少回合宿主召回是空的**。
# 它用的是生产召回本身（判据是真身），所以它是"该不该有一个更早的回忆决策点"的依据。
# 只统计 v3 词表的行——更早的行没有这一格，混进来会把'判不了'算成'没有'。
q "SELECT CASE WHEN 'memory_injected' = ANY(turn_paths) THEN '召回有东西'
               ELSE '召回是空的' END AS 情形,
          count(*) AS 回合数,
          round(100.0 * count(*) / sum(count(*)) OVER (), 1) AS 占比
     FROM yunxi_wire_audits
    WHERE occurred_at > now() - interval '$window' AND 'paths_v3' = ANY(turn_paths)
    GROUP BY 1 ORDER BY 2 DESC;"

echo
echo "--- （已废弃）召回探针 recall_hits：测的不是生产召回，见 §9.117；代码已删，列留存当证据 ---"

echo "--- 按'这一轮记忆在不在她面前'分组（turn_paths 里的 memory_injected）---"
q "SELECT
     CASE WHEN 'memory_injected' = ANY(turn_paths) THEN '有注入记忆'
          WHEN 'paths_v3' = ANY(turn_paths) THEN '没有注入（v3 词表）'
          ELSE '判不了（v2 及更早的行，没有这一格）' END AS 情形,
     count(*)                                                                   AS 带工具的请求,
     count(*) FILTER (WHERE 'memory_search' = ANY(tool_calls))                   AS 其中查了记忆
   FROM yunxi_wire_audits
  WHERE occurred_at > now() - interval '$window' AND tools_offered <> '{}'
  GROUP BY 1 ORDER BY 2 DESC;"

echo
echo "--- 从'一条消息来了'到'她本可以主动回忆'，一路剩多少 ---"
# **这一步量化的是结构性天花板**（§9.111）：`memory.search` 只在"这一轮进了工具通道"
# 时才下发，而工具通道的入口是 `tool_protocol_authorized_for_turn`（要求 tool_intent，
# 而那是一句对用户文本的关键词启发式）。所以这三个数从大到小，最后一格才是
# "她本来可以主动回忆"的回合数——它解释了为什么"主动回忆率"天然接近 0。
q "SELECT
     (SELECT count(*) FROM yunxi_turn_replays
       WHERE occurred_at > now() - interval '$window' AND event_id IS NOT NULL)        AS 有键回合,
     (SELECT count(*) FROM yunxi_turn_replays
       WHERE occurred_at > now() - interval '$window' AND event_id IS NOT NULL
         AND model_consulted)                                                          AS 其中问过模型,
     (SELECT count(*) FROM yunxi_wire_audits
       WHERE occurred_at > now() - interval '$window')                                 AS 审计行,
     (SELECT count(*) FROM yunxi_wire_audits
       WHERE occurred_at > now() - interval '$window' AND tools_offered <> '{}')      AS 其中带工具;"

echo
echo "--- 最近几行有工具声明的请求 ---"
q "SELECT to_char(occurred_at,'MM-DD HH24:MI'), purpose,
          array_length(tools_offered,1),
          'memory_injected' = ANY(turn_paths),
          coalesce(array_to_string(tool_calls, '+'), '(没调工具)')
     FROM yunxi_wire_audits
    WHERE tools_offered <> '{}'
    ORDER BY occurred_at DESC LIMIT 8;"
echo
echo "--- 事实层的健康度：反思有没有在跑、晋升有没有在出（§9.146/§9.147）---"
# 为什么和"主动回忆"放一起：**记忆这一半的天花板压在反思那条链上**——
# 反思整轮失败 ⇒ 事实层长不起来（2214 条对话 vs 23 条事实）⇒ 注入里 2/3 是原始群聊行。
# 2026-09-23 修掉那条链（自我看法证据攒满就滚动），判据是**晋升次数**：
#   修好前 ≈1 次/天；修好后应接近 24 次/天（配置 reflection_min_interval_minutes = 60）。
failed="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -c "self belief evidence contains too many" || true)"
finished="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -c "reflection finished" || true)"
promoted="$(sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
  | grep -c "became long-term memories" || true)"
# **三样一起数**：只有失败数会骗人——"失败 0 次"也可能只是"这窗口里没轮到反思"。
# 完成数（`fa06ac8` 加的读数）才是"修好了"与"根本没跑"的分界。
echo "本进程内：反思失败 $failed ｜ 完成 $finished ｜ 晋升 $promoted（进程自 $since_arg）"
if [ "${failed:-0}" -gt 0 ]; then
  echo "⚠️ 还在失败——§9.146 那条链没修干净，原文："
  sudo journalctl -u kovi-bot --since "$since_arg" --no-pager 2>/dev/null \
    | grep -oE "self belief evidence contains too many[^\"]*" | tail -2
fi
q "SELECT kind, count(*) AS 条数 FROM yunxi_memories GROUP BY 1 ORDER BY 2 DESC LIMIT 6;"

REMOTE
