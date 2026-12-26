#!/usr/bin/env bash
# GitHub 工作流是唯一清单，在本机也执行 PR 和手动触发的集成步骤。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec python3 -B scripts/ci_local.py "$@"
