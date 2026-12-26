#!/usr/bin/env bash
# 目标和名字直接来自工作流，由 cargo test -- --list 确认，禁止零用例或忽略状态失配。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec python3 -B scripts/ci_workflow.py
