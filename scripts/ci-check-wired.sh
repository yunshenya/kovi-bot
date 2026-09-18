#!/usr/bin/env bash
# 「声明了但没接线」的基线门禁。
#
# 背景：2026-09-18 的 yunxi-core 全量评审发现，126 条 finding 里最主导的一类不是逻辑错，
# 而是「机制存在、文档齐、测试绿、但没有生产者或没有读者」——ExpressionBrief 零读者、
# SelfBelief 零生产者、CheckIn 零生产者、IntrinsicModelBackend 生产零构造……约 24 条。
# 而工具链完全看不见它：fmt 干净、clippy 干净、653+1261 条测试全绿。
#
# 这个脚本把**当前已知的未接线清单冻结成基线**：以后只许变少，不许变多。
# 新增一条就红，修掉一条就从基线删一行。
#
# ## 它抓什么、不抓什么（别把它当万能）
#
# - **抓**：整个公开项在定义文件之外**一次都没被引用**（"整块没人用"）。
# - **不抓**：被引用了但没被**消费**（ExpressionBrief 在 runtime 里只被用来判"在不在"，
#   有引用、无消费者——这一格靠这个脚本看不见，得靠人读）。
#   "有引用"不等于"接线了"，这是本脚本的已知盲区。
# - 引用计数**不区分生产与测试**：只要有引用就算"接线"。这是刻意的保守选择——
#   宁可漏报也不误报，否则基线里会塞满噪音、没人再看它。
#
# 用法：
#   ./scripts/ci-check-wired.sh              # 与基线比对，新增未接线项则退出码 1
#   ./scripts/ci-check-wired.sh --update     # 重新生成基线（只应在确实修完之后用）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE="$ROOT/crates/yunxi-core/src"
BASELINE="$ROOT/scripts/wired-baseline.txt"

python3 - "$ROOT" "$CORE" "$BASELINE" "${1:-}" <<'PY'
import os, re, sys, pathlib

root, core, baseline_path, mode = sys.argv[1], sys.argv[2], sys.argv[3], (sys.argv[4] if len(sys.argv) > 4 else "")

def rust_files(base):
    for dirpath, _, names in os.walk(base):
        for name in names:
            if name.endswith(".rs"):
                yield os.path.join(dirpath, name)

# 定义点：只看 crate 根能导出的那些（pub 项）。私有项由 rustc 的 dead_code 管，不归这里。
# 只抓「机制」：函数与类型。**不抓 `const` / `static`**——`pub const MAX_*` 这类上限常量
# 天然只在自己文件里用（对外是为了让人看见这个上限存在），把它们算进来会让基线塞满噪音。
DEF = re.compile(r"^\s*pub (?:async )?(fn|struct|enum|trait|type) ([A-Za-z_][A-Za-z_0-9]*)")
defining = {}          # name -> (kind, relpath)
for path in rust_files(core):
    rel = os.path.relpath(path, root)
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            match = DEF.match(line)
            if match:
                defining.setdefault(match.group(2), (match.group(1), rel))

# 引用计数：整个仓库（含宿主与 CLI），**排除定义文件本身**。
corpus = []
for base in (os.path.join(root, "crates"), os.path.join(root, "plugins"), os.path.join(root, "apps")):
    for path in rust_files(base):
        with open(path, encoding="utf-8", errors="replace") as handle:
            # **剥掉行注释再计数**：注释里提到一个名字不算"接线了"。
            # （2026-09-18 真踩到：宿主的一句说明里写了 `observe_self_belief`，
            # 门禁于是误报 `[FIXED]`——那条路其实还没有调用者。）
            body = "\n".join(
                line.split("//", 1)[0] for line in handle.read().split("\n")
            )
            corpus.append((os.path.relpath(path, root), body))

