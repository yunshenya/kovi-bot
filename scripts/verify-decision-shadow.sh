#!/usr/bin/env bash
#
# 决策 shadow 通道验收：**"她本来会不会开口"这条读数到底落地了没有。**
#
# 为什么要它：这条链路有**五段静默**，而它们在日志里长得一模一样。2026-09-21 部署后
# 一小时，真机上"可开口事件 140、问过模型 28，而 `would_*` 一行都没有"——查不出卡在哪，
# 因为当时只有"拿到答案之后"才说话。补了三处日志之后，这几段才算分得开：
#
#   ① 令牌桶没放行（压根没问）      —— **刻意不打日志**（每条候选都会走到，打出来只是噪声）
#   ② 桶放行、提问发出              —— `决策 shadow 提问已发出`
#   ③ 模型没给出答案                —— `决策 shadow 提问没有拿到答案`
#   ④ 答案认不出来（协议解析失败）  —— `决策 shadow 答案认不出来`
#   ⑤ 写回那一行                    —— `决策 shadow 读数已写入` / `读数没写进去` / `落库失败`
#
# ①的静默靠②来兜：同一窗口里没有②，就是桶没放行（或者压根没有候选——见库侧分母）。
#
# ⑥ **晋升那一段**（§9.93/§9.95）：从"读数回来"到"真的补交出去"之间还有五个各自
#    无声的出口（反查不到平台号 / 没留住 / 档位挡下 / 事实挡下 / 投递失败）。
#    开关打开之后"什么都没发生"在五处任何一处断掉时都成立，所以这一段判的是
#    **"有分歧读数、却连一条晋升日志都没有"**——那才是断在没说话的地方。
#
# 库侧分母也在这一份里：`yunxi_turn_replays` 里有 `event_id` 的、event_type 属于
# "可开口"那一类的、且 `model_consulted=false` 的行，才是 shadow 提问**应该**问的对象。
#
# 用法: scripts/verify-decision-shadow.sh ["3 hours ago"]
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
[ -n "$host" ] || {
  echo "缺少目标主机：设置 KOVI_VERIFY_HOST 或在仓库根写 server-login" >&2
  exit 1
}

since="${*:-3 hours ago}"

# 远端参数会被 ssh 的远端 shell 二次解析，带空格的窗口串在那里会被拆开，所以用环境变量传。
ssh -o BatchMode=yes -o ConnectTimeout=8 -p "$port" \
  "$host" "KOVI_SINCE=$(printf '%q' "$since") bash -s" <<'REMOTE'
set -uo pipefail
since="${KOVI_SINCE:-3 hours ago}"
log="$(mktemp)"
trap 'rm -f "$log"' EXIT
journalctl -u kovi-bot.service --since "$since" --no-pager > "$log" 2>/dev/null

# 取不到日志必须当场失败：下面全是 grep -c，空日志会让每一项都是 0，
# 而"提问发出 0 / 读数写入 0"恰好是最像"通道还没被触发"的假通过。
if [ ! -s "$log" ]; then
  echo "journalctl 没有取到任何日志（检查 unit 名、窗口与 journal 读权限）" >&2
  exit 1
fi

# **固定串匹配（-F）**：模式里有 `决策 shadow 延后晋升[干跑…` 这样的字面方括号，
# 而 `[` 在基本正则里是字符类的开始——用 `-c` 直接匹配时它会静默匹配不到（grep 报错被
# `|| true` 吞掉，于是计数为空，下游 `[ "$x" -eq 0 ]` 报 integer expression expected）。
count() { grep -Fc "$1" "$log" 2>/dev/null || true; }

