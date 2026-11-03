#!/usr/bin/env bash
# 下线 legacy `yunxi_*` 数据面：先整库备份，再逐表 DROP。
#
# 背景：2026-11-04 起生产只保留 `surf_*` 与连接池；legacy 身份/记忆/关系/
# 语料/资产/任务/验证器表不再由进程创建（`KOVI_LEGACY_STORES=1` 可显式恢复）。
# 这个脚本只做数据面的最后一步：备份 + DROP。
#
# 安全约束：
#   - 默认 dry-run，只列清单；真正删除必须 `--yes`；
#   - 备份写 `/var/backups/kovi-bot-full-<stamp>.dump`（root 600），备份失败不删；
#   - 删除前检查"外部视图/外键"依赖，有依赖就中止（不 CASCADE 到非 yunxi 对象）；
#   - 不使用 `pg_dump -t` 只导子集：整库备份才能兜住误删；
#   - 不重启服务：运行中的进程不会再建表；新代码（已提交）也不会。**但**如果
#     回滚到旧版本，旧进程会在启动时重建其中 8 张空表——先部署新版本再执行本脚本，
#     或接受这个残留并重跑本脚本。
#
# 用法：
#   scripts/retire-legacy-db.sh              # dry-run（默认）
#   scripts/retire-legacy-db.sh --yes        # 备份后删除
#   scripts/retire-legacy-db.sh --yes --keep-service
#       # --keep-service 仅用于文档：本脚本本来就不重启服务
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config_file="$root/server-login"
if [ -f "$config_file" ]; then
  # shellcheck disable=SC1090
  set -a && . "$config_file" && set +a
fi
host="${DEPLOY_HOST:-}"
port="${DEPLOY_PORT:-22}"
[ -n "$host" ] || { echo "没有 DEPLOY_HOST（server-login 或环境变量）" >&2; exit 1; }

mode="dry-run"
for arg in "$@"; do
  case "$arg" in
  --yes) mode="drop" ;;
  --dry-run) mode="dry-run" ;;
  --keep-service) : ;;
  -h | --help)
    sed -n '2,30p' "$0"
    exit 0
    ;;
  *)
    echo "未知参数: $arg" >&2
    exit 2
    ;;
  esac
done

revision="$(git -C "$root" rev-parse HEAD 2>/dev/null || echo unknown)"

ssh -o BatchMode=yes -o ConnectTimeout=10 -p "$port" "$host" \
  bash -s -- "$mode" "$revision" <<'REMOTE'
set -euo pipefail
mode="$1"
revision="$2"
env_file="$(readlink -f /home/ubuntu/kovi-bot/current)/.env"
DB="$(sudo grep -h -m1 '^DATABASE_URL=' "$env_file" | cut -d= -f2- | tr -d '"')"
[ -n "$DB" ] || { echo "读不到 DATABASE_URL" >&2; exit 1; }
stamp="$(date +%Y%m%d-%H%M%S)"
backup="/var/backups/kovi-bot-full-$stamp.dump"
manifest="/var/backups/kovi-bot-legacy-drop-$stamp.txt"

# 只认 public schema 的 yunxi_* 普通表。
tables_sql="SELECT schemaname || '.' || tablename
  FROM pg_tables
 WHERE schemaname = 'public'
   AND tablename LIKE 'yunxi\_%' ESCAPE '\'
 ORDER BY tablename;"
before="$(psql "$DB" -At -c "$tables_sql")"
count_before="$(printf '%s\n' "$before" | sed '/^$/d' | wc -l | tr -d ' ')"
echo "[legacy] public 下 yunxi_* 表: $count_before 张"
if [ "$count_before" -gt 0 ]; then
  psql "$DB" -At -F $'\t' -c "SELECT relname, n_live_tup
    FROM pg_stat_user_tables
   WHERE schemaname='public' AND relname LIKE 'yunxi\_%' ESCAPE '\'
   ORDER BY relname;"
fi

# 外部视图/外键会挡住干净的 DROP；有就中止，不把 CASCADE 甩到非 yunxi 对象。
views="$(psql "$DB" -At -c "SELECT count(*) FROM pg_views WHERE definition ILIKE '%yunxi_%';")"
outside_fk="$(psql "$DB" -At -c "
  SELECT count(*)
    FROM pg_constraint c
    JOIN pg_class t ON t.oid = c.confrelid
    JOIN pg_namespace n ON n.oid = t.relnamespace
   WHERE n.nspname='public'
     AND t.relname LIKE 'yunxi\_%' ESCAPE '\'
     AND c.conrelid <> c.confrelid
     AND NOT EXISTS (
       SELECT 1 FROM pg_class s
        JOIN pg_namespace sn ON sn.oid = s.relnamespace
        WHERE s.oid = c.conrelid
          AND sn.nspname='public'
          AND s.relname LIKE 'yunxi\_%' ESCAPE '\'
     );")"
if [ "$views" != "0" ] || [ "$outside_fk" != "0" ]; then
  echo "[legacy] 有外部依赖（views=$views, outside_fk=$outside_fk），中止" >&2
  exit 1
fi

if [ "$count_before" -eq 0 ]; then
  echo "[legacy] 没有可删的表，结束。"
  exit 0
fi
if [ "$mode" != "drop" ]; then
  echo "[legacy] dry-run：未备份、未删除。加 --yes 执行。"
  exit 0
fi

echo "[legacy] 整库备份到 $backup ..."
sudo pg_dump "$DB" -Fc -Z 9 -f "$backup"
sudo chmod 600 "$backup"
sudo test -s "$backup" || { echo "[legacy] 备份为空，中止" >&2; exit 1; }
backup_size="$(sudo du -h "$backup" | cut -f1)"
echo "[legacy] 备份完成：$backup ($backup_size)"

{
  echo "time=$stamp"
  echo "revision=$revision"
  echo "backup=$backup"
  echo "tables_before=$count_before"
  printf '%s\n' "$before"
} | sudo tee "$manifest" >/dev/null
sudo chmod 600 "$manifest"

echo "[legacy] DROP ..."
psql "$DB" -v ON_ERROR_STOP=1 <<'SQL'
SET lock_timeout = '10s';
SET statement_timeout = '300s';
DO $$
DECLARE r record;
BEGIN
  FOR r IN
    SELECT schemaname, tablename
      FROM pg_tables
     WHERE schemaname = 'public'
       AND tablename LIKE 'yunxi\_%' ESCAPE '\'
  LOOP
    EXECUTE format('DROP TABLE IF EXISTS %I.%I CASCADE', r.schemaname, r.tablename);
  END LOOP;
END $$;
SQL

count_after="$(psql "$DB" -At -c "$tables_sql" | sed '/^$/d' | wc -l | tr -d ' ')"
echo "[legacy] 删除后剩余：$count_after 张"
[ "$count_after" -eq 0 ] || { echo "[legacy] 仍有残留，检查 $manifest" >&2; exit 1; }
echo "[legacy] 完成。清单：$manifest；备份：$backup"
REMOTE
