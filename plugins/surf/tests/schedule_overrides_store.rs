// SPDX-License-Identifier: GPL-3.0-only
//! 定时任务覆盖的真库往返：它们现在存在 `surf_plans` 的 routine 行里。
//!
//! 没有 `DATABASE_URL` 时与其它 surf 集成测试一样跳过。

mod common;

use surf::persona::RolePack;
use surf::pg;
use surf::pg::session::Session;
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
