#!/usr/bin/env bash
#
# **本地跑 CI 实际跑的那一套**（含 CI 独有的真库门禁）。
#
# 为什么要有它：2026-09-22 我推了一次，本地"全绿"而 CI 红在
# `Run Yunxi Core store integration tests` 上——那一步跑 28 条真库用例，
# 而我的本地清单里只有 3 条。**清单是人写的，就一定会变成子集**（AGENTS.md §1
# 记过一次同样的账：那张"七步表"漏掉了 workflow 里的第 8/9/10/11 步）。
#
# 这个脚本的用例名单**从 .github/workflows/ci.yml 里抽**（`scripts/ci-db-gate-names.py`），
# 不手写。2026-09-26 之前那份是手抄的，而手抄的漏了 CI 真在跑的 18 条——"清单是人写的，
# 就一定会变成子集"这句在同一个脚本上又应验了一次。现在 workflow 加一条，这里就多跑一条；
# 三种命令形状（`run: |` 续行、`run: >-` 折叠标量、`for test in` 大循环）的解析口径
# 写在那支脚本的文档里。
#
# **这张名单只收"要 `--ignored --exact` 逐条跑、且要 DATABASE_URL"的那一批。**
# CI 里还有两种形态，别混进来：
#   - `ci-assert-tests-ran.sh <名字> cargo test -p model --lib --locked`（不带 --ignored）
#     ——那种用例已经包含在第 6 步 `cargo test --workspace` 里，名字由第 5 步
#     `ci-check-gate-names.sh` 守着存在性；
#   - 要 Redis 的那几条（`redis_store::…`）——本机没有 Redis 服务，塞进来只会
#     把"缺服务"报成"测试红"，而那种红会让人去查代码。
#
# 真库那一段**用一个一次性的干净库**（`kovi_local_ci`）：CI 的库每次都是干净的，
# 而本地开发库早就建满了表——"本地绿、CI 红"的案件里，一半以上都是这个差别
#（2026-09-22：7 条擦除用例在干净库上报 42P01，本地一直绿）。
#
# 用法: scripts/ci-local.sh [--keep-db]      （默认跑完就把那个库删掉）
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

DB_NAME="${KOVI_LOCAL_CI_DB:-kovi_local_ci}"
if [[ ! "$DB_NAME" =~ ^[a-zA-Z_][a-zA-Z_0-9]{0,62}$ ]]; then
  echo "[FAIL] KOVI_LOCAL_CI_DB 必须是简单的 PostgreSQL 库名" >&2
  exit 1
fi
DB_URL="postgresql://kovi_test:integration-test@127.0.0.1:5432/${DB_NAME}"
# 记忆引用自检要**建一个一次性库**，所以它要的不是 DB_URL（kovi_test 只在自己的库里
# 有权限，建不了库），而是一条能 `CREATE DATABASE` 的管理连接。默认按「与系统用户同名
# 的角色 + 本机 TCP」回落：Homebrew 的本地实例对 127.0.0.1 是 trust，直接可用。
# 别的机器上（系统用户没有同名 PG 角色，或 pg_hba 要密码）设 KOVI_LOCAL_CI_ADMIN_URL。
ADMIN_DB_URL="${KOVI_LOCAL_CI_ADMIN_URL:-postgresql://$(whoami)@127.0.0.1:5432/postgres}"
keep_db=0
[ "${1:-}" = "--keep-db" ] && keep_db=1
fail=""
step() { echo; echo "########## $1 ##########"; }
run() { local name="$1"; shift; if "$@" >/tmp/ci-local-step.out 2>&1; then echo "[OK] $name"; else echo "[FAIL] $name"; tail -25 /tmp/ci-local-step.out; fail="$fail $name"; fi; }

step "0 workflow 结构";    run workflow ruby scripts/check-workflow.rb
step "0.1 workflow 自检"; run workflow-selftest ./scripts/test-check-workflow.sh
step "1 fmt";            run fmt cargo fmt --all -- --check
step "2 clippy";         run clippy cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
step "3 平台依赖边界"
# 直接执行 workflow 的正本：Core 和 CLI 都禁止平台与数据库依赖。
# 不另抄规则，避免漏掉未来的边界变化。
boundary_script="$(mktemp)"
if python3 - >"$boundary_script" <<'PY'
from pathlib import Path
import re
import textwrap

