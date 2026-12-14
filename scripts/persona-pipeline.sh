#!/usr/bin/env bash
#
# 从生产语料走到"一个可评测的适配器"——把这一段已经验证过的流程固化下来。
#
#   scripts/persona-pipeline.sh export      # 拉语料（只读生产）
#   scripts/persona-pipeline.sh mine        # 挖真实上下文候选
#   PERSONA_FILE=legacy.toml scripts/persona-pipeline.sh demos  # 教师补回复（**花钱**）
#   scripts/persona-pipeline.sh split       # 按上下文分组切 train/valid/test
#   scripts/persona-pipeline.sh train  <底模> [适配器名]
#   scripts/persona-pipeline.sh eval   <底模> [适配器名]
#   scripts/persona-pipeline.sh consolidate <底模>   # §7.5 两轮巩固探针（本机、不花钱）
#   PERSONA_FILE=legacy.toml scripts/persona-pipeline.sh all <底模> [适配器名]  # 含付费调用
#
# demos 和 all 需要旧版 [prompt] 的 persona 和 system_prompt。当前 Surf 配置没有这两项。
#
# # 为什么要有这个脚本
#
# 这一整套（导出 → 挖候选 → 教师 → 切分 → 训练 → 评测）**每一轮都是现敲的**，
# 敲在 /tmp 里、跑完就没了。于是：§9.49 那次"教师 vs 她真说的"量完就不可复现；
# 每一步的参数（温度、切分种子、上下文去重口径）散在几轮对话里，
# 下一次要么重推一遍，要么记错。
#
# 把它写下来还有第二个理由：**每一步都踩过坑**，而那些坑只有写在它能被踩到的地方
# 才不会再踩一次。所以下面每个步骤旁边都注了它是被哪个坑逼出来的。
#
# # 边界
#
# - **不碰生产**：只有 `export` 读一次管理接口，其余全在本机。
# - **`demos` 花钱**：默认单采；`PIPELINE_SAMPLES=6` 才多采（§9.32：上限按 8 走）。
# - 训练/评测要仓库外那个虚拟环境（`~/models/venv`，见 §9.21）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA="${PERSONA_DATA:-$HOME/models/persona-data}"
VENV="${PERSONA_VENV:-$HOME/models/venv}"
SAMPLES="${PIPELINE_SAMPLES:-1}"     # 每条候选采几条（§9.32：上限 8）
SEED="${PIPELINE_SEED:-20260920}"
TEMPERATURE="${PIPELINE_TEMPERATURE:-0.7}"   # §9.35 量出来的可行区间

log() { printf '\n=== %s ===\n' "$*"; }
need() { [ -e "$1" ] || { echo "缺 $1${2:+（$2）}" >&2; exit 1; }; }

cmd_export() {
    need "$ROOT/server-login" "发布目标；见仓库 .gitignore 说明"
    log "拉语料（只读管理接口）"
    local host port
    host=$(grep -E '^DEPLOY_HOST=' "$ROOT/server-login" | cut -d= -f2-)
    port=$(grep -E '^DEPLOY_PORT=' "$ROOT/server-login" | cut -d= -f2- || echo 22)
    mkdir -p "$DATA"
    ssh -o ConnectTimeout=15 -o BatchMode=yes -p "$port" "$host" 'bash -s' <<'REMOTE' > "$DATA/corpus.json"
TOKEN=$(cat /home/ubuntu/kovi-bot/runtime/.yunxi-admin-token 2>/dev/null | tr -d '\n')
curl -s -m 30 -H "Authorization: Bearer $TOKEN" http://127.0.0.1:6098/api/corpus/export
REMOTE
    python3 - "$DATA" <<'PY'
import json, pathlib, sys
data = pathlib.Path(sys.argv[1])
d = json.loads((data / "corpus.json").read_text())
print("导出统计:", json.dumps(d.get("stats"), ensure_ascii=False))
lines = [l for l in (d.get("jsonl") or "").splitlines() if l.strip()]
(data / "corpus.jsonl").write_text("\n".join(lines) + "\n")
print(f"语料 {len(lines)} 条 → {data/'corpus.jsonl'}")
if d["stats"].get("exported", 0) == 0 and lines:
    raise SystemExit("一条都导不出来——先去查 corpus_export（§9.14 踩过）")
PY
}

cmd_mine() {
    need "$DATA/corpus.jsonl" "先跑 export"
    log "挖真实上下文候选"
    # 前缀认的是线上协议；取不到会**报错退出**（§9.26：那次静默输出空文件）
    cargo run -q --release -p model --bin persona-distill -- "$DATA/corpus.jsonl" > "$DATA/candidates-now.jsonl"
    wc -l < "$DATA/candidates-now.jsonl" | xargs echo "候选（去重后）:"
    # 只给**新**上下文配示范（§9.32：新语料优先配新上下文，别把老上下文乘大）
    python3 - "$DATA" <<'PY'
import json, pathlib, sys
data = pathlib.Path(sys.argv[1])
def load(name):
    p = data / name
    return [json.loads(l) for l in p.read_text().splitlines() if l.strip()] if p.exists() else []
old, new = load("candidates.jsonl"), load("candidates-now.jsonl")
key = lambda r: json.dumps(r["messages"], ensure_ascii=False)
have = {key(r) for r in old}
fresh = [r for r in new if key(r) not in have]
(data / "candidates-fresh.jsonl").write_text(
    "\n".join(json.dumps(r, ensure_ascii=False) for r in fresh) + "\n")
print(f"老候选 {len(old)}；现在 {len(new)}；**新增上下文 {len(fresh)}**")
PY
}

