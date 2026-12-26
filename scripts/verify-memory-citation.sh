#!/usr/bin/env bash
#
# 第 4 步验收的另一半：**引用可训练** —— 她真的用上注入的记忆了吗？
#
# # 为什么必须带对照
#
# 一轮注入 **33 条**记忆（§9.124 真机读数）。随便一段闲聊回复都可能恰好与其中某一条
# 共享字串，于是"重叠率"看起来会很漂亮，却什么也不说明——§9.113 已经栽过一次
# （3-gram 代理 25/25 全命中）。
#
# 所以每一轮都**自带对照**：
#
#   观测 = 这一轮的回复 × **这一轮注入的 33 条**
#   对照 = 同一轮回复     × **另一轮注入的 33 条**
#
# 判据只有一句：**观测显著高于对照，才叫"用上了"**；两者相当 ⇒ 那只是常用字串。
# 这样就不依赖任何绝对阈值（"重叠率 > x%"那种阈值在这里没有意义）。
#
# # 特征词怎么选
#
# 只留**区分度**高的字串：回复里的中文 3-gram 中，在记忆库里出现次数 ≤ 3 的那些
# （人名、数字、专名的形状）。高频字串（"一个人""今天"）一律排除——它们正是
# §9.113 那个代理为什么会全命中的原因。
#
# # 出标签（第 4 步路线图的入口，§9.128）
#
# `--emit-labels <文件>` 会把逐条判定追加成 TSV：
#
#   turn_id <TAB> memory_id <TAB> used <TAB> 来源
#
# 其中 `used=1` 只给"该轮自己那批"里命中特征词的记忆；`used=0` 只给**对照那批**里
# 命中同一批特征词的记忆（同形状、但没有"这一轮"的关系 ⇒ 天然负样本）。
# 两者都来自同一条判据，所以正负样本的口径是一致的。
#
# **只写不透明键**（turn_id / memory_id）与 0/1，**不写任何正文**：
# 语料与记忆正文都留在库里，标签文件可以随便放。
#
# 用法: scripts/verify-memory-citation.sh [轮数] [窗口] [--emit-labels <文件>]
set -euo pipefail

turns="${1:-8}"
window="${2:-24 hours}"

# **自检**：用夹具把这条路径**每次都跑一遍**。
#
# 为什么要有它：§9.130/§9.131 两轮的经历——这条路径在真机上"有注入键 + 有语料回复"的
# 轮次攒够之前**永远跑不到**，于是两个 bug（Python 3.10 的注解、`set -e` 静默退出）
# 藏了很久。夹具能让它跑到，而"每次 CI 都跑"才能让它**不再退化**。
#
# 判据是**夹具设计时就定好的数**（不是"跑完看看输出"）：两轮、观测 2、对照 0、
# 标签 2 行（正 2 / 负 0）。改坏了这里就红。
if [ "${1:-}" = "--self-test" ]; then
  self_db="${KOVI_SELFTEST_DB:-kovi_citation_selftest_$$}"
  [[ "$self_db" =~ ^[a-z_][a-z_0-9]{0,62}$ ]] || { echo "无效的自检库名" >&2; exit 2; }
  # **一切都走 `DATABASE_URL`，并且用 SQL 建库而不是 `createdb`**。
  #
  # 为什么：第一版用 `createdb`（不带参数），CI 上它连的是 **Unix socket**
  # `/var/run/postgresql/.s.PGSQL.5432`，而 service 容器在 **TCP** 上监听 ⇒
  # `No such file or directory`（2026-09-23 那次 CI 红就是这个，红得很好：它验的正是
  # "自检能不能在 CI 里建库"）。`DATABASE_URL` 两端都有（CI 给 `kovi_test`，
  # 本机给了开发库），拿它当管理连接最稳。
  admin_url="${DATABASE_URL:-postgresql://$(whoami)@127.0.0.1:5432/postgres}"
  self_url="${admin_url%/*}/$self_db"
  psql -X "$admin_url" -v ON_ERROR_STOP=1 -q -c "CREATE DATABASE $self_db" \
    || { echo "自检需要能建库的连接和空闲库名" >&2; exit 2; }
  if [ "${KOVI_KEEP_SELFTEST_DB:-0}" = 1 ]; then
    echo "[ci] 保留本次自检库 $self_db"
  else
    trap 'psql -X "$admin_url" -v ON_ERROR_STOP=1 -q -c "DROP DATABASE $self_db" >/dev/null || exit 1' EXIT
  fi
  psql "$self_url" -q -v ON_ERROR_STOP=1 <<'FIXTURE'