emitted="$(count '决策 shadow 提问已发出')"
no_answer="$(count '决策 shadow 提问没有拿到答案')"
unparsed="$(count '决策 shadow 答案认不出来')"
written="$(count '决策 shadow 读数已写入')"
would_speak="$(count '答案=would_speak')"
would_silent="$(count '答案=would_stay_silent')"
lost_row="$(count '决策 shadow 读数没写进去')"
db_error="$(count '决策 shadow 读数落库失败')"
diverged="$(count 'Yunxi decision shadow diverged')"
# **晋升那一段**（§9.93/§9.95）：从"读数回来"到"真的补交出去"之间还有五个各自无声的
# 出口，所以这一段单独数——它们在同一条日志里长得完全不一样，但"什么都没发生"这句话
# 在五处任何一处断掉时都成立。
promoted="$(count '决策 shadow 延后晋升：已把这条补交给 Core 当候选')"
skipped="$(count '决策 shadow 延后晋升跳过')"
dry_run="$(count '决策 shadow 延后晋升[干跑')"
# 空串不是 0：`count` 在 grep 失败时可能什么都不输出，而 `[ "" -eq 0 ]` 会报
# "integer expression expected" 并让这一段判定失效。四个数都补上默认值。
promoted="${promoted:-0}"; skipped="${skipped:-0}"; dry_run="${dry_run:-0}"
settled="$(count '决策 shadow 延后晋升的回合走完了')"
settled="${settled:-0}"

echo "窗口: $since   日志行数: $(wc -l < "$log")"
# **进程启动时间是这一份读数的前置条件**：令牌桶是进程内的，日志②也是这一版才有的。
# 早于它的候选落在另一条进程上（那一版没有②这条日志），拿它们判"没触发"是错的——
# 2026-09-21 第一版就是这么误判的。
boot_raw="$(systemctl show -p ExecMainStartTimestamp --value kovi-bot.service 2>/dev/null || true)"
boot_epoch="$(date -d "$boot_raw" +%s 2>/dev/null || echo 0)"
echo "本轮进程启动: ${boot_raw:-取不到}   （epoch ${boot_epoch}）"
echo
echo "--- 影子提问的五段路（同一份日志里逐段可数）---"
printf '② 提问已发出（桶放行了）      : %s\n' "$emitted"
printf '③ 模型没给出答案              : %s\n' "$no_answer"
printf '④ 答案认不出来（留空）        : %s\n' "$unparsed"
printf '⑤ 读数已写入                  : %s   （would_speak %s / would_stay_silent %s）\n' \
  "$written" "$would_speak" "$would_silent"
printf '⑤ 按 event_id 没找到那一行    : %s\n' "$lost_row"
printf '⑤ 落库失败                    : %s\n' "$db_error"
printf '分歧日志（Yunxi decision shadow diverged）: %s\n' "$diverged"
printf '⑥ 晋升：真的补交给了 Core          : %s   ← **这一格出现，才叫"管子通了"**\n' "$promoted"
printf '   档位/事实挡下（跳过）            : %s\n' "$skipped"
printf '   干跑（开关是 off 时才有）        : %s\n' "$dry_run"
# **补交之后的下一格**：候选交出去之后，那个回合到底开没开口（§9.87）。
# 少了这一格，"补交了"会被读成"她因此说了一句话"——而它只是"把决策权交出去了"。
printf '   补交的回合走完（投递条数）        : %s\n' "$settled"
# **本进程那本账的原话**（§9.93）：五格分开报，比上面三个计数更能回答"死在哪一段"。
ledger="$(grep -o '晋升账本（本进程）：[^"]*' "$log" 2>/dev/null | tail -1)"
[ -n "$ledger" ] && printf '   账本（最后一次）                : %s\n' "$ledger"
# **提问→读数 的往返耗时**：它不是"性能读数"，而是"延后晋升"那个设计能不能成立的前提。
# 采样器在入站路径上**同步**决定给不给 Core 决策权，而权重的答案是**异步**的；
# 要把判断交出去，就得先知道这个答案晚多久回来（窗口该定多长、会不会已经太晚）。
printf '提问→读数 往返（窗口内 %s 次）  : %s\n' \
  "$(grep -c '决策 shadow 提问已发出' "$log" 2>/dev/null || true)" \
  "$(grep -E '决策 shadow (提问已发出|读数已写入|答案认不出来)' "$log" 2>/dev/null |
     sed -E 's/^[A-Za-z]+ +[0-9]+ ([0-9]{2}:[0-9]{2}:[0-9]{2}).*event_id=([0-9a-f-]+).*/\1 \2/' |
     awk '{
       if (!($2 in start)) { start[$2] = $1; next }
       split(start[$2], a, ":"); split($1, b, ":");
       d = (b[1]*3600 + b[2]*60 + b[3]) - (a[1]*3600 + a[2]*60 + a[3]);
       if (d < 0) d += 86400;
       n++; sum += d; if (d > mx) mx = d; v[n] = d;
     }
     END {
       if (n == 0) { print "（窗口里没有配对的往返）"; exit }
       for (i = 1; i <= n; i++) for (j = i + 1; j <= n; j++) if (v[i] > v[j]) { t = v[i]; v[i] = v[j]; v[j] = t }
       printf "中位 %d 秒、最大 %d 秒（样本 %d）", v[int((n + 1) / 2)], mx, n;
     }')"

