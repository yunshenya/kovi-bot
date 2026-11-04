#!/usr/bin/env bash
# root-owned 自部署 supervisor。
#
# 她（工坊）只能把**单个 ELF 二进制**放进 incoming/，然后调用本脚本；本脚本负责
# 校验、先备份数据库、继承配置、原子切换 current、重启、等 readiness，失败自动
# 回滚。她没有 root；本脚本、sudoers、备份目录、owner SSH 都在她的写权限之外。
#
# 用法（ubuntu 用户）：
#   sudo -n /usr/local/sbin/kovi-self-deploy \
#     --binary /home/ubuntu/kovi-bot/incoming/kovi-bot-<rev>-<sha> \
#     --sha256 <64hex> --revision <40hex>
#   sudo -n /usr/local/sbin/kovi-self-deploy --status
#   sudo -n /usr/local/sbin/kovi-self-deploy --dry-run ...   # 只校验，不写盘/不重启
#
# 退出码：0 成功；2 参数/校验失败；3 备份失败；4 切换/readiness 失败（已尝试回滚）。
set -euo pipefail
umask 077

ROOT="/home/ubuntu/kovi-bot"
INCOMING="$ROOT/incoming"
RELEASES="$ROOT/releases"
CURRENT="$ROOT/current"
READY="$ROOT/runtime/ready"
SERVICE="kovi-bot.service"
SMOKE="/usr/local/sbin/kovi-self-smoke"
LOG="/var/log/kovi-self-deploy.log"
BACKUP_DIR="/var/backups"
KEEP_RELEASES=5
MAX_BYTES=$((200 * 1024 * 1024))
MIN_BYTES=$((256 * 1024))

die() {
  echo "kovi-self-deploy: $*" >&2
  exit 2
}
log() {
  printf '%s %s\n' "$(date -Is)" "$*" | tee -a "$LOG" >&2
}

file_owner() { stat -c %U "$1"; }
file_mode() { stat -c %a "$1"; }
file_size() { stat -c %s "$1"; }
hash_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

usage() { sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; }

mode="deploy"
binary=""
expect_sha=""
revision=""
while [ $# -gt 0 ]; do
  case "$1" in
  --binary)
    [ $# -ge 2 ] || die "--binary 需要参数"
    binary="$2"
    shift 2
    ;;
  --sha256)
    [ $# -ge 2 ] || die "--sha256 需要参数"
    expect_sha="$2"
    shift 2
    ;;
  --revision)
    [ $# -ge 2 ] || die "--revision 需要参数"
    revision="$2"
    shift 2
    ;;
  --dry-run)
    mode="dry-run"
    shift
    ;;
  --status)
    mode="status"
    shift
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  *) die "未知参数: $1" ;;
  esac
done

if [ "$mode" = "status" ]; then
  if [ -L "$CURRENT" ]; then
    echo "current -> $(readlink -f "$CURRENT")"
    rev="$(grep -h -m1 '^KOVI_DEPLOY_REVISION=' "$CURRENT/.env" 2>/dev/null | cut -d= -f2- | tr -d '"' || true)"
    echo "revision: ${rev:-unknown}"
  else
    echo "current: 未部署"
  fi
  systemctl is-active "$SERVICE" || true
  if [ -r "$LOG" ]; then tail -n 5 "$LOG"; fi
  exit 0
fi

[ "$(id -u)" -eq 0 ] || [ "$mode" = "dry-run" ] || die "实际部署必须以 root 运行"
[ -n "$binary" ] && [ -n "$expect_sha" ] && [ -n "$revision" ] || die "缺少 --binary/--sha256/--revision"
[[ "$expect_sha" =~ ^[0-9a-f]{64}$ ]] || die "sha256 必须是 64 位小写 hex"
[[ "$revision" =~ ^[0-9a-f]{40}$ ]] || die "revision 必须是 40 位小写 hex"

