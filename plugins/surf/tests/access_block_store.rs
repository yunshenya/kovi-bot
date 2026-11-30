// SPDX-License-Identifier: GPL-3.0-only
//! 访问黑名单的存取契约：后台写、会话读、删掉后重新装载。
//!
//! 这是黑名单机制里唯一会碰真库的一格（没有 `DATABASE_URL` 时跳过）。
//! 变异点：
//!   - `load_blocks` 漏掉 `friend` 分支 → `deny_private` 断言红；
//!   - `reload_access` 不清空旧名单 → 删掉后仍被挡，最后一条 key_allowed 红；
//!   - `delete_block` 恒返回 true → 第二次删除的 `false` 断言红。

mod common;

use surf::persona::RolePack;
use surf::pg;
use surf::pg::session::Session;
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;

#[tokio::test(flavor = "multi_thread")]
async fn block_store_round_trips_and_reload_applies() {
    let Some(db) = common::test_db("access_block").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");

    pg::session::insert_block(&db.pool, "group", 42, "刷屏")
        .await
        .expect("insert group");
    pg::session::insert_block(&db.pool, "friend", 7, "")
        .await
        .expect("insert friend");
    // 同一条再写一次只更新备注，不会报错也不会多一行。
    pg::session::insert_block(&db.pool, "group", 42, "更吵了")
        .await
        .expect("upsert group");

    let entries = pg::session::block_entries(&db.pool).await.expect("entries");
    assert_eq!(entries.len(), 2, "{entries:?}");
    let group = entries
        .iter()
        .find(|entry| entry.kind == "group")
        .expect("group row");
    assert_eq!(group.note, "更吵了");

    // 打开会话：`Session::open` 会把黑名单装进 HostCfg，名单之外默认放行。
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.0; 4])),
    )
    .await
    .expect("open session");
    session.host.cfg.rollout = RolloutStage::Full;
    assert_eq!(session.host.cfg.deny_groups, vec!["42".to_string()]);
    assert_eq!(session.host.cfg.deny_private, vec!["7".to_string()]);

    // 删掉之后 reload，名单要真的消失（不是只写库）。
    assert!(
        pg::session::delete_block(&db.pool, "group", 42)
            .await
            .expect("delete")
    );
    session.reload_access().await.expect("reload");
    assert!(
        session.host.cfg.deny_groups.is_empty(),
        "删掉后不该还留在会话配置里: {:?}",
        session.host.cfg.deny_groups
    );
    assert_eq!(session.host.cfg.deny_private, vec!["7".to_string()]);

    // 再删同一条：调用方据此回 404，不能假装删成功。
    assert!(
        !pg::session::delete_block(&db.pool, "group", 42)
            .await
            .expect("delete again")
    );

    db.drop_schema().await;
}