create table yunxi_wire_audits (occurred_at timestamptz, event_id uuid, memory_ids uuid[]);
create table yunxi_dialogue_samples (turn_id text, reply text, occurred_at timestamptz);
create table yunxi_memories (id uuid, content text);
insert into yunxi_memories (id, content) values
 ('11111111-1111-1111-1111-111111111111', '小明住在城南，家里养了两只猫'),
 ('22222222-2222-2222-2222-222222222222', '他上周说想换工作'),
 ('33333333-3333-3333-3333-333333333333', '今天天气不错，适合出门'),
 ('44444444-4444-4444-4444-444444444444', '小明也在我家楼下等过她');
insert into yunxi_wire_audits (occurred_at, event_id, memory_ids) values
 (now() - interval '2 minutes', 'aaaaaaaa-0000-0000-0000-000000000001',
  array['11111111-1111-1111-1111-111111111111'::uuid, '22222222-2222-2222-2222-222222222222'::uuid]),
 (now() - interval '1 minute', 'aaaaaaaa-0000-0000-0000-000000000002',
  array['33333333-3333-3333-3333-333333333333'::uuid, '44444444-4444-4444-4444-444444444444'::uuid]);
insert into yunxi_dialogue_samples (turn_id, reply, occurred_at) values
 ('aaaaaaaa-0000-0000-0000-000000000002', '今天天气不错，我一会儿出门走走', now() - interval '1 minute'),
 ('aaaaaaaa-0000-0000-0000-000000000001', '小明上周不是说要换工作吗，怎么又搬家', now() - interval '2 minutes');
FIXTURE
  labels="$(mktemp)"
  out="$(KOVI_VERIFY_DATABASE_URL="$self_url" \
        bash "$0" 8 "24 hours" --emit-labels "$labels" 2>&1)"
  echo "$out"
  ok=1
  grep -q '合计：观测 2 条命中 / 对照 0 条命中' <<< "$out" || { echo "✗ 观测/对照的数不对（夹具设计值是 2/0）"; ok=0; }
  grep -q '正 2 / 负 0' <<< "$out" || { echo "✗ 标签数不对（设计值是正 2 / 负 0）"; ok=0; }
  [ "$(wc -l < "$labels")" -eq 2 ] || { echo "✗ 标签文件行数不是 2"; ok=0; }
  rm -f "$labels"
  [ "$ok" -eq 1 ] && echo "自检通过：这条路径跑得通，且数是对的。" || { echo "自检失败。" >&2; exit 1; }
  exit 0
fi

labels_path=""
fetch_err=""
if [ "${3:-}" = "--emit-labels" ]; then
  labels_path="${4:?--emit-labels 需要一个文件路径}"
fi

