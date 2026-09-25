#!/usr/bin/env bash
#
# **本地跑 CI 实际跑的那一套**（含 CI 独有的真库门禁）。
#
# 为什么要有它：2026-09-22 我推了一次，本地"全绿"而 CI 红在
# `Run Yunxi Core store integration tests` 上——那一步跑 28 条真库用例，
# 而我的本地清单里只有 3 条。**清单是人写的，就一定会变成子集**（AGENTS.md §1
# 记过一次同样的账：那张"七步表"漏掉了 workflow 里的第 8/9/10/11 步）。
#
# 这个脚本的用例名单**从 .github/workflows/ci.yml 里抽**，不手写：
#   awk '/ci-assert-tests-ran/{found=1} found{print}' .github/workflows/ci.yml
# 加上几段 `for test in ...` 大循环里的名字。名单变了，重跑抽取即可。
#
# **这张名单只收"要 `--ignored --exact` 逐条跑、且要 DATABASE_URL"的那一批。**
# CI 里还有两种形态，别混进来：
#   - `ci-assert-tests-ran.sh <名字> cargo test -p model --lib --locked`（不带 --ignored）
#     ——那种用例已经包含在第 6 步 `cargo test --workspace` 里，名字由第 5 步
#     `ci-check-gate-names.sh` 守着存在性；
#   - 要 Redis 的那几条（`redis_store::…`）——本机没有 Redis 服务，塞进来只会
#     把"缺服务"报成"测试红"，而那种红会让人去查代码。
#
# 真库那一段**用一个一次性的干净库**（`kovi_local_ci`）：CI 的库每次都是干净的，
# 而本地开发库早就建满了表——"本地绿、CI 红"的案件里，一半以上都是这个差别
#（2026-09-22：7 条擦除用例在干净库上报 42P01，本地一直绿）。
#
# 用法: scripts/ci-local.sh [--keep-db]      （默认跑完就把那个库删掉）
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

DB_NAME="${KOVI_LOCAL_CI_DB:-kovi_local_ci}"
DB_URL="postgresql://kovi_test:integration-test@127.0.0.1:5432/${DB_NAME}"
keep_db=0
[ "${1:-}" = "--keep-db" ] && keep_db=1
fail=""
step() { echo; echo "########## $1 ##########"; }
run() { local name="$1"; shift; if "$@" >/tmp/ci-local-step.out 2>&1; then echo "[OK] $name"; else echo "[FAIL] $name"; tail -25 /tmp/ci-local-step.out; fail="$fail $name"; fi; }

step "1 fmt";            run fmt cargo fmt --all -- --check
step "2 clippy";         run clippy cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
step "3 平台依赖边界"
for package in yunxi-core yunxi-cli; do
  forbidden="$(cargo tree -p "$package" --edges normal --prefix none --format '{p}' |
    awk '{ n=tolower($1); if (n ~ /^(kovi|onebot|sqlx|postgres|tokio-postgres|sea-orm|diesel)(-|$)/) print }')"
  if [[ -n "$forbidden" ]]; then echo "[FAIL] $package: $forbidden"; fail="$fail platform-deps"; else echo "[OK] $package"; fi
done
step "3.5 记忆引用对拍自检（夹具）"
# 这条路径在真机上要等"有注入键 + 有语料回复"的轮次攒够才跑得到，而"写好了但没跑过"
# 已经害过两次（§9.130/§9.131 里那两个 bug 就是这么藏的）。夹具让它在**每次本地全套**
# 里都跑，判据是夹具设计时就定好的数（观测 2 / 对照 0 / 标签 2 行）。
# `env -u DATABASE_URL`：本地这套脚本后面会把 DATABASE_URL 指向那个干净库的角色，
# 而**那个角色没有建库权限**（CI 里给的是镜像的超级用户，本机不是）。
# 自检要建一个一次性库，所以这里显式去掉它、用本机默认角色。
run "记忆引用对拍自检" env -u DATABASE_URL bash scripts/verify-memory-citation.sh --self-test
step "4 未接线公开面";    run wired ./scripts/ci-check-wired.sh
step "5 门禁用例名";      run gate-names ./scripts/ci-check-gate-names.sh
step "6 workspace 测试";  run tests cargo test --workspace --all-targets --locked
step "7 SSRF";            run ssrf ./scripts/ci-assert-tests-ran.sh image_security::tests::rejects_non_public_or_ambiguous_image_urls cargo test -p model --lib --locked image_security::tests::rejects_non_public_or_ambiguous_image_urls -- --exact
step "8 并发/黑盒";       run boundary cargo test -p model --features integration-tests --test boundary_integration --locked
step "9 指令台账";        run catalogue python3 scripts/ci-check-instruction-catalogue.py
step "10 文档纪律";       run docs python3 scripts/check-docs.py
step "11 release 构建";   run release cargo build --release --locked
step "12 供应链"
run ripsecrets ripsecrets --strict-ignore .
run audit cargo audit --deny warnings --ignore RUSTSEC-2024-0436
run deny cargo deny --all-features check