# ---- 库侧：**应该**被问的候选有多少，以及账本里究竟落了什么 ----
# DATABASE_URL 从服务端 .env 取；只读查询，不回显连接串。
db_ok=1
env_file=/home/ubuntu/kovi-bot/current/.env
if [ -r "$env_file" ]; then
  set -a
  # shellcheck disable=SC1090
  . "$env_file" 2>/dev/null || true
  set +a
fi
if [ -n "${DATABASE_URL:-}" ] && command -v psql >/dev/null 2>&1; then
  q() { psql "$DATABASE_URL" -At -F'|' -c "$1" 2>/dev/null || echo ""; }
  reply_capable="('message_received','prospective_memory_due','autonomous_conversation_tick','tool_completed','tool_failed','host_declared')"
  # **候选必须同时满足"进了规划器"**：`process_event_with_planner` 只对
  # `attend` / `must_handle` 调规划器，而 shadow 提问挂在规划器的出口上。
  # 第一版这里只筛了 event_type，于是把 110 条 `observe_only` 的 message_received
  # 也算成了候选（115 条），得出的结论是"有 53 条候选却一次都没问"——**错的**，
  # 真正够格的只有 5 条（见 §9.68 的更正）。口径写进 SQL，不靠记性。
  reached_planner="(lower(attention) IN ('attend','musthandle','must_handle'))"
  candidates="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND $reached_planner AND event_type IN $reply_capable")"
  candidates_recent="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND $reached_planner AND event_type IN $reply_capable AND occurred_at > now() - interval '1 hour'")"
  # **自本次进程启动以来**的候选：只有这一批才判得了"没触发"。
  # 早于启动时间的候选落在另一条进程上（那一版连②这条日志都没有）。
  candidates_since_boot="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND $reached_planner AND event_type IN $reply_capable AND occurred_at > to_timestamp($boot_epoch)")"
  would_rows="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision IN ('would_speak','would_stay_silent')")"
  keyed="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL")"
  echo
  echo "--- 库侧（回放账本）---"
  # **有键行的窗口要一起打**：`event_id` 是 2026-09-21 12:06 才加的，所以"近 7 天"
  # 这个标签会把 100 分钟说成 7 天。写文档时我正好踩了这一脚（见 §9.68 更正二）。
  keyed_span="$(q "SELECT to_char(min(occurred_at),'MM-DD HH24:MI') || ' → ' || to_char(max(occurred_at),'MM-DD HH24:MI') FROM yunxi_turn_replays WHERE event_id IS NOT NULL")"
  printf '有 event_id 的行              : %s   （只覆盖 %s —— event_id 是后来才加的）\n' \
    "${keyed:-取不到}" "${keyed_span:-取不到}"
  printf '应该被问的候选（全部有键行）  : %s\n' "${candidates:-取不到}"
  printf '其中最近 1 小时               : %s\n' "${candidates_recent:-取不到}"
  printf '其中自本次进程启动以来        : %s  ← 只有这一批判得了"没触发"\n' "${candidates_since_boot:-取不到}"
  printf '已落地的反事实读数（全表）    : %s\n' "${would_rows:-取不到}"
  # **第一道门挡下的那一批**：§9.68 量出它们一条读数都没有；§9.69 起它们也进提问
  # （Core 在闸门处报事实、后端决定读不读），所以这一行不再是"挂不到"，
  # 而是**另一个总体**——它比第二道门大一个量级，读的时候别把两者混成一个分母。
  attention_candidates="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND NOT $reached_planner AND event_type IN $reply_capable")"
  attention_since_boot="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND NOT $reached_planner AND event_type IN $reply_capable AND occurred_at > to_timestamp($boot_epoch)")"
  printf '第一道门挡下的可开口事件      : %s  （§9.69 起这一批也进提问；自本次启动 %s 条）\n' \
    "${attention_candidates:-取不到}" "${attention_since_boot:-取不到}"
  # **已知无效的形状，单独报出来。** `silent` + `model_consulted=false` 读起来像
  # "她选择沉默"，真相是"没人问过她"——那是 2026-09-21 修掉的那个 bug 留下的行
  # （§9.67 ①）。修好之后不再产生，但**旧行还在**：不点出来，下一次分析会把它当读数。
  bogus="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision IN ('spoke','silent') AND NOT model_consulted")"
  if [ "${bogus:-0}" -gt 0 ] 2>/dev/null; then
    printf '⚠️ 已知无效行（silent/spoke 但没问过）: %s —— 那是修 bug 之前的残留，**不要当读数**\n' "$bogus"
  fi
  # **对拍**：权重说会不会开口 × 这一轮发出去没有。第 3 步的验收是"分歧逐条可解释"，
  # 而这条查询就是那句话的可执行版本（维护轮里也打，见 `eval_metrics::ShadowAgreement`）。
  printf '对拍（would_* × 是否投递）    : %s\n' \
    "$(q "SELECT coalesce(string_agg(pair, '、' ORDER BY pair), '（还没有读数）') FROM (SELECT shadow_decision || '×' || CASE WHEN delivered THEN '投递' ELSE '未投递' END AS pair FROM yunxi_turn_replays WHERE shadow_decision LIKE 'would%') t")"
  printf '其中**分歧**（她说开口/没发出去）: %s\n' \
    "$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision = 'would_speak' AND NOT delivered")"
  printf '她说不会开口（与沉默一致）    : %s\n' \
    "$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision = 'would_stay_silent'")"
  # **问了、但没产出读数的那两次收场。**
  #
  # 2026-09-21 之前它们是**空列**，与"这一轮压根没问过"完全同形：真机 24 小时
  # 22 次提问只有 12 条读数，另外 10 次全靠 `journalctl | grep -c` 才数得出来，
  # 而分歧率 1/12 的分母里根本没体现它们（见 §9.91）。现在各占一格、这里各报一行。
  printf '问了但认不出协议词（unreadable）: %s\n' \
    "$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision = 'unreadable'")"
  printf '问了但模型没答（unavailable）: %s\n' \
    "$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision = 'unavailable'")"
  # **成品率**：上面四个数一摆出来就该能自己算——它决定了"分歧率"这个比例
  # 到底有多少分母，也决定了要攒多久才够判（§9.82 的 `ask_per_hour` 就是按它定的）。
  printf '提问成品率（读数 ÷ 全部提问）: %s\n' \
    "$(q "SELECT CASE WHEN count(*) = 0 THEN '（还没有提问）'
                     ELSE round(100.0 * count(*) FILTER (WHERE shadow_decision LIKE 'would%') / count(*), 1) || '%  （' ||
                          count(*) FILTER (WHERE shadow_decision LIKE 'would%') || '/' || count(*) || '）'
                END
           FROM yunxi_turn_replays
          WHERE shadow_decision IN ('would_speak','would_stay_silent','unreadable','unavailable')")"
  # **分歧率 + 置信区间 + 还差多少条。**
  #
  # 只有一个比例、不给区间，读的人会把 1/6 当成"17%"——而它的 95% 区间宽到 3%–56%。
  # 这一格直接回答"要多少条读数才敢拍板灰度"，也就直接把采样预算那个问题变成算术：
  # **n ≈ z²p(1-p)/0.1²**（把比例定到 ±10% 所需的样本量）。
  # **只算第一道门**：两道门问的不是同一个问题（第一道门："这条群消息值不值得她主动
  # 开口"，第二道门："进了规划器为什么没问她"），总体差一个量级。生产日志那边已经分门
  # 报（§9.79），这里跟着分——两边口径不同的话，早晚要在同一个问题上得出两个结论。
  # **名字别和上面日志段那对撞**：上面那两个数的是**这一窗口的日志行**，
  # 这两个数的是**库里全部历史**。第一版两边都叫 `would_speak`，
  # 于是 PASS 那行把"库里的 1"和"日志里的 3"拼在一起，印出 `3 条：would_speak 1 /
  # would_stay_silent 3`——一个自相矛盾的句子（1+3≠3）。
  # 同一个名字两种口径，是这个文件里最不该有的东西；撞了名就当两件事分别命名。
  db_would_speak="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision = 'would_speak' AND lower(attention) IN ('observe_only','ignore')")"
  db_readings_total="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE shadow_decision LIKE 'would%' AND lower(attention) IN ('observe_only','ignore')")"
  printf '分歧率与样本量（只看第一道门）: %s\n' \
    "$(awk -v k="${db_would_speak:-0}" -v n="${db_readings_total:-0}" 'BEGIN {
      if (n + 0 == 0) { print "还没有读数，算不了"; exit }
      p = k / n; z = 1.96;
      den = 1 + z*z/n;
      center = (p + z*z/(2*n)) / den;
      half = z * sqrt(p*(1-p)/n + z*z/(4*n*n)) / den;
      lo = center - half; if (lo < 0) lo = 0;
      hi = center + half; if (hi > 1) hi = 1;
      # 定到 ±10% 需要多少条（用当前点估计；p 接近 0 或 1 时这个公式会给出很小的 n）
      need = (p > 0 && p < 1) ? z*z*p*(1-p)/(0.1*0.1) : 0;
      printf "%d/%d = %.0f%%（95%% 区间 %.0f%%–%.0f%%）；要把比例定到 ±10%% 约需 %.0f 条读数", k, n, p*100, lo*100, hi*100, need + 0.5;
    }')"
  blocked_hour="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND NOT model_consulted AND NOT $reached_planner AND event_type IN $reply_capable AND occurred_at > now() - interval '1 hour'")"
  printf '按这个比例交出去会多出        : %s\n' \
    "$(awk -v k="${db_would_speak:-0}" -v n="${db_readings_total:-0}" -v b="${blocked_hour:-0}" 'BEGIN {
      if (n + 0 == 0) { print "（没有读数，估不了）"; exit }
      printf "约 %.0f 条/小时进规划器（近 1 小时被第一道门挡下 %d 条 × %.0f%%）",
             b * k / n, b, k / n * 100;
    }')"
  # **"她会更爱说话吗"——这一步要拿规划器里的转化率折算。**
  # 问过模型的那些回合里，有多少真的投出去了一条可见回复？这是"候选 → 真的开口"
  # 的经验转化率，用它把"多进规划器的条数"折成"多说的条数"，与当前水平并排。
  # 两个前提写在输出里：① 反事实的分歧率在整个被挡下的总体上是同质的（现在只有
  # 混合值，按规则分开要等 §9.79 那张表攒起来）；② 转化率与"是不是被挡下后补进来的"
  # 无关。两条都只是近似，读的时候要记住。
  consulted="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND occurred_at > now() - interval '2 hours' AND model_consulted AND $reached_planner AND event_type IN $reply_capable")"
  converted="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND occurred_at > now() - interval '2 hours' AND model_consulted AND $reached_planner AND event_type IN $reply_capable AND delivered")"
  now_rate="$(q "SELECT count(*) FROM yunxi_turn_replays WHERE event_id IS NOT NULL AND occurred_at > now() - interval '2 hours' AND delivered")"
  printf '规划器里的转化率（近 2 小时） : %s\n' \
    "$(awk -v c="${converted:-0}" -v t="${consulted:-0}" 'BEGIN {
      if (t + 0 == 0) { print "（窗口里没有问过模型的回合，算不了）"; exit }
      printf "问过模型 %d 条，其中投递出可见回复 %d 条 = %.0f%%", t, c, c / t * 100;
    }')"
  # **`dice` 档单独算**：§9.76 建议的第一步只补"骰子没抽中"那些，所以要把
  # 骰子在**采样过的消息**里的占比乘进去——不能拿"全交"的数当第一步的量级
  # （真机实测骰子只占采样过的约 9%，而它随窗口摆动，所以按窗口算）。
  sampled="$(journalctl -u kovi-bot.service --since "$since" --no-pager 2>/dev/null |
    grep -o "ambient=[^ ]*" | grep -vc "ambient=-" || true)"
  dice="$(journalctl -u kovi-bot.service --since "$since" --no-pager 2>/dev/null |
    grep -o "ambient=not_sampled" | wc -l | tr -d ' ' || true)"
  printf '只交骰子（dice 档）大约多出    : %s\n' \
    "$(awk -v k="${db_would_speak:-0}" -v n="${db_readings_total:-0}" -v b="${blocked_hour:-0}" \
           -v c="${converted:-0}" -v t="${consulted:-0}" -v d="${dice:-0}" -v s="${sampled:-0}" 'BEGIN {
      if (n + 0 == 0 || t + 0 == 0 || s + 0 == 0) { print "（读数或转化率不足，估不了）"; exit }
      share = d / s;
      printf "约 %.1f 条可见回复/小时（骰子占采样过的 %.0f%%：%d/%d；再乘分歧率与转化率）",
             b * share * (k / n) * (c / t), share * 100, d, s;
    }')"
  printf '据此估计多出的可见回复        : %s\n' \
    "$(awk -v k="${db_would_speak:-0}" -v n="${db_readings_total:-0}" -v b="${blocked_hour:-0}" \
           -v c="${converted:-0}" -v t="${consulted:-0}" -v now="${now_rate:-0}" 'BEGIN {
      if (n + 0 == 0 || t + 0 == 0) { print "（读数或转化率不足，估不了）"; exit }
      extra = b * (k / n) * (c / t);
      printf "约 %.0f 条/小时（现在约 %.0f 条/小时；两个前提见脚本注释）", extra, now / 2;
    }')"
  # **每条读数配上它当时那条消息。** 光有"她说会开口"解释不了任何一条：
  # 要判它合不合理，得看见她当时面对的是什么话（人一眼就能判，而计数判不了）。
  #
  # 这是**按时间戳相邻**读的近似，不是精确对应——回放行里没有消息正文（那张表
  # 按设计不存正文），精确对应要把采样结论与消息 id 写进回放行（加列，见 §9.74）。
  # **按 `event_id` 精确对**：入站日志从 2026-09-21 起带 `ambient=<采样结论>`，
  # 而反事实读数也是按 `event_id` 落库的——两个键一对，就知道这一条当时是被
  # 哪条规则挡下的，**不用加列、也不用猜时间戳**（§9.75 那条分歧是靠猜读出来的）。
  # 加字段之前落库的那些读数对不上（入站行里没有 `ambient=`），如实标出来。
  readings="$(q "SELECT to_char(occurred_at,'HH24:MI:SS') || '|' || event_id::text || '|' || shadow_decision || '|' || event_type FROM yunxi_turn_replays WHERE shadow_decision LIKE 'would%' AND event_id IS NOT NULL ORDER BY occurred_at DESC LIMIT 10")"
  if [ -n "$readings" ]; then
    inbound="$(journalctl -u kovi-bot.service --since "$since" --no-pager 2>/dev/null |
      sed -nE 's/.*Yunxi inbound: event_id=([0-9a-f-]+) .*ambient=([^ ]*) text=(.*)$/\1|\2|\3/p')"
    echo
    echo "--- 每条反事实读数 + 它当时是被哪条规则挡下的（按 event_id 精确对）---"
    printf '%s\n' "$readings" | while IFS='|' read -r at event_id decision kind; do
      line="$(printf '%s\n' "$inbound" | awk -F'|' -v id="$event_id" '$1 == id { print; exit }')"
      verdict="$(printf '%s' "$line" | cut -d'|' -f2)"
      text="$(printf '%s' "$line" | cut -d'|' -f3-)"
      [ -n "$verdict" ] || verdict="（加 ambient 字段之前落库的，对不上）"
      printf '  %s  %-18s %-18s 规则=%-26s ← %s\n' \
        "$at" "$decision" "$kind" "$verdict" "${text:-（这一行没抓到入站正文）}"
    done

    # **按规则看分歧**——这一格答的是"该先交哪一条规则"（§9.76）。
    # 逐条读数是给人看的，这张表是给决定用的：哪条规则挡下最多、其中多少条
    # 其实是"她说会开口"。规则来自入站日志的 `ambient=`，按 event_id 精确对。
    # **首选库里的那一列**（`shadow_rule`，§9.103）：它按行落盘、不会随日志轮转消失。
    # 只有老行（加列之前写的）才是空值，那时才回退到"按 event_id join 入站日志"。
    rules="$(q "SELECT event_id::text || '|' || shadow_decision || '|' || coalesce(shadow_rule, '') FROM yunxi_turn_replays WHERE shadow_decision LIKE 'would%' AND event_id IS NOT NULL")"
    echo
    echo "--- 按规则看分歧（优先用库里的 shadow_rule；老行才回退到 join 入站日志）---"
    printf '%s\n' "$rules" | awk -F'|' '
      NR == FNR { rule[$1] = $2; next }
      {
        # $3 是库里记下的规则；空 = 加列之前的老行 ⇒ 回退到日志那张表。
        key = ($3 != "") ? $3 : (($1 in rule) ? rule[$1] : "（对不上：加字段之前 / 日志已轮转）")
        total[key]++
        if ($2 == "would_speak") spoke[key]++
      }
      END {
        if (length(total) == 0) { print "  （还没有读数）"; exit }
        printf "  %-44s %5s %8s %6s\n", "规则", "读数", "会开口", "分歧"
        for (key in total)
          printf "  %-44s %5d %8d %6d\n", key, total[key], spoke[key] + 0, spoke[key] + 0
      }' <(printf '%s\n' "$inbound") -

    # **窗口内的规则分布（按条）**：入站行现在每条都带 `ambient=`（§9.78），
    # 所以这里数的是**真实条数**，不是"报了几次"（那个坑见 §9.72 第三节）。
    # `-` = 这一条没经过采样器（点名/引用/纯图片/私聊等各自另有规则）。
    echo
    echo "--- 窗口内入站行的规则分布（按条精确计数）---"
    printf '%s\n' "$inbound" | awk -F'|' '
      { total++; kind[$2]++ }
      END {
        if (total == 0) { print "  （窗口里没有入站行）"; exit }
        for (k in kind)
          printf "  %-30s %5d  %5.1f%%\n", k, kind[k], kind[k] * 100 / total;
        printf "  %-30s %5d\n", "（合计）", total;
      }' | sort -k2 -rn
  fi
