#!/usr/bin/env bash
#
# 核对 CI 门禁里的每个测试名都真实存在。
#
# 为什么需要它：`.github/workflows/ci.yml` 用 `ci-assert-tests-ran.sh` 断言"这条测试
# 真的跑了"。测试被删/改名而门禁没跟着改时，CI 会在那个 job 上红。
#
# 2026-09-16 真出过一次：`memory::tests::normalized_postgres_storage_round_trips`
# 在 `for test in \` 列表块的**最后一行**（没有行尾反斜杠），于是人工核对用的正则
# 整条漏掉了它——既不在核对清单里、也不在修复清单里，直到 CI 报红才发现。
#
# **判据交给工具链，不靠正则猜模块树。** 我先试过用正则去模拟 Rust 的模块解析
# （`mod x;` vs `mod x { }`、`x.rs` vs `x/mod.rs`），连写三版都在两个方向上出错：
# 一度把全部有效门禁判成失效，又对真正的失效门禁放行。`cargo test -- --list` 才是
# "这个名字存在吗"的权威答案——它由编译器自己产出，不可能猜错。
#
# 因此本脚本做两件事：
#   1. 解析 ci.yml 取出全部门禁名（内联写法 + `for test in \` 列表块，
#      行尾有无反斜杠都认——这正是当初漏掉那条的原因）；
#   2. 对每个 target 跑一次 `cargo test -- --list`，逐条断言名字真的在列表里。
#
# **范围假设**：现在所有门禁都指向 `model` crate 的测试（lib 单测 + 那个黑盒
# integration target）。脚本因此只查 `-p model`。将来若有门禁指向别的 crate，
# 这里会误报"缺失"——所以下面有一条显式守卫：出现别的包的测试名就**报错退出**，
# 要求先扩展这个脚本，而不是让人去怀疑那条新门禁。
#
# 用法：scripts/ci-check-gate-names.sh   （退出码 1 = 有门禁指向不存在的测试）
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

NAMES_FILE="$(mktemp)"
LIST_CACHE="$(mktemp -d)"
trap 'rm -f "$NAMES_FILE"; rm -rf "$LIST_CACHE"' EXIT

# ---- 1) 从 ci.yml 取出门禁名（两种写法）----
python3 - >"$NAMES_FILE" <<'PY'
import re
from pathlib import Path

lines = Path(".github/workflows/ci.yml").read_text(encoding="utf-8").split("\n")

# 写法一：内联 `ci-assert-tests-ran.sh <name>`
inline = set(re.findall(r"ci-assert-tests-ran\.sh\s+([A-Za-z0-9_:]+)", " ".join(lines)))

# 写法二：`for test in \` 列表块，每行一个名字（行尾反斜杠可有可无）
listed = set()
in_loop = False
for line in lines:
    if re.search(r"for test in \\?\s*$", line):
        in_loop = True
        continue
    if in_loop:
        if re.match(r"^\s+do\s*$", line):
            in_loop = False
            continue
        match = re.match(r"^\s+([A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)+)\s*\\?\s*$", line)
        if match:
            listed.add(match.group(1))

for name in sorted(inline | listed):
    print(name)
PY

total=$(wc -l <"$NAMES_FILE" | tr -d ' ')
if [ "$total" -eq 0 ]; then
  echo "错误: 没从 ci.yml 里解析出任何门禁名（解析逻辑要跟着 ci.yml 的写法更新）。" >&2
  exit 1
fi
echo "CI 门禁测试 ${total} 条，逐条向 cargo 核对…"

# ---- 2) 逐条核对 ----
missing=0
while IFS= read -r name; do
  [ -z "$name" ] && continue

  # 范围守卫：门禁都在 model crate 里。出现别的包的名字时不要猜，直接报错——
  # 那是"脚本该扩展了"，不是"门禁写错了"。
  case "$name" in
    admin::*|agent_runs::*|agent_runtime::*|agent_tasks::*|memories::*|memory::*|model::*|mood_system::*|proactive_chat::*|qq_call::*|redis_store::*|reminders::*|sticker_library::*|sticker_memory::*|topic_generator::*|yunxi::*|redis_runtime_store_round_trips_through_the_black_box_api) ;;
    *)
      echo "错误: 门禁 \"$name\" 不在本脚本已知的 model crate 命名空间里。" >&2
      echo "      若它确实属于 model：把前缀加进上面的 case；若属于别的 crate：脚本要扩展。" >&2
      exit 1
      ;;
  esac

  # 黑盒测试住在独立 test target 里，不在 --lib。
  if [ "$name" = "redis_runtime_store_round_trips_through_the_black_box_api" ]; then
    target_opts=(--test boundary_integration --features integration-tests)
  else
    target_opts=(--lib)
  fi

  # 按 target 缓存列表：同一 target 只跑一次 --list，不重复编译。
  cache_key="$(printf '%s' "${target_opts[*]}" | tr ' ' '_')"
  cache_file="$LIST_CACHE/${cache_key}.txt"
  if [ ! -f "$cache_file" ]; then
    cargo test -p model "${target_opts[@]}" --locked -- --list 2>/dev/null \
      | sed -n 's/: test$//p' >"$cache_file" || true
  fi

  if grep -Fxq "$name" "$cache_file"; then
    printf '  OK   %s\n' "$name"
  else
    printf '  缺失 %s\n' "$name" >&2
    missing=$((missing + 1))
  fi
done <"$NAMES_FILE"

if [ "$missing" -gt 0 ]; then
  echo "" >&2
  echo "有 ${missing} 条门禁指向不存在的测试：删测试/改名后要同步 ci.yml。" >&2
  exit 1
fi
echo "全部 ${total} 条都存在（由 cargo 的测试列表确认）。"