[ -e "$binary" ] || die "binary 不存在"
[ -f "$binary" ] || die "binary 不是普通文件"
[ ! -L "$binary" ] || die "binary 不能是符号链接"
real="$(readlink -f -- "$binary")"
case "$real" in
"$INCOMING"/*) ;;
*) die "binary 必须位于 $INCOMING 下" ;;
esac
[ "$(file_owner "$real")" = "ubuntu" ] || die "binary 必须属于 ubuntu"
mode_bits="$(file_mode "$real")"
[ $((8#$mode_bits & 0022)) -eq 0 ] || die "binary 不能对 group/other 可写"
size="$(file_size "$real")"
[ "$size" -ge "$MIN_BYTES" ] && [ "$size" -le "$MAX_BYTES" ] || die "binary 大小超出 [$MIN_BYTES, $MAX_BYTES]"
magic="$(head -c 4 "$real" | od -An -tx1 | tr -d ' \n')"
[ "$magic" = "7f454c46" ] || die "binary 不是 ELF"
actual_sha="$(hash_file "$real")"
[ "$actual_sha" = "$expect_sha" ] || die "sha256 不匹配（实际 $actual_sha）"

[ -L "$CURRENT" ] || die "current 不存在，无法继承配置"
current="$(readlink -f "$CURRENT")"
[ -d "$current" ] || die "current 指向的目录不存在: $current"
case "$current" in
"$RELEASES"/*) ;;
*) die "current 不在 $RELEASES 下" ;;
esac
[ -f "$current/.env" ] || die "current/.env 不存在"

stamp="$(date +%s)"
release="$RELEASES/$revision-self.$stamp"
[ ! -e "$release" ] || release="$release-$$"
backup="$BACKUP_DIR/kovi-bot-pre-self-deploy-$revision-$stamp.dump"

echo "revision:  $revision"
echo "sha256:    $actual_sha"
echo "current:   $current"
echo "release:   $release"
echo "backup:    $backup"
if [ "$mode" = "dry-run" ]; then
  echo "dry-run: 校验通过，未写盘、未重启。"
  exit 0
fi

exec 9>"$ROOT/.self-deploy.lock"
flock -n 9 || die "已有自部署在进行"
mkdir -p "$RELEASES"
[ -d "$BACKUP_DIR" ] || die "$BACKUP_DIR 不存在"

db_url="$(grep -h -m1 '^DATABASE_URL=' "$current/.env" | cut -d= -f2- | tr -d '"' || true)"
[ -n "$db_url" ] || die "current/.env 里没有 DATABASE_URL，拒绝在没有备份的情况下部署"
log "开始自部署 revision=$revision sha=$actual_sha current=$current"
if ! pg_dump "$db_url" -Fc -Z 9 -f "$backup"; then
  rm -f "$backup"
  log "备份失败，拒绝部署 revision=$revision"
  exit 3
fi
chmod 600 "$backup"
[ -s "$backup" ] || { log "备份为空，拒绝部署"; exit 3; }
log "备份完成 $backup"

cleanup_release() {
  [ -d "$release" ] || return 0
  # 如果 current 已经指向这个 release，说明进程在“切换成功、trap 尚未解除”
  # 的窗口里被信号打断（例如部署的 SSH 会话被 kill）。此时删掉它会留下一个
  # 坏掉的 current；保留它，至少机器还能继续跑。
  local live
  live="$(readlink -f "$CURRENT" 2>/dev/null || true)"
  if [ -n "$live" ] && [ "$live" = "$(readlink -f "$release" 2>/dev/null || true)" ]; then
    return 0
  fi
  rm -rf -- "$release"
}
trap 'cleanup_release' EXIT

install -d -o ubuntu -g ubuntu -m 0755 "$release"
install -m 0755 -o ubuntu -g ubuntu "$real" "$release/kovi-bot"
for name in .env bot.conf.toml kovi.conf.toml kovi.plugin.toml bot.conf.override.toml; do
  if [ -e "$current/$name" ]; then
    # current 归 ubuntu 所有：配置若被换成指向 /etc/shadow 的符号链接，后面的
    # chmod/chown 会以 root 跟随它。只接受普通文件。
    [ -f "$current/$name" ] && [ ! -L "$current/$name" ] || die "配置 $name 不是普通文件"
    cp -a "$current/$name" "$release/$name"
  fi
done
# cp -a 会保留符号链接；在 chmod/chown 之前把整个 release 里的链接清掉。
[ -z "$(find "$release" -type l -print -quit)" ] || die "release 里不允许符号链接"
[ -f "$release/.env" ] && [ ! -L "$release/.env" ] || die "release/.env 不是普通文件"
chmod 0600 "$release/.env"
if grep -q '^KOVI_DEPLOY_REVISION=' "$release/.env"; then
  sed -i "s|^KOVI_DEPLOY_REVISION=.*$|KOVI_DEPLOY_REVISION=$revision|" "$release/.env"
else
  printf 'KOVI_DEPLOY_REVISION=%s\n' "$revision" >>"$release/.env"
fi
grep -qx "KOVI_DEPLOY_REVISION=$revision" "$release/.env" || die "写入 revision 失败"
chown -R ubuntu:ubuntu "$release"
[ -x "$release/kovi-bot" ] || die "release 里的 kovi-bot 不可执行"

# 原子切换：临时 symlink + rename，避免 current 出现"半切换"窗口。
link_tmp="$ROOT/.current.self.$$.$(date +%s%N)"
rm -f "$link_tmp"
ln -s "$release" "$link_tmp"
mv -Tf "$link_tmp" "$CURRENT"
rm -f "$READY"
log "已切换 current -> $release，重启 $SERVICE"

rollback() {
  log "回滚到 $current"
  ln -s "$current" "$ROOT/.current.rollback.$$"
  mv -Tf "$ROOT/.current.rollback.$$" "$CURRENT"
  systemctl restart "$SERVICE" || true
  for _ in $(seq 1 60); do
    [ -f "$READY" ] && systemctl is-active --quiet "$SERVICE" && break
    sleep 1
  done
}

deploy_start="$(date +%s)"
if ! systemctl restart "$SERVICE"; then
  log "systemctl restart 失败"
  rollback
  exit 4
fi

ready=0
for _ in $(seq 1 90); do
  if [ -f "$READY" ] && systemctl is-active --quiet "$SERVICE"; then
    ready=1
    break
  fi
  sleep 1
done
if [ "$ready" -ne 1 ]; then
  log "readiness 超时"
  rollback
  exit 4
fi
if [ -x "$SMOKE" ]; then
  if ! "$SMOKE" "$deploy_start"; then
    log "部署后 smoke 失败"
    rollback
    exit 4
  fi
fi

trap - EXIT
log "自部署成功 revision=$revision release=$release backup=$backup"
echo "自部署成功：current -> $release"

# 只保留最近 KEEP_RELEASES 个工作副本；备份不在此列。
ls -1dt "$RELEASES"/* 2>/dev/null | tail -n +$((KEEP_RELEASES + 1)) | while read -r old; do
  [ "$(readlink -f "$old")" = "$(readlink -f "$CURRENT")" ] && continue
  rm -rf -- "$old"
done
