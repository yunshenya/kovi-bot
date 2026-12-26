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
#     jarvis::onebot_image::tests::only_https_qq_cdn_without_credentials_or_custom_ports \
#     cargo test -p yunxi-agent --bin yunxi-agent --locked \
#     jarvis::onebot_image::tests::only_https_qq_cdn_without_credentials_or_custom_ports -- --exact
set -uo pipefail

if [ "$#" -lt 2 ]; then
    echo "用法：$0 <测试名> <要执行的命令...>" >&2
    exit 2
fi

name=$1
shift
# 记下命令原样，供失败时打印。**不能**在 `fail` 里用 `$*`：那是 `fail` 自己的参数。
cmd_desc="$*"

# **别把两条断言叠进同一条命令。**
#
# 判据不是"命令里出现了脚本名"那么宽：只在**第一个词**就是本脚本的兄弟调用时拒绝。
# 这挡住的是真实发生过的一种写法——把两个 `ci-assert-tests-ran.sh ...` 写进同一个
# YAML 折叠标量（`>-`），于是第二个脚本变成第一个脚本的参数：外层按 A 跑测试、
# 内层却断言 B 的名字，报出来的是"跑过的测试里没有 B"，指向完全错误的方向。
# 正确写法是两条独立命令（`run: |` 块里各占一行，或用 `\` 续行）。
if [ "$#" -gt 0 ]; then
    case "$(basename "$1")" in
    ci-assert-tests-ran.sh)
        echo "::error::命令的第一个词是 $1——两条断言被叠成了一条。它们必须是两次独立调用。" >&2
        echo "::error::本脚本收到的测试名：${name}" >&2
        echo "::error::本脚本收到的命令：${cmd_desc}" >&2
        exit 2
        ;;
    esac
fi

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

if ! grep -qxF "test $name ... ok" <<<"$output"; then
    fail "跑过的测试里没有 ${name}（可能被改名，或过滤词匹配到了别的测试）。"
fi
