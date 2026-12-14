#!/usr/bin/env bash
# 所有 surf 集成目标都会编译，但未提供测试库时有些用例会提前返回。
# CI 与本机共用此入口，新目标自动参与，缺库必须报错。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
export SURF_TEST_DATABASE_URL="${SURF_TEST_DATABASE_URL:-${DATABASE_URL:?请提供一次性测试库地址}}"
export SURF_REQUIRE_DB=1
exec cargo test -p surf --locked --tests --no-fail-fast