workflow = Path(".github/workflows/ci.yml").read_text()
pattern = (r"^      - name: Verify Yunxi platform dependency boundaries\n"
           r"(?:^        [^\n]*\n)*?^        run: \|\n"
           r"(?P<body>(?:^          [^\n]*\n|^\n)+)")
matches = list(re.finditer(pattern, workflow, re.MULTILINE))
if len(matches) != 1 or not matches[0]["body"].strip():
    raise SystemExit("无法唯一抽取 workflow 平台依赖边界步骤")
print(textwrap.dedent(matches[0]["body"]))
PY
then
  run platform-deps bash -e -o pipefail "$boundary_script"
else
  echo "[FAIL] 无法读取正本平台依赖边界"; fail="$fail platform-deps"
fi
rm -f "$boundary_script"
step "3.1 依赖体积门禁自检"; run dependency-weight-selftest ./scripts/test-ci-check-dependency-weight.sh
step "3.2 默认依赖体积"; run dependency-weight ./scripts/ci-check-dependency-weight.sh
step "3.5 记忆引用对拍自检（夹具）"
# 这条路径在真机上要等"有注入键 + 有语料回复"的轮次攒够才跑得到，而"写好了但没跑过"
# 已经害过两次（§9.130/§9.131 里那两个 bug 就是这么藏的）。夹具让它在**每次本地全套**
# 里都跑，判据是夹具设计时就定好的数（观测 2 / 对照 0 / 标签 2 行）。
# 自检要建一个一次性库，所以这里**显式**把管理连接传进去：不再用 `env -u DATABASE_URL`
# 让自检回落到它自己的默认值——那个默认值在「系统用户没有同名 PG 角色」的主机上会直接
# 失败（报错里只有一条连不上的 URL，看不出该换哪条）。要换就设 KOVI_LOCAL_CI_ADMIN_URL。
run "记忆引用对拍自检" env DATABASE_URL="$ADMIN_DB_URL" bash scripts/verify-memory-citation.sh --self-test
step "4 未接线公开面";    run wired ./scripts/ci-check-wired.sh
step "5 门禁用例名";      run gate-names ./scripts/ci-check-gate-names.sh
step "6 workspace 测试";  run tests cargo test --workspace --all-targets --locked
step "6.1 抖音契约";     run douyin python3 -B -m unittest discover -s tools/douyin-spark-agent -p 'test_*.py' -v
step "6.2 发布重试";     run deploy-retry python3 -B scripts/test-deploy-retry.py
step "6.3 芸汐合成实验"; run yunxi-lab python3 -B scripts/ci-yunxi-lab.py
step "7 SSRF";            run ssrf ./scripts/ci-assert-tests-ran.sh image_security::tests::rejects_non_public_or_ambiguous_image_urls cargo test -p model --lib --locked image_security::tests::rejects_non_public_or_ambiguous_image_urls -- --exact
step "8 并发/黑盒";       run boundary cargo test -p model --features integration-tests --test boundary_integration --locked
step "9.5 忽略用例接线";  run ignored-wired python3 scripts/ci-check-ignored-tests.py
step "10 文档纪律";       run docs python3 scripts/check-docs.py
step "10.4 日志级别匹配"; run log-problems ./scripts/test-log-problem-pattern.sh
step "10.5 配置读者";     run config-readers python3 scripts/ci-check-config-readers.py
step "11 release 构建";   run release cargo build --release --locked
step "12 供应链"
run ripsecrets ripsecrets --strict-ignore .
# audit 的 ignore 名单从 workflow 正本抽（`run: >-` 折叠标量），不在这里手抄：
# 2026-11-17 加 chrono/chrono-tz 两条时，手抄的那份立刻就和 CI 漂了。
audit_cmd="$(python3 - <<'PYAUDIT'
import re
from pathlib import Path

workflow = Path(".github/workflows/ci.yml").read_text()
pattern = (
    r"^      - name: Check advisories\n"
    r"(?:^        [^\n]*\n)*?^        run: >-\n"
    r"(?P<body>(?:^          [^\n]*\n)+)"
)
matches = list(re.finditer(pattern, workflow, re.MULTILINE))
if len(matches) != 1:
    raise SystemExit("无法唯一抽取 workflow 的 advisories 步骤")
lines = [line.strip() for line in matches[0]["body"].splitlines() if line.strip()]
if not lines or not lines[0].startswith("cargo audit"):
    raise SystemExit("advisories 步骤里抽出来的不是 cargo audit")
