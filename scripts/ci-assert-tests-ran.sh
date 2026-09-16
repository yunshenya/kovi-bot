#!/usr/bin/env bash
#
# 断言"按名字点的那条测试**真的跑了**"，然后才允许这一步算通过。
#
# 为什么必须有它：`cargo test <名字>` 和 `cargo test ... -- --exact` 在**名字不存在**时
# 都会跑 0 个测试并以**退出码 0** 结束——CI 一片绿，覆盖已经没了。这不是假想：
# 本仓因为一次测试改名真的发生过（`95fde03` 才把 CI 里的名字跟上），而 CI 里按名字跑的
# 门禁有十几处，其中一批是**唯一**在真库上验证迁移与幂等守卫的地方。
#
# 判据分两层，故意都要：
#   1. 至少有一条测试通过（挡住"0 个测试"）；
#   2. 输出里出现 **就是这个名字** 的那一行 `test <名字> ... ok`（挡住"名字打错但恰好
#      匹配到了别的测试"）。
#
# 用法：
#   scripts/ci-assert-tests-ran.sh <测试名> <要执行的命令...>
# 例：
#   scripts/ci-assert-tests-ran.sh \
#     yunxi::world_model_gating_tests::disabled_world_model_records_nothing \
#     cargo test -p model --lib --locked \
#     yunxi::world_model_gating_tests::disabled_world_model_records_nothing -- --ignored --exact
set -uo pipefail

if [ "$#" -lt 2 ]; then
    echo "用法：$0 <测试名> <要执行的命令...>" >&2
    exit 2
fi

name=$1
shift
# 记下命令原样，供失败时打印。**不能**在 `fail` 里用 `$*`：那是 `fail` 自己的参数。
cmd_desc="$*"

output=$("$@" 2>&1)
status=$?
printf '%s\n' "$output"

if [ "$status" -ne 0 ]; then
    exit "$status"
fi

fail() {
    echo "::error::$1" >&2
    # 变量一律用 `${}` 包起来：`$name：` 在非 UTF-8 locale 下会被当成"变量名的一部分"，
    # `set -u` 直接报 unbound（实测踩到）。
    echo "::error::测试名：${name}" >&2
    echo "::error::命令：${cmd_desc}" >&2
    exit 1
}

if ! grep -qE '^test result: ok\. [1-9][0-9]* passed' <<<"$output"; then
    fail "一条测试都没跑：名字过期或过滤词打错了，这个门禁等于没有。"
fi

if ! grep -qF "test $name ... ok" <<<"$output"; then
    fail "跑过的测试里没有 ${name}（可能被改名，或过滤词匹配到了别的测试）。"
fi