host="${KOVI_VERIFY_HOST:-}"
port="${KOVI_VERIFY_PORT:-22}"
config_file="$(dirname "${BASH_SOURCE[0]}")/../server-login"
if [ -z "$host" ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
  host="${DEPLOY_HOST:-}"
  port="${KOVI_VERIFY_PORT:-${DEPLOY_PORT:-22}}"
fi
# **直连模式不需要主机**（`KOVI_VERIFY_DATABASE_URL` 设了就用它）——CI 上既没有
# `server-login` 也没有 `KOVI_VERIFY_HOST`，而自检的内层调用正是直连模式：
# 第一版在这里被主机检查拦住（CI trace 里 `out='没有目标主机…'`），
# 而它偏偏还"通过"了（见下面 ci.yml 里 pipefail 那条注释）。
if [ -z "$host" ] && [ -z "${KOVI_VERIFY_DATABASE_URL:-}" ]; then
  echo "没有目标主机：设置 KOVI_VERIFY_HOST，或在仓库根放 server-login" >&2
  exit 2
fi

# 取数：每一轮一行 JSON —— {turn, reply, own:[记忆正文…]}。
# 只取**有键、有语料回复**的轮；`turn_id = event_id::text` 是 §9.124 验过的 join。
sql=$(cat <<SQL
SELECT json_build_object(
         'turn', a.event_id::text,
         'at', to_char(a.occurred_at, 'MM-DD HH24:MI'),
         'reply', d.reply,
         'own', (SELECT coalesce(json_agg(m.content), '[]'::json)
                   FROM yunxi_memories m
                  WHERE m.id = ANY(a.memory_ids)),
         -- 出标签要用**键**（不透明，可落盘）；正文只用于算特征词。
         'own_ids', (SELECT coalesce(json_agg(json_build_array(m.id::text, m.content)), '[]'::json)
                       FROM yunxi_memories m
                      WHERE m.id = ANY(a.memory_ids))
       )::text
  FROM yunxi_wire_audits a
  JOIN yunxi_dialogue_samples d ON d.turn_id = a.event_id::text
 WHERE a.occurred_at > now() - interval '$window'
   AND a.memory_ids <> '{}'
   AND d.reply <> ''
 ORDER BY a.occurred_at DESC
 LIMIT $turns;
SQL
)

# **两条取数路径，整段写开、不做位置切片**（§9.130 的教训：那段嵌套引号里切一刀，
# 切到了远端命令**里面**的一个 `2>/dev/null)"`，剩下半个字符串）。
#
# ① 直连：`KOVI_VERIFY_DATABASE_URL` 设了就用它 —— 这条是为了能用**夹具**把
#    "出标签"那条路径跑通（只有 1 轮真机数据时它永远跑不到，而"写好了但没跑过"
#    正是这条线反复猎的那一类）；
# ② 否则走 ssh：远端只做一件事——取出 `DATABASE_URL` 再执行同一条 SQL。
if [ -n "${KOVI_VERIFY_DATABASE_URL:-}" ]; then
  # `|| true`：取数失败要走到下面的守门去**说清楚**，而不是被 `set -e` 静默掐掉
  # （这一条也是上一轮空输出查了半天才发现的形状）。
  fetch_err="$(psql "$KOVI_VERIFY_DATABASE_URL" -At -c "$sql" 2>&1 >/dev/null || true)"
  rows="$(psql "$KOVI_VERIFY_DATABASE_URL" -At -c "$sql" 2>/dev/null || true)"
else
  # **远端只做一件事：取出 DATABASE_URL，然后把同一条 SQL 从 stdin 喂给 psql。**
  #
  # 第一版写成 `ssh … bash -s -- "$sql" <<< "$remote_cmd"`（把远端脚本走 here-string、
  # SQL 走位置参数）——**它在真机上静默失效**：返回空、被 `2>/dev/null` 吞掉，
  # 于是脚本一直说"窗口里没有轮次"，而库里明明有（2026-09-23 复现：直接跑同一条 SQL
  # 出两行）。夹具走直连那条路，所以看不出这个坏。
  # 现在改成最朴素的一种：`psql -f -` 从 stdin 读 SQL。
  fetch_err="$(printf '%s' "$sql" | ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" \
    'DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d "\""); psql "$DB" -At -f -' 2>&1 >/dev/null || true)"
  rows="$(printf '%s' "$sql" | ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" \
    'DB=$(sudo grep -h -m1 "^DATABASE_URL=" "$(readlink -f /home/ubuntu/kovi-bot/current)/.env" | cut -d= -f2- | tr -d "\""); psql "$DB" -At -f -' 2>/dev/null || true)"
fi

if [ -z "$rows" ]; then
  # **空就必须说话**：§9.140 那个静默失效（取数返回空、错误被 `2>/dev/null` 吞掉）
  # 让脚本整整几轮都在说"没有数据"，而库里明明有。所以这里把取数的 stderr 也带出来，
  # 并且**默认不去猜原因**——是"真没有"还是"取数坏了"，由下面这两行让人自己看一眼。
  echo "窗口 $window 里没有'有注入键 + 有语料回复'的轮次。" >&2
  if [ -n "$fetch_err" ]; then
    echo "取数的 stderr（非空 ⇒ **先怀疑取数，而不是数据**）：" >&2
    printf '%s\n' "$fetch_err" | tail -5 >&2
  else
    echo "（取数没有报错 ⇒ 更像"库里确实还没有这样的轮次"）" >&2
  fi
  exit 1
fi

# 算观测与对照（Python 里做：需要词频，SQL 做不干净）。
KOVI_ROWS="$rows" KOVI_LABELS="$labels_path" python3 - <<'PY'
import json, os, re, sys
from collections import Counter

