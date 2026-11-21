#!/usr/bin/env bash
# 默认产物必须保持轻量；本地权重推理由 yunxi-core/local-inference 显式启用。
# 不传 --no-default-features：误把 local-inference 加回 default 时也必须被门禁抓到。
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

for package in yunxi-core yunxi-cli kovi-bot; do
  if ! dependency_tree="$(cargo tree -p "$package" --locked --edges normal --prefix none --format '{p}')"; then
    printf '[FAIL] 无法读取 %s 的默认依赖树\n' "$package" >&2
    exit 1
  fi
  if [[ -z "$dependency_tree" ]]; then
    printf '[FAIL] %s 的默认依赖树为空，无法验证边界\n' "$package" >&2
    exit 1
  fi
  # 宿主媒体能力仍需要 image；Core 和 CLI 的默认构建则不允许引入它。
  forbidden="$(printf '%s\n' "$dependency_tree" | awk -v package="$package" '
    $1 == "candle-core" || $1 == "tokenizers" || ($1 == "image" && package != "kovi-bot") { print }
  ')"
  if [[ -n "$forbidden" ]]; then
    printf '[FAIL] %s 的默认依赖包含本地推理重依赖：\n%s\n' "$package" "$forbidden" >&2
    exit 1
  fi
  printf '[OK] %s 默认依赖边界\n' "$package"
done

# feature 关闭后 workspace 默认测试看不到权重后端；显式打开全部 feature 跑 Core 全部 target。
printf '[check] yunxi-core 全 feature 测试\n'
cargo test -p yunxi-core --all-targets --all-features --locked