else
  db_ok=0
  echo
  echo "（跳过库侧：读不到 $env_file 里的 DATABASE_URL，或远端没有 psql）"
fi

status=0
echo
if [ "$written" -gt 0 ]; then
  echo "PASS：反事实读数在写（窗口内 $written 条：would_speak $would_speak / would_stay_silent $would_silent）"
elif [ "$emitted" -gt 0 ]; then
  echo "FAIL：提问发出 $emitted 次，而读数写入 0 —— 卡在②之后。逐段对："
  printf '       模型没给答案 %s / 答案认不出来 %s / 没找到行 %s / 落库失败 %s\n' \
    "$no_answer" "$unparsed" "$lost_row" "$db_error"
  [ "$unparsed" -gt 0 ] && echo "       ↑ 认不出来占多数：先看协议正文与 max_output_tokens 是否给得出那一个词"
  [ "$no_answer" -gt 0 ] && echo "       ↑ 没给答案占多数：先看模型路由与旁路调用的超时"
  status=1
elif [ "$db_ok" -eq 1 ] && [ "$(( ${candidates_since_boot:-0} + ${attention_since_boot:-0} ))" -gt 0 ]; then
  echo "FAIL：本次进程启动以来有 $(( ${candidates_since_boot:-0} + ${attention_since_boot:-0} )) 条候选（两道门合计），而提问一次都没发出 —— 卡在①或判据上："
  echo "       ① 令牌桶没放行（看 per_hour/burst：默认 burst 1、每小时 2，30 分钟才补一个）"
  echo "       ② 或者 should_ask 根本没被走到（算出来的 event_type 与候选表对不上）"
  status=1