print(" ".join(lines))
PYAUDIT
)" || { echo "[FAIL] 抽不出 audit 命令（解析坏了）——这一段跳过等于没跑"; fail="$fail audit-cmd"; }
[ -n "${audit_cmd:-}" ] && run audit bash -c "$audit_cmd"
run deny cargo deny --all-features check

step "13 真库门禁（干净库：${DB_NAME}）"
if ! command -v createdb >/dev/null 2>&1; then
  echo "[FAIL] 没有 createdb，无法执行 PostgreSQL 门禁"
  fail="$fail fresh-db"
else
  # 不删除已有的库（可能是 --keep-db 留下的，或其他进程正在使用）。
  if ! createdb -h 127.0.0.1 -O kovi_test "$DB_NAME"; then
    echo "[FAIL] 建不出干净库 $DB_NAME，若库名冲突请另设 KOVI_LOCAL_CI_DB"
    fail="$fail fresh-db"
  else
    if [ "$keep_db" -eq 0 ]; then
      trap 'dropdb -h 127.0.0.1 "$DB_NAME" || exit 1' EXIT
    fi
    export DATABASE_URL="$DB_URL"
    run surf-postgres env SURF_TEST_DATABASE_URL="$DB_URL" ./scripts/ci-surf-postgres.sh
    # 先编一次，免得几十条用例各等一次编译（条数见下面那份名单，不在这里写死）。
    cargo test -p model --lib --locked --no-run >/tmp/ci-local-build.out 2>&1 || {
      echo "[FAIL] 真库门禁用例编不过"; tail -20 /tmp/ci-local-build.out; fail="$fail db-build"; }
    # **名单从 workflow 抽**（`scripts/ci-db-gate-names.py`），不手写：手写的一份
    # 一定会变成子集，而"本地全绿"说的就是那个子集（AGENTS §1.0）。2026-09-26 改成
    # 真抽取时才发现，手抄的那份漏了 CI 真在跑的 **18** 条（`erasure_tests` 六条、
    # `executive_store` 五条、`world_model_store` 两条、`agent_tasks` / `reminders` /
    # `memory_migration` 五条）——它们从来没在本机这套里跑过。
    db_names="$(mktemp)"
    if ! python3 scripts/ci-db-gate-names.py >"$db_names"; then
      echo "[FAIL] 抽不出真库门禁名单（解析坏了）——整段跳过等于没跑"
      fail="$fail db-names"
    fi
    db_total="$(grep -c . "$db_names")"
    # **下限是防"抽少了"的**：解析坏掉时它会安静地少跑几条，而那是**最坏的一种绿**
    # （看起来全绿，实际有一批门禁从没跑过）。数字只增不减；真要删用例就改这里，
    # 并在提交信息里写清为什么。
    # 98 → 2（2026-11-03）：legacy 引擎退役时删掉了它那 96 条 `surf_*` 之外的
    # 存储门禁（执行层/心智/提醒/agents），只剩 sticker_api 与 release_gate 两条
    # 仍带 `#[ignore]` 的真库用例。
    # 资产版本切换、surf 跨群并发与启动恢复同样依赖真库。
    if [ "$db_total" -lt 5 ]; then
      echo "[FAIL] 只抽出 $db_total 条真库门禁（下限 5）：解析坏了，这一段不跑——跑了也是假绿"
      fail="$fail db-names-floor"
    else
      db_pass=0; db_fail=0
      while read -r t; do
        [ -z "$t" ] && continue
        if ./scripts/ci-assert-tests-ran.sh "$t" \
             cargo test -p model --lib --locked "$t" -- --ignored --exact >/tmp/ci-local-one.out 2>&1; then
          db_pass=$((db_pass + 1))
        else
          db_fail=$((db_fail + 1))
          echo "[FAIL] $t"
          grep -m1 -E 'panicked|42P01|error:' /tmp/ci-local-one.out | cut -c1-160
        fi
      done <"$db_names"
      echo "[真库] 通过 $db_pass / 失败 $db_fail / 名单 $db_total 条（从 workflow 抽）"
      [ "$db_fail" -gt 0 ] && fail="$fail real-db-tests"
    fi
    rm -f "$db_names"
  fi
fi

echo; echo "########## 失败项：${fail:-无} ##########"
[ -z "$fail" ] || exit 1
