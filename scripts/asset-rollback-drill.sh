#!/usr/bin/env bash
#
# 回滚演练（计划第 6 步：资产发布要能**回滚演练**，§7.4）。
#
# # 它演练什么
#
# 不是"回滚的代码在不在"，而是**整条路真的能走完**：
#
#   造一份新文件 ⇒ 登记（指纹对着文件验过）⇒ 切上去 ⇒ 确认它生效
#   ⇒ **回滚** ⇒ 确认退回原来那个 ⇒ 确认审计里两次切换都在
#
# # 两条自我约束
#
# 1. **用专用的资产名**（`drill/rollback-drill`）：演练绝不碰真实资产——
#    一个"演练"把生产上的 reranker 切走，那是事故不是演练；
# 2. **失败就非零退出**，并且把"哪一步、看到什么"打出来（演练的价值全在这一点上）。
#
# # 用法
#
# 演练的三次切换都带 `force` + `reason`：发布闸门（§9.223）红着的时候，演练是**正当理由**，
# 而且它会留在资产审计里（actor 带"强行过闸：回滚演练"），事后查得到是谁、为什么。
#
#     scripts/asset-rollback-drill.sh              # 生产机上跑（默认）
#     KOVI_VERIFY_HOST=ubuntu@1.2.3.4 scripts/asset-rollback-drill.sh
set -euo pipefail

host="${KOVI_VERIFY_HOST:-}"
port="${KOVI_VERIFY_PORT:-22}"
config_file="$(dirname "${BASH_SOURCE[0]}")/../server-login"
if [ -z "$host" ] && [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
  host="${DEPLOY_HOST:-}"
  port="${KOVI_VERIFY_PORT:-${DEPLOY_PORT:-22}}"
fi
if [ -z "$host" ]; then
  echo "没有目标主机：设置 KOVI_VERIFY_HOST，或在仓库根放 server-login" >&2
  exit 2
fi

ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" 'bash -s' <<'REMOTE'
set -uo pipefail
fail() { echo "✗ $1"; exit 1; }
step() { echo "── $1"; }

release="$(readlink -f /home/ubuntu/kovi-bot/current)"
token_file=/home/ubuntu/kovi-bot/runtime/.yunxi-admin-token
[ -f "$token_file" ] || fail "找不到管理端令牌：$token_file"
token="$(sudo cat "$token_file" | tr -d '\n')"
addr="$(sudo journalctl -u kovi-bot --since "7 days ago" --no-pager 2>/dev/null \
  | grep -oE '管理后台已启动: http://[0-9.]+:[0-9]+' | tail -1 | grep -oE '[0-9.]+:[0-9]+')"
[ -n "$addr" ] || fail "日志里没有管理端地址（服务起来了吗）"
base="http://$addr"
auth="Authorization: Bearer $token"
json="Content-Type: application/json"
echo "管理端：$base"

# 专用名字：演练绝不碰真实资产
name="rollback-drill"
kind="threshold_bundle"
version="drill-$(date +%s)"
root="/home/ubuntu/kovi-bot/runtime/assets/$kind/$name"
mkdir -p "$root"
file="$root/$version"
printf 'drill payload %s\n' "$version" > "$file"
digest="$(sha256sum "$file" | cut -d' ' -f1)"
echo "演练资产：$kind/$name/$version（$digest）"

step "① 登记（指纹对着刚写的文件验）"
body="{\"kind\":\"$kind\",\"name\":\"$name\",\"version\":\"$version\",\"sha256\":\"$digest\"}"
registered="$(curl -s -m 10 -X POST -H "$auth" -H "$json" -d "$body" "$base/api/assets/register")"
echo "   $registered"
case "$registered" in
  *'"registered":true'*) ;;
  *) fail "登记没成功：$registered" ;;
esac

