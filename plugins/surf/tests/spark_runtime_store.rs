// SPDX-License-Identifier: GPL-3.0-only
//! `surf_spark_runtime` 的真库往返：迁移、空表、覆盖写、重启后的瞬时标记。
//!
//! 没有 `DATABASE_URL` 时与其它 surf 集成测试一样跳过。

mod common;

use surf::pg;
use surf::spark::{SparkLastResult, SparkRuntime};

fn sample() -> SparkRuntime {
    SparkRuntime {
        sent_date: "2026-12-03".into(),
        retry_at: 1_796_000_000_000.0,
        // 崩溃前留下的瞬时标记：读回来必须是 false。
        running: true,
        login_offered_at: 1_795_999_000_000.0,
        login_polling: true,
        last_result: Some(SparkLastResult {
            at: 1_795_998_000_000.0,
            at_text: "12-03 22:01".into(),
            ok: false,
            summary: "失败 1（小明：没找到会话）".into(),
        }),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn spark_runtime_round_trips_and_settles_after_restart() {
    let Some(db) = common::test_db("spark_runtime").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    pg::migrate(&db.pool).await.expect("migrate twice");

    assert_eq!(
        pg::spark::load(&db.pool).await.expect("empty load"),
        SparkRuntime::default(),
        "没有行时是干净的默认值，不是报错"
    );

    pg::spark::store(&db.pool, &sample()).await.expect("store");
    let loaded = pg::spark::load(&db.pool).await.expect("load");
    assert_eq!(loaded.sent_date, "2026-12-03");
    assert_eq!(loaded.retry_at, 1_796_000_000_000.0);
    assert_eq!(loaded.login_offered_at, 1_795_999_000_000.0);
    assert!(!loaded.running, "重启后不能认为任务还在跑");
    assert!(!loaded.login_polling, "重启后不能认为还在等扫码");
    let last = loaded.last_result.clone().expect("上次结果要留着");
    assert!(!last.ok);
    assert_eq!(last.at_text, "12-03 22:01");
    assert_eq!(last.summary, "失败 1（小明：没找到会话）");

    // 覆盖写：单行表不能越长越多。
    let mut next = loaded.clone();
    next.sent_date = "2026-12-04".into();
    next.retry_at = 0.0;
    next.last_result = None;
    pg::spark::store(&db.pool, &next).await.expect("store 2");
    let loaded = pg::spark::load(&db.pool).await.expect("load 2");
    assert_eq!(loaded.sent_date, "2026-12-04");
    assert_eq!(loaded.retry_at, 0.0);
    assert_eq!(loaded.last_result, None, "清空上次结果要真的清掉");

    db.drop_schema().await;
}