cmd_demos() {
    need "$DATA/candidates-fresh.jsonl" "先跑 mine"
    log "教师补回复（每条采 $SAMPLES 条，**会花钱**）"
    [ -n "${BOT_API_TOKEN:-}" ] || { echo "需要 BOT_API_TOKEN 环境变量" >&2; exit 1; }
    # `data` 角色不是合法的 OpenAI 角色（§9.49 全 422）；候选里只有 user/assistant，
    # 所以这一步没问题——真要用**真实语料**回放才需要映射。
    "$ROOT/scripts/persona-distill-teacher.py" \
        --candidates "$DATA/candidates-fresh.jsonl" \
        --out "$DATA/demos-fresh.jsonl" \
        --persona-file "${PERSONA_FILE:-$ROOT/bot.conf.toml}" \
        --samples-per-candidate "$SAMPLES"
    cat "$DATA/demos-scaled.jsonl" "$DATA/demos-fresh.jsonl" 2>/dev/null > "$DATA/demos-all.jsonl" || true
    [ -s "$DATA/demos-all.jsonl" ] || cp "$DATA/demos-fresh.jsonl" "$DATA/demos-all.jsonl"
    wc -l < "$DATA/demos-all.jsonl" | xargs echo "示范合计:"
    # **把候选集提升成「已配过示范的」**：不这样做的话，下一次 `mine` 会把
    # 同一批上下文再算成「新增」，于是 `demos` 又给它们花一遍钱。
    # 这一条是把几轮的流程并成一个脚本时才暴露出来的——手敲的时候不会注意。
    cp "$DATA/candidates-now.jsonl" "$DATA/candidates.jsonl"
    echo "已把 $(wc -l < "$DATA/candidates.jsonl") 条候选记为已配示范"
}