step "② 确保有基线（回滚要有地方可退）"
base_version="base-$(date +%s)"
base_file="$root/$base_version"
printf 'baseline payload %s\n' "$base_version" > "$base_file"
base_digest="$(sha256sum "$base_file" | cut -d' ' -f1)"
curl -s -m 10 -X POST -H "$auth" -H "$json" \
  -d "{\"kind\":\"$kind\",\"name\":\"$name\",\"version\":\"$base_version\",\"sha256\":\"$base_digest\"}" \
  "$base/api/assets/register" >/dev/null
curl -s -m 10 -X POST -H "$auth" -H "$json" \
  -d "{\"name\":\"$name\",\"version\":\"$base_version\",\"actor\":\"drill\",\"force\":true,\"reason\":\"回滚演练\"}" \
  "$base/api/assets/switch" >/dev/null
before="$(curl -s -m 10 -H "$auth" -H 'Accept: application/json' "$base/api/assets?name=$name" \
  | grep -oE '"active":"[^"]*"' | head -1 | cut -d'"' -f4)"
[ "$before" = "$base_version" ] || fail "基线没切上：期望 $base_version，实际 $before"
echo "   基线已生效：$before"

step "③ 切到演练版本"
switched="$(curl -s -m 10 -X POST -H "$auth" -H "$json" \
  -d "{\"name\":\"$name\",\"version\":\"$version\",\"actor\":\"drill\",\"force\":true,\"reason\":\"回滚演练\"}" "$base/api/assets/switch")"
echo "   $switched"
case "$switched" in
  *"\"to\":\"$version\""*) ;;
  *) fail "切换没成功：$switched" ;;
esac
now="$(curl -s -m 10 -H "$auth" -H 'Accept: application/json' "$base/api/assets?name=$name" \
  | grep -oE '"active":"[^"]*"' | head -1 | cut -d'"' -f4)"
[ "$now" = "$version" ] || fail "切换后生效版本应为 $version，实际 $now"

step "④ 回滚"
rolled="$(curl -s -m 10 -X POST -H "$auth" -H "$json" \
  -d "{\"name\":\"$name\",\"rollback\":true,\"actor\":\"drill\",\"force\":true,\"reason\":\"回滚演练\"}" "$base/api/assets/switch")"
echo "   $rolled"
# **回滚必须成功**：上一次演练里这一步是失败的（没有基线），而脚本照样报"通过"——
# 那是绿在错误的原因上。现在失败就是失败。
case "$rolled" in
  *'"rollback":true'*) ;;
  *) fail "回滚没成功：$rolled" ;;
esac
case "$rolled" in
  *"\"to\":\"$before\""*) ;;
  *) fail "回滚目标应为 $before：$rolled" ;;
esac
after="$(curl -s -m 10 -H "$auth" -H 'Accept: application/json' "$base/api/assets?name=$name" \
  | grep -oE '"active":"[^"]*"' | head -1 | cut -d'"' -f4)"
[ "$after" = "$before" ] || fail "回滚后应回到 $before，实际 $after"
echo "   回滚后生效：$after（= 切之前）✓"

step "⑤ 审计里两次切换都在"
history="$(curl -s -m 10 -H "$auth" -H 'Accept: application/json' "$base/api/assets/history")"
# **只认本次演练的行**：上一次演练的 ⑤ 命中的是更早一次手动测试留下的 `"rollback":true`，
# 于是"审计里有回滚标记"这句话在两个不同的时刻都对，但它证明不了**这一次**回滚发生过。
case "$history" in
  *"\"to\":\"$version\""*) echo "   审计里有切到 $version ✓" ;;
  *) fail "审计里没找到本次演练的切换：$history" ;;
esac
case "$history" in
  *"\"to\":\"$before\",\"rollback\":true"*|*"\"to\":\"$before\""*'"rollback":true'*)
    echo "   审计里有回滚到 $before ✓" ;;
  *) fail "审计里没有本次的回滚行：$history" ;;
esac

echo
echo "演练通过：登记 → 切换 → 回滚 → 审计，四步都走到了（资产名 $name，未触碰真实资产）"
REMOTE
