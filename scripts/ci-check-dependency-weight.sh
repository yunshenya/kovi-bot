#!/usr/bin/env bash
# QQ 桥与协议层保持轻量，分词器只供大脑与运行时使用，图片解码只在大脑。
# 不传 --no-default-features：重依赖进入默认构建时也必须被门禁抓到。
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

for package in yunxi-contracts yunxi-runtime yunxi-agent model kovi-bot; do
  if ! dependency_tree="$(cargo tree -p "$package" --locked --edges normal --prefix none --format '{p}')"; then
    printf '[FAIL] 无法读取 %s 的默认依赖树\n' "$package" >&2
    exit 1
  fi
  if [[ -z "$dependency_tree" ]]; then
    printf '[FAIL] %s 的默认依赖树为空，无法验证边界\n' "$package" >&2
    exit 1
  fi
  forbidden="$(printf '%s\n' "$dependency_tree" | awk -v package="$package" '
    $1 == "candle-core" ||
    ($1 == "tokenizers" && package != "yunxi-runtime" && package != "yunxi-agent") ||
    ($1 == "image" && package != "yunxi-agent") { print }
  ')"
  if [[ -n "$forbidden" ]]; then
    printf '[FAIL] %s 的默认依赖包含禁止的重依赖：\n%s\n' "$package" "$forbidden" >&2
    exit 1
  fi
  printf '[OK] %s 默认依赖边界\n' "$package"
done