cmd_split() {
    need "$DATA/demos-all.jsonl" "先跑 demos"
    log "按**上下文分组**切分（不按行——同一上下文的 6 条必须整体落同一侧，§9.33）"
    rm -rf "$DATA/distill"; mkdir -p "$DATA/distill"
    python3 - "$DATA" "$SEED" <<'PY'
import collections, json, pathlib, random, sys
data, seed = pathlib.Path(sys.argv[1]), int(sys.argv[2])
rows = [json.loads(l) for l in (data / "demos-all.jsonl").read_text().splitlines() if l.strip()]
groups = collections.defaultdict(list)
for r in rows:
    groups[json.dumps(r["messages"][:-1], ensure_ascii=False)].append(r)
keys = sorted(groups); random.Random(seed).shuffle(keys)
n = len(keys); hold = max(1, n // 10)
test_k, valid_k = set(keys[:hold]), set(keys[hold:hold * 2])
out = {"train": [], "valid": [], "test": []}
for k in keys:
    out["test" if k in test_k else "valid" if k in valid_k else "train"].extend(groups[k])
for name, rs in out.items():
    (data / "distill" / f"{name}.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in rs) + "\n")
    print(f"  {name}: {len(rs)} 条")
print(f"上下文 {n} 个 → 留出 {hold} 组 test、{hold} 组 valid")
# 评测要的是"只有上下文"的形状
seen, ctx = set(), []
for r in out["test"]:
    k = json.dumps(r["messages"][:-1], ensure_ascii=False)
    if k not in seen:
        seen.add(k); ctx.append({"messages": r["messages"][:-1]})
(data / "test-contexts.jsonl").write_text(
    "\n".join(json.dumps(r, ensure_ascii=False) for r in ctx) + "\n")
print(f"留出上下文 {len(ctx)} 个 → test-contexts.jsonl")
PY
}

cmd_train() {
    local model="$1" name="${2:-adapter-$(date +%m%d-%H%M)}"
    need "$DATA/distill/train.jsonl" "先跑 split"
    log "训练 $name（底模 $model）"
    # `--max-seq-length` **不能小**：`--mask-prompt` 下窗口装不下"长上下文+回复"时，
    # 那一条没有任何参与 loss 的 token ⇒ 0/0 ⇒ **NaN**，而且与学习率无关（§9.44）。
    # 窗口开大是权宜；正解是先量样本长度分布。
    "$VENV/bin/python" -m mlx_lm lora --model "$model" --train \
        --data "$DATA/distill" --fine-tune-type lora --mask-prompt \
        --batch-size 1 --iters "${PIPELINE_ITERS:-400}" --max-seq-length "${PIPELINE_SEQ:-768}" \
        --steps-per-report 50 --steps-per-eval 100 --val-batches 16 \
        --learning-rate "${PIPELINE_LR:-2e-5}" --seed "$SEED" \
        --adapter-path "$HOME/models/$name"
    echo "适配器: $HOME/models/$name"
}

cmd_eval() {
    local model="$1" adapter="${2:-}"
    need "$DATA/test-contexts.jsonl" "先跑 split"
    log "评测（同条件：T=$TEMPERATURE，量的可见正文）"
    # `persona-eval.py` 把**测量条件**印在数字旁边（§9.39），温度是必填项。
    "$VENV/bin/python" "$ROOT/scripts/persona-eval.py" \
        --model "$model" ${adapter:+--adapter "$HOME/models/$adapter"} \
        --temperature "$TEMPERATURE" --candidates "$DATA/test-contexts.jsonl"
}

# §7.5 那两轮巩固探针。**先把判据登记好，再训**——所以顺序是
# build（写预登记 + 三个文件）→ 训 A → 在 A 之上训 B → 训对照 A800 → verdict。
#
# 为什么要训对照：主判据（A vs B）只回答"接着训会不会更好"，而 B 比 A 多训了
# 一倍步数——"更多步"与"更多数据"分不开。对照 A800 用**同一批数据**训到同样步数，
# 于是"多训就更好"这个解释可以被证伪。对照是**事后加的**，如实标着。
cmd_consolidate() {
    local model="${1:?用法: consolidate <底模>}"
    need "$DATA/candidates-timed.jsonl" "先用带时间的语料重挖一次（export 之后 mine）"
    need "$DATA/demos-all.jsonl" "先跑 demos"
    local out="$DATA/consolidate"
    log "建两批 + 探针，并写下预登记（判据先登记）"
    "$VENV/bin/python" "$ROOT/scripts/consolidate-probe.py" build \
        "$DATA/candidates-timed.jsonl" "$DATA/demos-all.jsonl" "$out"
    local common=(--model "$model" --fine-tune-type lora --mask-prompt --batch-size 1
        --max-seq-length "${PIPELINE_SEQ:-768}" --learning-rate "${PIPELINE_LR:-2e-5}"
        --seed "$SEED" --val-batches 8)
    log "第一轮：批 A"
    "$VENV/bin/python" -m mlx_lm lora "${common[@]}" --train --test \
        --data "$out/a" --iters "${PIPELINE_ITERS:-400}" --steps-per-report 100 \
        --adapter-path "$HOME/models/consolidate-a" 2>&1 | tee /tmp/consolidate-a.log | grep -E "Test loss"
    log "第二轮：在 A 之上继续训批 B"
    "$VENV/bin/python" -m mlx_lm lora "${common[@]}" --train --test \
        --data "$out/b" --iters "${PIPELINE_ITERS:-400}" --steps-per-report 100 \
        --resume-adapter-file "$HOME/models/consolidate-a/adapters.safetensors" \
        --adapter-path "$HOME/models/consolidate-b" 2>&1 | tee /tmp/consolidate-b.log | grep -E "Test loss"
    log "对照：只用批 A，训到同样的总步数"
    "$VENV/bin/python" -m mlx_lm lora "${common[@]}" --train --test \
        --data "$out/a" --iters "$(( ${PIPELINE_ITERS:-400} * 2 ))" \
        --steps-per-report 200 --adapter-path "$HOME/models/consolidate-a800" \
        2>&1 | tee /tmp/consolidate-a800.log | grep -E "Test loss"
    local a b c
    a=$(grep -o 'Test loss [0-9.]*' /tmp/consolidate-a.log | tail -1 | cut -d' ' -f3)
    b=$(grep -o 'Test loss [0-9.]*' /tmp/consolidate-b.log | tail -1 | cut -d' ' -f3)
    c=$(grep -o 'Test loss [0-9.]*' /tmp/consolidate-a800.log | tail -1 | cut -d' ' -f3)
    log "判据（预登记在 $out/pre-registration.json）"
    "$VENV/bin/python" "$ROOT/scripts/consolidate-probe.py" verdict \
        "$out/pre-registration.json" "$a" "$b"
    echo "[对照，事后加的] A800=$c：用同一批数据训到同样步数"
}

case "${1:-}" in
    export) cmd_export ;;
    mine)   cmd_mine ;;
    demos)  cmd_demos ;;
    split)  cmd_split ;;
    consolidate) cmd_consolidate "${2:?用法: consolidate <底模>}" ;;
    train)  cmd_train "${2:?用法: train <底模> [适配器名]}" "${3:-}" ;;
    eval)   cmd_eval  "${2:?用法: eval <底模> [适配器名]}" "${3:-}" ;;
    all)
        cmd_export; cmd_mine; cmd_demos; cmd_split
        cmd_train "${2:?用法: all <底模> [适配器名]}" "${3:-}"
        cmd_eval  "$2" "${3:-}"
        ;;
    *) sed -n '2,20p' "${BASH_SOURCE[0]}"; exit 2 ;;
esac
