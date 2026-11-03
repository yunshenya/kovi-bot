#!/usr/bin/env bash
# 每日自我维护回合：只修有证据的具体问题；没有就 finish，不为了改而改。
#
# 由 kovi-workshop-review.timer 触发；默认通过门禁后自部署（B：无人工审批）。
# 手动诊断（不改代码、不部署）：
#   KOVI_SELF_REVIEW_DIAGNOSE=1 scripts/workshop/self-review.sh
set -euo pipefail
ROOT="/home/ubuntu/kovi-bot"
RUNNER="$ROOT/workshop/run-host.sh"
LOCK="$ROOT/workshop/review.lock"
[ -x "$RUNNER" ] || { echo "缺少 $RUNNER" >&2; exit 1; }

mkdir -p "$ROOT/workshop"
exec 9>"$LOCK"
flock -n 9 || { echo "[self-review] 已有回合在跑，跳过"; exit 0; }

diagnose=0
[ "${KOVI_SELF_REVIEW_DIAGNOSE:-0}" = "1" ] && diagnose=1

task="$(cat <<'PROMPT'
你是芸汐的每日自我维护回合，不是聊天回合。目标：只修一个**有证据、可复现**的问题。

步骤：
1. 读最近 24 小时的运行证据：`journalctl -u kovi-bot.service --since '24 hours ago' --no-pager`
   里的 ERROR/WARN；`/home/ubuntu/kovi-bot/workshop/runs` 里最近失败的门禁日志；
   当前代码对应文件。不要读/输出任何密钥。
2. 只挑一个具体问题：能说清"什么输入/什么条件 → 现在错在哪 → 期望怎样"。
   必须有对应测试能在修复前失败（新增或既有）。不要做纯风格重构、不要 speculative 改动。
3. 做最小修复，跑 `cargo fmt`、针对该 crate 的测试；外层还会跑全量 clippy/test。
4. 如果最近 24 小时没有值得修的具体问题，或问题无法在 30 分钟内验证，直接 finish，
   说明"本轮不改"，不要为了有产出而改代码。

预算：最多 12 次工具调用；用 `rg`/`journalctl | rg` 批量取证；到第 10 次必须
决定"改"还是"不改"，然后 finish。

禁止：改生产配置/密钥；破坏性数据库操作；改部署 supervisor；大规模重构。
PROMPT
)"
if [ "$diagnose" -eq 1 ]; then
  task="$task

【本次为诊断模式】只读、不改文件、不部署；最后 finish 给出你看到的具体问题清单与证据。"
  exec "$RUNNER" --task "$task" --minutes 20 --max-rounds 20 --no-deploy
else
  exec "$RUNNER" --task "$task" --minutes 40 --max-rounds 32
fi