unwired = []
for name, (kind, rel) in sorted(defining.items()):
    if len(name) < 4:            # 太短的名字（如 `new`）计数没有意义
        continue
    pattern = re.compile(r"\b" + re.escape(name) + r"\b")
    hits = sum(1 for path, text in corpus if path != rel and pattern.search(text))
    if hits == 0:
        unwired.append(f"{kind} {name} @ {rel}")

# runtime 现在是目录模块（`runtime/mod.rs` + `runtime/invariants.rs`），但将来还可能再拆。
# 所以这里**按目录聚合**而不是写死一个文件名：找不到就报错退出，不要静默把计数当成 0
# ——那会让这条基线悄悄失效。（2026-09-18 第 4 项搬运时真被这个写死的路径打断过。）
runtime_dir = os.path.join(core, "runtime")
runtime_files = sorted(rust_files(runtime_dir)) if os.path.isdir(runtime_dir) else [os.path.join(core, "runtime.rs")]
runtime_files = [path for path in runtime_files if os.path.exists(path)]
if not runtime_files:
    print("找不到 runtime 模块源码，基线计数无法进行", file=sys.stderr)
    sys.exit(2)
runtime_lines = []
for path in runtime_files:
    with open(path, encoding="utf-8") as handle:
        runtime_lines.extend(handle.read().split("\n"))
    runtime_lines.append("")
tests_at = next((i for i, line in enumerate(runtime_lines) if line.startswith("mod tests")), len(runtime_lines))
now_count = sum(line.count("Utc::now()") for line in runtime_lines[:tests_at])

current = sorted(unwired) + [f"Utc::now() in runtime.rs production = {now_count}"]

def preserved_rationale(path):
    """旧基线顶部的手写说明块，原样保留。

    门禁的第二条出路是"在 wired-baseline.txt 里显式记一笔它为什么可以留着"——
    那么 `--update` 就不能把它吃掉（2026-09-18 真吃过一次：8 行理由变 2 行）。
    条目修掉之后，解释那一条的注释要人来删：宁可留一句过期的理由，也不要静默丢掉"为什么"。
    """
    if not os.path.exists(path):
        return []
    kept = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            if line.startswith("#"):
                kept.append(line.rstrip("\n"))
            elif not line.strip() and kept:
                continue
            else:
                break
    return kept


if mode == "--update":
    header = preserved_rationale(baseline_path) or [
        "# 「声明了但没接线」基线（scripts/ci-check-wired.sh 生成）。",
        "# 规则：新增条目 = CI 红；修掉一条就删掉对应行。见脚本头部说明与盲区。",
    ]
    pathlib.Path(baseline_path).write_text(
        "\n".join(header) + "\n" + "\n".join(current) + "\n", encoding="utf-8")
    print(f"基线已写入 {baseline_path}（{len(unwired)} 条未接线 + 1 条计数，保留 {len(header)} 行说明）")
    sys.exit(0)

baseline = set()
if os.path.exists(baseline_path):
    with open(baseline_path, encoding="utf-8") as handle:
        baseline = {line.strip() for line in handle if line.strip() and not line.startswith("#")}

added = [item for item in current if item not in baseline]
gone = [item for item in baseline if item not in set(current)]

for item in added:
    kind = item.split(" ", 1)[0]
    if kind == "Utc::now()":
        print(f"[NEW] {item}", file=sys.stderr)
    else:
        print(f"[NEW] 新出现一个没人引用的公开项：{item}", file=sys.stderr)
for item in gone:
    print(f"[FIXED] 已不在基线里，请从 wired-baseline.txt 删掉这一行：{item}")

if added:
    print("", file=sys.stderr)
    print("这不是「必须修」，是「不许再多」：要么把它接上，要么从公开面撤下来（改回私有），", file=sys.stderr)
    print("要么在 wired-baseline.txt 里显式记一笔它为什么可以留着。", file=sys.stderr)
    sys.exit(1)

print(f"未接线基线未增长（基线 {len(baseline)} 条，当前 {len(current)} 条）")
PY
