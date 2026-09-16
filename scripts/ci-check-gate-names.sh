#!/usr/bin/env bash
#
# 核对 CI 门禁里的每个测试名都真实存在。
#
# 为什么需要它：`.github/workflows/ci.yml` 用 `ci-assert-tests-ran.sh` 断言"这条测试
# 真的跑了"。测试被删/改名而门禁没跟着改时，CI 会在那个 job 上红——但如果漏改的是
# **列表块的最后一行**，靠"grep 名字里带反斜杠"这种正则去人工核对会**整条漏掉**
# （2026-09-16 真发生过：`memory::tests::normalized_postgres_storage_round_trips`
# 在 `for test in \` 块的末尾，那一行没有反斜杠，于是它既不在核对清单里、也不在
# 修复清单里，直到 CI 报红）。
#
# 这个脚本同时覆盖两种写法并按 YAML 折叠语义展开，避免再犯同一个错。
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

python3 - <<'PY'
import re, subprocess, sys
from pathlib import Path

ci = Path(".github/workflows/ci.yml").read_text(encoding="utf-8")
lines = ci.split("\n")
roots = ["plugins/model/src", "plugins/model/tests", "crates", "apps"]

def fn_exists(fn):
    return any(
        subprocess.run(
            ["grep", "-rq", f"fn {fn}(", "--include=*.rs", root],
            capture_output=True,
        ).returncode == 0
        for root in roots
    )

# 写法一：内联 `ci-assert-tests-ran.sh <name>`
inline = set(re.findall(r"ci-assert-tests-ran\.sh\s+([A-Za-z0-9_:]+)", " ".join(lines)))

# 写法二：`for test in \` 列表，每行一个名字（行尾可有可无反斜杠）
listed, in_loop = set(), False
for ln in lines:
    if re.search(r"for test in \\?\s*$", ln):
        in_loop = True
        continue
    if in_loop:
        if re.match(r"^\s+do\s*$", ln):
            in_loop = False
            continue
        m = re.match(r"^\s+([A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)+)\s*\\?\s*$", ln)
        if m:
            listed.add(m.group(1))

names = sorted(inline | listed)
missing = [n for n in names if not fn_exists(n.split("::")[-1])]
print(f"CI 门禁测试 {len(names)} 条（内联 {len(inline)} + 列表 {len(listed)}）")
if missing:
    print("\n以下门禁指向了不存在的测试（改动测试后忘了改 CI？）：", file=sys.stderr)
    for n in missing:
        print(f"  {n}", file=sys.stderr)
    sys.exit(1)
print("全部存在。")
PY
