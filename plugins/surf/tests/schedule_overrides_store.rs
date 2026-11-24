// SPDX-License-Identifier: GPL-3.0-only
//! `surf_task_overrides` 的真库往返：迁移、空表、三种覆盖、显式空名单。
//!
//! 没有 `DATABASE_URL` 时与其它 surf 集成测试一样跳过。

mod common;

use surf::pg;
use surf::schedule::{GREETING_TASK, SPARK_TASK, ScheduleBook};

#[tokio::test(flavor = "multi_thread")]
async fn schedule_overrides_round_trip() {
    let Some(db) = common::test_db("schedule_overrides").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    pg::migrate(&db.pool).await.expect("migrate twice");

    assert_eq!(
        pg::schedule::load(&db.pool).await.expect("empty load"),
        ScheduleBook::default(),
        "没有行时是干净的默认值，不是报错"
    );

    let mut book = ScheduleBook::default();
    book.set_daily(SPARK_TASK, "21:30").expect("daily");
    book.set_once(GREETING_TASK, 1_796_000_000_000.0);
    book.add_target(&[], "未定格的回忆").expect("target");
    book.set_skip(SPARK_TASK, "2026-11-25");
    book.set_pause_until(GREETING_TASK, 1_797_000_000_000.0);
    pg::schedule::store(&db.pool, &book).await.expect("store");

    let loaded = pg::schedule::load(&db.pool).await.expect("load");
    assert_eq!(
        loaded.daily_hhmm(SPARK_TASK, "22:00"),
        "21:30",
        "每日覆盖要能读回来"
    );
    assert_eq!(loaded.one_off(GREETING_TASK), 1_796_000_000_000.0);
    assert_eq!(loaded.skip_date(SPARK_TASK), "2026-11-25");
    assert_eq!(loaded.paused_until(GREETING_TASK), 1_797_000_000_000.0);
    assert_eq!(
        loaded.targets(&[]),
        vec!["未定格的回忆".to_string()],
        "名单覆盖要能读回来"
    );

    // `Some([])`（明确不发）和 `None`（不覆盖）是两种状态，不能都读成空。
    let mut empty = loaded.clone();
    empty
        .remove_target(&["未定格的回忆".to_string()], "未定格的回忆")
        .expect("remove");
    assert!(empty.targets(&["甲".to_string()]).is_empty());
    pg::schedule::store(&db.pool, &empty)
        .await
        .expect("store empty");
    let loaded = pg::schedule::load(&db.pool).await.expect("load empty");
    assert!(loaded.targets_overridden(), "显式空名单也是覆盖");
    assert!(loaded.targets(&["甲".to_string()]).is_empty());

    let mut cleared = loaded.clone();
    assert!(cleared.resume(GREETING_TASK));
    assert_eq!(cleared.paused_until(GREETING_TASK), 0.0);
    assert!(cleared.clear_targets());
    pg::schedule::store(&db.pool, &cleared)
        .await
        .expect("store cleared");
    let loaded = pg::schedule::load(&db.pool).await.expect("load cleared");
    assert!(!loaded.targets_overridden(), "清掉覆盖之后回到配置名单");
    assert_eq!(loaded.targets(&["甲".to_string()]), vec!["甲".to_string()]);

    db.drop_schema().await;
}