rows = [json.loads(line) for line in os.environ["KOVI_ROWS"].splitlines() if line.strip()]
if len(rows) < 2:
    print(f"只有 {len(rows)} 轮，凑不出对照——至少要有两轮。")
    sys.exit(1)

def grams(text: str) -> set[str]:
    """中文 3-gram（跳过 ASCII：英文/数字另算）。"""
    out = set()
    for run in re.findall(r"[\u4e00-\u9fff]+", text):
        for i in range(len(run) - 2):
            out.add(run[i:i + 3])
    return out

# 词频：用**所有轮次注入的记忆**当样本，出现 ≤3 次的才算"有区分度"。
freq = Counter()
for row in rows:
    for content in row["own"]:
        freq.update(grams(content))

def distinctive(text: str) -> set[str]:
    return {g for g in grams(text) if freq[g] <= 3}

def hits(reply_grams: set[str], memories: list[str]) -> int:
    """这些记忆里，有多少条含有回复的特征字串。"""
    n = 0
    for content in memories:
        if reply_grams & grams(content):
            n += 1
    return n

print(f"{'轮次':<14}{'回复字数':>8}{'特征词':>7}{'观测命中':>9}{'对照命中':>9}   判定")
obs_total = ctrl_total = 0
for i, row in enumerate(rows):
    # 对照用的是**下一轮**注入的那批（不是自己那批）。
    control = rows[(i + 1) % len(rows)]["own"]
    mine = distinctive(row["reply"])
    obs = hits(mine, row["own"])
    ctrl = hits(mine, control)
    obs_total += obs
    ctrl_total += ctrl
    verdict = "↑ 高于对照" if obs > ctrl else ("= 与对照相当" if obs == ctrl else "↓ 低于对照")
    print(f"{row['at']:<14}{len(row['reply']):>8}{len(mine):>7}{obs:>9}{ctrl:>9}   {verdict}")

print()
print(f"合计：观测 {obs_total} 条命中 / 对照 {ctrl_total} 条命中（{len(rows)} 轮）")

# **出标签**（§9.128 那条慢路的入口）：逐条记忆给 0/1。
labels_path = os.environ.get("KOVI_LABELS", "")
if labels_path:
    written = positives = negatives = 0
    with open(labels_path, "a", encoding="utf-8") as handle:
        for i, row in enumerate(rows):
            control = rows[(i + 1) % len(rows)]["own"]
            mine = distinctive(row["reply"])
            for mid, content, source in (
                *[(mid, content, "own") for mid, content in row["own_ids"]],
                *[(mid, content, "control") for mid, content in rows[(i + 1) % len(rows)]["own_ids"]],
            ):
                hit = 1 if (mine & grams(content)) else 0
                # 只看"命中且属于该轮自己那批"当正样本；命中且属于对照那批当负样本。
                if source == "own" and hit:
                    used, positives = 1, positives + 1
                elif source == "control" and hit:
                    used, negatives = 0, negatives + 1
                else:
                    continue
                handle.write(f"{row['turn']}\t{mid}\t{used}\t{source}\n")
                written += 1
    print(f"标签已追加：{written} 行（正 {positives} / 负 {negatives}）→ {labels_path}")

# **判读要按样本量说话**：4 轮里 2 比 1 是噪声（第一次真机跑就是这个数），
# 而原来的文案会直接说"有证据说明她用上了"——那是**过度声称**。
n = len(rows)
if n < 20:
    print(f"判读：样本 {n} 轮——**太小，不下结论**（现读数：观测 {obs_total} / 对照 {ctrl_total}）。")
    print("     要能说话，至少需要几十轮；在那之前这一格只是'管道通了'的证据。")
elif obs_total > ctrl_total * 2:
    print(f"判读：观测 {obs_total} 明显高于对照 {ctrl_total}（{n} 轮）⇒ 支持'她用上了注入的记忆'。")
elif obs_total > ctrl_total:
    print(f"判读：观测 {obs_total} 略高于对照 {ctrl_total}（{n} 轮）⇒ 方向对，但还不够强。")
else:
    print(f"判读：观测 {obs_total} 不高于对照 {ctrl_total}（{n} 轮）⇒ 目前只能说'共享的是常用字串'。")
PY
