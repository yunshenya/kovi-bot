// SPDX-License-Identifier: GPL-3.0-only
//! 定时任务覆盖的真库往返：它们现在存在 `surf_plans` 的 routine 行里。
//!
//! 没有 `DATABASE_URL` 时与其它 surf 集成测试一样跳过。

mod common;

use surf::persona::RolePack;
use surf::pg;
use surf::pg::session::Session;
use surf::plan;
use surf::rng::SeqRng;
use surf::schedule::{GREETING_TASK, SPARK_TASK, ScheduleBook};

async fn open(pool: &sqlx_postgres::PgPool) -> Session {
    Session::open(
        pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.5; 8])),
    )
    .await
    .expect("open")
}

#[tokio::test]
async fn plan_batch_rolls_back_a_running_claim_on_later_failure() {
    let Some(db) = common::test_db("plan_tx").await else {
        return;
    };
    pg::migrate(&db.pool).await.unwrap();
    let now = 1_793_000_000_000.0;
    let mut rows = plan::checkin_rows("private:7", now);
    pg::plan::store(&db.pool, &rows).await.unwrap();
    sqlx_core::query::query(
        "ALTER TABLE surf_plans ADD CONSTRAINT plan_test_fault
         CHECK (id <> 'checkin-1530' OR status <> 'running')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let run = plan::mark_running(&mut rows[0], now);
    plan::mark_running(&mut rows[1], now);
    let error = pg::plan::store(&db.pool, &rows).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().constraint(),
        Some("plan_test_fault")
    );
    let saved = pg::plan::load(&db.pool).await.unwrap();
    let first = &saved[plan::find(&saved, "checkin-1030").unwrap()];
    assert_eq!(plan::status_of(first), plan::STATUS_PLANNED);
    assert_eq!(plan::run_id(first), None);
    assert_eq!(first.get("attempts").to_number(), 0.);

    sqlx_core::query::query("ALTER TABLE surf_plans DROP CONSTRAINT plan_test_fault")
        .execute(&db.pool)
        .await
        .unwrap();
    pg::plan::store(&db.pool, &rows).await.unwrap();
    let saved = pg::plan::load(&db.pool).await.unwrap();
    assert_eq!(
        plan::run_id(&saved[plan::find(&saved, "checkin-1030").unwrap()]),
        Some(run)
    );
    db.drop_schema().await;
}