step "13 真库门禁（干净库：${DB_NAME}）"
if ! command -v createdb >/dev/null 2>&1; then
  echo "[SKIP] 没有 createdb（本机没装 PostgreSQL 客户端）——这一段是 CI 独有的门禁，缺了它本机就只是子集"
else
  dropdb --if-exists "$DB_NAME" >/dev/null 2>&1 || true
  if ! createdb "$DB_NAME" >/dev/null 2>&1; then
    echo "[FAIL] 建不出干净库 $DB_NAME —— 真库门禁整段跳过等于没跑"
    fail="$fail fresh-db"
  else
    psql -h 127.0.0.1 -d "$DB_NAME" -At -c \
      "grant all on database $DB_NAME to kovi_test; grant all on schema public to kovi_test;" >/dev/null 2>&1 || true
    export DATABASE_URL="$DB_URL"
    # 先编一次，免得 28 条用例各等一次编译。
    cargo test -p model --lib --locked --no-run >/tmp/ci-local-build.out 2>&1 || {
      echo "[FAIL] 真库门禁用例编不过"; tail -20 /tmp/ci-local-build.out; fail="$fail db-build"; }
    db_pass=0; db_fail=0
    while read -r t; do
      [ -z "$t" ] && continue
      if ./scripts/ci-assert-tests-ran.sh "$t" \
           cargo test -p model --lib --locked "$t" -- --ignored --exact >/tmp/ci-local-one.out 2>&1; then
        db_pass=$((db_pass + 1))
      else
        db_fail=$((db_fail + 1))
        echo "[FAIL] $t"
        grep -m1 -E 'panicked|42P01|error:' /tmp/ci-local-one.out | cut -c1-160
      fi
    done < <(cat <<'TESTS'
  admin::sticker_api::tests::sticker_api_round_trips_over_http
  agent_runs::tests::postgres_run_creation_and_claim_are_atomic
  agent_runtime::tests::postgres_goal_reservation_is_atomic_and_idempotent
  sticker_library::tests::configured_library_renders_a_sendable_image_segment
  yunxi::affect_store::tests::postgres_affect_store_round_trips_state
  yunxi::decision_shadow_ask::tests::a_late_replay_row_still_receives_the_reading
  yunxi::decision_shadow_ask::tests::the_counterfactual_reading_lands_without_touching_the_consulted_column
  yunxi::delivery_ledger::tests::postgres_concurrent_changed_envelopes_have_one_acquirer_and_one_conflict
  yunxi::delivery_ledger::tests::postgres_concurrent_identical_key_has_one_acquirer_and_one_replay_barrier
  yunxi::delivery_ledger::tests::postgres_conversation_deletion_blocks_then_rejects_a_send_commit
  yunxi::delivery_ledger::tests::postgres_definite_failure_retries_only_the_same_envelope
  yunxi::delivery_ledger::tests::postgres_owner_deletion_blocks_then_rejects_a_delivery_commit
  yunxi::delivery_ledger::tests::postgres_restart_blocks_a_committed_delivery
  yunxi::delivery_ledger::tests::postgres_restart_blocks_an_unknown_delivery
  yunxi::delivery_ledger::tests::postgres_reused_key_with_different_envelope_fails_closed
  yunxi::eval_metrics::tests::the_shadow_agreement_query_reads_the_real_ledger
  yunxi::goal_store::tests::postgres_goal_store_round_trips_crud
  yunxi::identity_store::tests::postgres_group_domain_deletion_removes_canonical_and_delivery_rows
  yunxi::identity_store::tests::postgres_identity_mapping_is_stable_and_race_safe
  yunxi::identity_store::tests::postgres_missing_person_deletion_rejects_another_person_direct_member
  yunxi::identity_store::tests::postgres_person_deletion_blocks_then_rejects_missing_direct_route_creation
  yunxi::identity_store::tests::postgres_person_domain_deletion_purges_only_attributable_delivery_rows
  yunxi::identity_store::tests::postgres_person_domain_deletion_removes_core_data_transactionally
  yunxi::identity_store::tests::postgres_person_domain_deletion_serializes_concurrent_owner_writes
  yunxi::identity_store::tests::postgres_person_erasure_spares_another_persons_direct_conversation
  yunxi::identity_store::tests::postgres_person_export_fails_closed_above_collection_limits
  yunxi::identity_store::tests::postgres_person_export_import_and_unlink_round_trip
  yunxi::identity_store::tests::postgres_person_import_rejects_identity_and_memory_conflicts_transactionally
  yunxi::identity_store::tests::postgres_person_import_waits_for_owner_lock
  yunxi::memory_migration::tests::postgres_backfill_is_idempotent_and_rollback_keeps_legacy_rows
  yunxi::memory_store::tests::core_memory_source_round_trips_and_unknown_stays_unknown
  yunxi::memory_store::tests::every_core_memory_kind_and_boundary_value_is_accepted_by_the_schema
  yunxi::memory_store::tests::kind_scoped_recall_ranks_within_the_wanted_kind_only
  yunxi::memory_store::tests::normalized_postgres_storage_round_trips
  yunxi::memory_store::tests::postgres_memory_v2_round_trips_person_and_conversation_scopes
  yunxi::memory_store::tests::profile_facts_survive_the_recent_window_and_retention
  yunxi::memory_store::tests::reinforcement_decays_by_the_strength_clock_before_raising
  yunxi::memory_trace_store::tests::postgres_memory_traces_round_trip_and_isolate_scopes
  yunxi::mind_store::tests::postgres_episode_put_compares_under_meta_lock_after_delete_replace
  yunxi::mind_store::tests::postgres_mind_store_contracts_are_durable_bounded_and_atomic
  yunxi::open_loop_store::tests::postgres_global_due_defer_removes_the_schedule
  yunxi::relation_store::tests::postgres_relation_nudge_honours_the_core_drift_dead_band
  yunxi::relation_store::tests::postgres_relation_nudge_sees_a_commit_that_landed_while_it_waited_for_the_lock
  yunxi::relation_store::tests::postgres_relation_store_reads_optional_state
  yunxi::wire_audit::tests::wire_audit_rows_round_trip_and_age_out
  yunxi::replay_store::tests::replay_rows_round_trip_and_respect_the_retention_window
  yunxi::activity_tests::the_disposition_reading_counts_the_ledger_by_spelling
  yunxi::memory_store::tests::recall_log_round_trips_and_cascades_with_the_memory
  health_check::tests::the_health_window_expression_resolves_with_a_bound_parameter
  yunxi::release_gate::tests::the_release_gate_only_blocks_on_real_failures
  yunxi::task_runner::tests::the_batch_records_the_trigger_its_caller_named
  yunxi::memory_store::tests::planted_facts_survive_high_importance_distractors
  yunxi::hygiene_verifiers::tests::the_hygiene_gates_follow_the_data_and_record_their_verdicts
  yunxi::prompt_gates::tests::the_prompt_gates_follow_the_wire_ledger
  yunxi::dialogue_store::tests::dialogue_samples_round_trip_and_respect_the_retention_window
  yunxi::dialogue_store::export_reader_tests::the_export_reader_and_formatter_agree_with_the_database
TESTS
)
    echo "[真库] 通过 $db_pass / 失败 $db_fail （名单来自 workflow，改过就重抽）"
    [ "$db_fail" -gt 0 ] && fail="$fail real-db-tests"
    if [ "$keep_db" -eq 0 ]; then dropdb --if-exists "$DB_NAME" >/dev/null 2>&1 || true; fi
  fi
fi

echo; echo "########## 失败项：${fail:-无} ##########"
[ -z "$fail" ] || exit 1
