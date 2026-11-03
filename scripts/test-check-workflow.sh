#!/usr/bin/env bash
# 门禁自检：`scripts/check-workflow.rb` 必须能抓住 2026-11-03 真实发生过的每一种
# workflow 损坏形态，而不只是"当前文件恰好是好的"。
#
# 每个 fixture 都对应一次真实事故或一种已知的静默失效：
#   - 顶层数组（退役提交删掉 name/on/jobs 头部）；
#   - 缺 on；
#   - `for test in \` + `do`（空名单，bash 语法错误）；
#   - `--test` 指向已删除的目标（legacy_migration）；
#   - 同一条逻辑命令里两次 `cargo test`（行尾反斜杠把多条命令拼成一条）；
#   - 引用不存在的 scripts 路径。
#
# 判据是"exit 非 0 且错误里带那句判据"，不是"有没有报错"——后者会把
# "因为别的原因失败"也算成通过。

set -uo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
checker="$root/scripts/check-workflow.rb"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/plugins/model/tests" "$tmp/scripts"
printf '[package]\nname = "model"\nversion = "0.1.0"\n' >"$tmp/plugins/model/Cargo.toml"
: >"$tmp/plugins/model/tests/exists.rs"
: >"$tmp/scripts/ok.sh"

passed=0
failed=0

expect_pass() {
  local name="$1" file="$2" out
  if out="$(ruby "$checker" "$file" --root "$tmp" 2>&1)"; then
    echo "[OK] $name"
    passed=$((passed + 1))
  else
    echo "[FAIL] $name：期望通过，实际退出非 0"
    echo "$out" | sed 's/^/    /'
    failed=$((failed + 1))
  fi
}

expect_fail() {
  local name="$1" file="$2" needle="$3" out
  if out="$(ruby "$checker" "$file" --root "$tmp" 2>&1)"; then
    echo "[FAIL] $name：期望失败，实际通过"
    failed=$((failed + 1))
  elif ! grep -Fq "$needle" <<<"$out"; then
    echo "[FAIL] $name：失败了，但原因不是 '$needle'"
    echo "$out" | sed 's/^/    /'
    failed=$((failed + 1))
  else
    echo "[OK] $name"
    passed=$((passed + 1))
  fi
}

cat >"$tmp/valid.yml" <<'YAML'
name: CI
on:
  push:
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Test
        run: cargo test -p model --test exists
      - name: Script
        run: ./scripts/ok.sh
YAML
expect_pass "合法 workflow 通过" "$tmp/valid.yml"

cat >"$tmp/array.yml" <<'YAML'
- name: Checkout
  uses: actions/checkout@v4
YAML
expect_fail "顶层数组（头部被删）" "$tmp/array.yml" "顶层必须是 mapping"

cat >"$tmp/no-on.yml" <<'YAML'
name: CI
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Test
        run: echo hi
YAML
expect_fail "缺 on:" "$tmp/no-on.yml" "缺少顶层 on:"

cat >"$tmp/empty-loop.yml" <<'YAML'
name: CI
on: [push]
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Loop
        run: |
          for test in \
          do
            echo "$test"
          done
YAML
expect_fail "空名单 for 循环" "$tmp/empty-loop.yml" "不是合法 bash"

cat >"$tmp/missing-target.yml" <<'YAML'
name: CI
on: [push]
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Test
        run: cargo test -p model --test missing
YAML
expect_fail "--test 目标不存在" "$tmp/missing-target.yml" "不存在的测试目标"

cat >"$tmp/duplicated-cargo.yml" <<'YAML'
name: CI
on: [push]
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Test
        run: cargo test -p model --test exists cargo test -p model --test exists
YAML
expect_fail "拼接出的双 cargo test" "$tmp/duplicated-cargo.yml" "多次 \`cargo test\`"

cat >"$tmp/missing-script.yml" <<'YAML'
name: CI
on: [push]
jobs:
  rust:
    runs-on: ubuntu-latest
    steps:
      - name: Script
        run: ./scripts/no-such-script.sh
YAML
expect_fail "脚本引用不存在" "$tmp/missing-script.yml" "不存在的脚本"

echo "通过 $passed / 失败 $failed"
[ "$failed" -eq 0 ]
