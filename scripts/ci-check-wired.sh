#!/usr/bin/env bash
# 检查 contracts/runtime 导出的函数和类型，由 bridge/agent/runtime 的生产代码消费。
# 排除单测、注释与重导出。先对比新增/消失项目，确认来源后才可 --update。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec python3 -B scripts/ci_surface.py "$@"