elif [ "$db_ok" -eq 1 ] && [ "${candidates:-0}" -gt 0 ]; then
  echo "SKIP：有 ${candidates} 条候选，但**全部早于本次进程启动**（epoch ${boot_epoch}）——"
  echo "      那一刻的进程还带着没有②这条日志的版本，判不了它"没触发"。等下一批候选再跑。"
  status=0
else
  echo "SKIP：窗口里没有候选、也没有提问记录 —— 判不了（换个更长的窗口，或等有回合时再跑）"
fi

# **晋升那一段的判定**（只在开关不是 off 时才有意义）。
#
# 判据：有分歧读数却既没补、也没跳过、也没干跑 ⇒ 链子断在一个**没说话**的地方
# ——那正是这一整段要防的症状。有跳过是有信息的（说明判据在跑），不算失败。
scope_line="$(grep -o '延后晋升：开关=[^；]*' "$log" 2>/dev/null | tail -1)"
if [ "$dry_run" -eq 0 ] && [ "$promoted" -eq 0 ] && [ "$skipped" -eq 0 ]; then
  if [ "${would_speak:-0}" -gt 0 ]; then
    echo "FAIL：有 $would_speak 条"她说会开口"的读数，而晋升那一段一条日志都没有 ——"
    echo "      既没补、也没跳过、也没干跑。开关若是 on，就是链子断在没说话的地方（§9.95 那个洞）。"
    status=1
  else
    # 开关**开着**却一条晋升日志都没有，是最容易被读成"坏了"的一种正常状态：
    # 这条链子**只为分歧而走**（`would_stay_silent` 只做链路体检、不打日志），
    # 而真机分歧率只有个位数百分比——所以先看开关，再看有没有 would_speak 读数。
    echo "SKIP：晋升那一段还没有日志 —— 两种正常解释：① 开关是 off（那时每来一条都会打一行干跑）；"
    echo "      ② 开关开着但还没有 would_speak 读数（这条链子只为分歧而走，两边都不是坏的证据）"
  fi
elif [ "$promoted" -gt 0 ] && [ "$settled" -eq 0 ]; then
  echo "PASS：已经补交出去 $promoted 条 —— **但补交的回合还没走完**："
  echo "      '补交'只是把决策权交给 Core；她到底开不开口要看 '延后晋升的回合走完了' 那一行。"
elif [ "$promoted" -eq 0 ]; then
  echo "SKIP：晋升还没补出去过（跳过 $skipped / 干跑 $dry_run）—— 判据在跑，只是没轮到够格的"
fi
[ -n "$scope_line" ] && echo "开关那一行：$scope_line"

if [ "$lost_row" -gt 0 ] || [ "$db_error" -gt 0 ]; then
  echo "注意：有 $lost_row 条按 event_id 没找到行、$db_error 条落库失败 —— 这几条读数丢了"
  status=1
fi
exit "$status"
REMOTE