#[tokio::test]
async fn broken_verifications_require_review_without_replaying_or_blocking_valid_receipts() {
    let Some(db) = common::test_db("broken_verify").await else {
        return;
    };
    pg::migrate(&db.pool).await.unwrap();
    let run = uuid::Uuid::new_v4();
    sqlx_core::query::query(
        "INSERT INTO surf_plans (id,key,title,goal,due_at,status,verify,payload)
         SELECT id,'private:7',id,id,now(),status,verify,payload FROM (VALUES
           ('bad-json', 'running', 'true', 'null'::jsonb),
           ('missing-id', 'verifying', 'true', '[]'::jsonb),
           ('bad-id', 'verifying', 'true', jsonb_build_object('runId', 'bad')),
           ('blank', 'verifying', '  ', jsonb_build_object('runId', $1::text)),
           ('valid', 'verifying', 'true', jsonb_build_object('runId', $2::text)),
           ('legacy', 'done', '', '{}'::jsonb)
         ) AS cases(id,status,verify,payload)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(run.to_string())
    .execute(&db.pool)
    .await
    .unwrap();
    let mut session = open(&db.pool).await;
    assert!(session.host.plans_dirty);
    session.save_background().await.unwrap();
    drop(session);
    let saved = pg::plan::load(&db.pool).await.unwrap();
    let row = |id| &saved[plan::find(&saved, id).unwrap()];
    for id in ["bad-json", "missing-id", "bad-id", "blank"] {
        assert_eq!(plan::status_of(row(id)), plan::STATUS_BLOCKED, "{id}");
        assert!(
            row(id).get("payload").get("interruptedNotice").is_true(),
            "{id}"
        );
        assert!(
            row(id)
                .get("lastError")
                .to_string_or_empty()
                .contains("核对")
        );
    }
    assert_eq!(plan::status_of(row("legacy")), plan::STATUS_DONE);
    assert_eq!(plan::status_of(row("valid")), plan::STATUS_VERIFYING);
    assert_eq!(plan::run_id(row("valid")), Some(run));
    db.drop_schema().await;
}

#[tokio::test]
async fn finished_history_cannot_hide_a_live_reminder() {
    let Some(db) = common::test_db("history_limit").await else {
        return;
    };
    let now = 1_793_000_000_000.0;
    let mut s = open(&db.pool).await;
    let reminder = surf::plan::build_reminder("private:7", "记得看书", now + 60_000., now).unwrap();
    s.host.cfg.owner_qq = "7".into();
    let paused = now + 86_400_000.;
    s.host.schedules.set_pause_until(GREETING_TASK, paused);
    s.host.schedules_dirty = true;
    s.host.plans.push(reminder);
    s.host.plans_dirty = true;
    s.save_background().await.unwrap();
    drop(s);
    for count in [999_i32, 1000, 1001] {
        sqlx_core::query::query(
            "INSERT INTO surf_plans (id,key,kind,title,goal,due_at,status,updated_at)
             SELECT 'finished-'||i, 'private:7', 'reminder', 'finished', 'finished',
                    due_at, 'done', (SELECT max(updated_at) FROM surf_plans) + INTERVAL '1 day'
             FROM surf_plans CROSS JOIN generate_series($1,$2) i
             WHERE kind='reminder' AND status='planned'",
        )
        .bind(if count == 999 { 1 } else { count })
        .bind(count)
        .execute(&db.pool)
        .await
        .unwrap();
        let s = open(&db.pool).await;
        let i = plan::next_reminder(&s.host.plans, now + 61_000.).expect("旧提醒仍在");
        assert_eq!(s.host.plans[i].get("goal").as_str(), Some("记得看书"));
        assert_eq!(s.host.schedules.paused_until(GREETING_TASK), paused);
        assert_eq!(
            s.host
                .plans
                .iter()
                .filter(|row| plan::status_of(row) == plan::STATUS_DONE)
                .count(),
            (count as usize).min(1000)
        );
    }
    db.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_overrides_round_trip_through_plan_rows() {
    let Some(db) = common::test_db("schedule_overrides").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    pg::migrate(&db.pool).await.expect("migrate twice");

    let mut session = open(&db.pool).await;
    assert_eq!(
        session.host.schedules,
        ScheduleBook::default(),
        "没有 routine 行时是干净的默认值，不是报错"
    );
    session.host.cfg.owner_qq = "10001".into();
    session.host.cfg.greeting_hhmm = "08:00".into();

    let book = &mut session.host.schedules;
    book.set_daily(SPARK_TASK, "21:30").expect("daily");
    book.set_once(GREETING_TASK, 1_796_000_000_000.0);
    book.add_target(&[], "未定格的回忆").expect("target");
    book.set_skip(SPARK_TASK, "2026-11-25");
    book.set_pause_until(GREETING_TASK, 1_797_000_000_000.0);
    session.host.schedules_dirty = true;
    session.save_background().await.expect("save");

    let rows: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COUNT(*) FROM surf_plans WHERE kind = 'routine'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("routine rows");
    assert_eq!(rows, 2, "早安和续火花各一行");

    let checkins: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COUNT(*) FROM surf_plans WHERE kind = 'checkin'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("checkin rows");
    assert_eq!(checkins, 3, "三条自查窗口");

    let ids: Vec<String> = sqlx_core::query_scalar::query_scalar(
        "SELECT id FROM surf_plans WHERE kind = 'checkin' ORDER BY id",
    )
    .fetch_all(&db.pool)
    .await
    .expect("checkin ids");
    assert_eq!(ids, vec!["checkin-1030", "checkin-1530", "checkin-2030"]);

    let mut loaded = open(&db.pool).await;
    assert_eq!(
        loaded.host.schedules.daily_hhmm(SPARK_TASK, "22:00"),
        "21:30",
        "每日覆盖要能读回来"
    );
    assert_eq!(
        loaded.host.schedules.one_off(GREETING_TASK),
        1_796_000_000_000.0
    );
    assert_eq!(loaded.host.schedules.skip_date(SPARK_TASK), "2026-11-25");
    assert_eq!(
        loaded.host.schedules.paused_until(GREETING_TASK),
        1_797_000_000_000.0
    );
    assert_eq!(
        loaded.host.schedules.targets(&[]),
        vec!["未定格的回忆".to_string()],
        "名单覆盖要能读回来"
    );

    // `Some([])`（明确不发）和 `None`（不覆盖）是两种状态，不能都读成空。
    loaded.host.cfg.owner_qq = "10001".into();
    loaded
        .host
        .schedules
        .remove_target(&["未定格的回忆".to_string()], "未定格的回忆")
        .expect("remove");
    loaded.host.schedules_dirty = true;
    loaded.save_background().await.expect("store empty");
    let mut empty = open(&db.pool).await;
    assert!(
        empty.host.schedules.targets_overridden(),
        "显式空名单也是覆盖"
    );
    assert!(empty.host.schedules.targets(&["甲".to_string()]).is_empty());

    empty.host.cfg.owner_qq = "10001".into();
    assert!(empty.host.schedules.resume(GREETING_TASK));
    assert_eq!(empty.host.schedules.paused_until(GREETING_TASK), 0.0);
    assert!(empty.host.schedules.clear_targets());
    empty.host.schedules_dirty = true;
    empty.save_background().await.expect("store cleared");
    let cleared = open(&db.pool).await;
    assert!(
        !cleared.host.schedules.targets_overridden(),
        "清掉覆盖之后回到配置名单"
    );
    assert_eq!(
        cleared.host.schedules.targets(&["甲".to_string()]),
        vec!["甲".to_string()]
    );

    db.drop_schema().await;
}
