//! 访问黑名单：哪些群 / 私聊不让她说话。
//!
//! 名单的唯一来源是 `surf_block_list`。写入后同时刷新两层——surf 的会话配置
//! （立即生效）与 kovi 的运行时名单（事件进入插件前就挡掉）。两层刷新的结果
//! 如实回给前端：只写库不算"已生效"。
//!
//! 权限：与后台其它接口同一套会话鉴权（挂在 `protected` 路由上）。

use super::{AdminState, ApiError};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use tracing::warn;

/// 备注最多多少个字符。它是给人看的标签，不是日志，不需要长文本。
const MAX_NOTE_CHARS: usize = 200;

#[derive(Deserialize)]
pub(crate) struct AddBlock {
    /// `group` 或 `friend`。
    kind: String,
    target_id: i64,
    #[serde(default)]
    note: String,
}

/// 列出当前黑名单。`created_at` 用 RFC3339（前端按本地时区显示）。
pub(crate) async fn list(State(_state): State<Arc<AdminState>>) -> Result<Json<Value>, ApiError> {
    let pool = pool()?;
    let rows = surf::pg::session::block_entries(pool)
        .await
        .map_err(ApiError::internal)?;

    let entries: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "kind": row.kind,
                "target_id": row.target_id,
                "note": row.note,
                "created_at": row
                    .created_at
                    .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                    .unwrap_or_default(),
            })
        })
        .collect();

    Ok(Json(json!({
        "mode": "blocklist",
        "entries": entries,
    })))
}

/// 加入黑名单。重复添加只更新备注（幂等），不会报"已存在"。
pub(crate) async fn add(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<AddBlock>,
) -> Result<Json<Value>, ApiError> {
    let kind = normalize_kind(&req.kind)?;
    if req.target_id <= 0 {
        return Err(ApiError::bad_request("号码必须是正整数"));
    }
    let note = normalize_note(&req.note)?;
    if kind == "friend" && protected_ids(&state).contains(&req.target_id) {
        return Err(ApiError::bad_request(
            "主人与管理员不能拉黑：那是唯一的运维通道",
        ));
    }

    let pool = pool()?;
    surf::pg::session::insert_block(pool, kind, req.target_id, &note)
        .await
        .map_err(ApiError::internal)?;

    Ok(Json(refreshed(&state).await))
}

/// 移出黑名单。名单里没有这一条时返回 404：界面刚刷新过却删不掉，
/// 通常说明别处已经改过了，让前端重拉比假装成功好。
pub(crate) async fn remove(
    State(state): State<Arc<AdminState>>,
    Path((kind, target_id)): Path<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    let kind = normalize_kind(&kind)?;
    if target_id <= 0 {
        return Err(ApiError::bad_request("号码必须是正整数"));
    }

    let pool = pool()?;
    let removed = surf::pg::session::delete_block(pool, kind, target_id)
        .await
        .map_err(ApiError::internal)?;
    if !removed {
        return Err(ApiError::not_found(format!(
            "{kind} {target_id} 不在黑名单里"
        )));
    }

    Ok(Json(refreshed(&state).await))
}

fn pool() -> Result<&'static sqlx_postgres::PgPool, ApiError> {
    crate::yunxi::database::pool_ref()
        .ok_or_else(|| ApiError::unavailable("PostgreSQL 连接池尚未初始化"))
}

fn normalize_kind(kind: &str) -> Result<&'static str, ApiError> {
    match kind.trim() {
        "group" => Ok("group"),
        "friend" => Ok("friend"),
        _ => Err(ApiError::bad_request("kind 只接受 group 或 friend")),
    }
}

/// 备注按**字符**限长：中文 200 个字是 600 字节，按字节卡会把正常备注误判成超长。
fn normalize_note(note: &str) -> Result<String, ApiError> {
    let note = note.trim();
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(ApiError::bad_request(format!(
            "备注最多 {MAX_NOTE_CHARS} 个字符"
        )));
    }
    Ok(note.to_string())
}

/// 主人 + 副管理员。永远不参与好友黑名单（与 kovi 层同一口径）。
fn protected_ids(state: &AdminState) -> BTreeSet<i64> {
    let mut ids = BTreeSet::new();
    let Some(bot) = state.bot.as_ref() else {
        return ids;
    };
    if let Ok(owner) = bot.get_main_admin() {
        ids.insert(owner);
    }
    if let Ok(admins) = bot.get_deputy_admins() {
        ids.extend(admins);
    }
    ids
}

/// 写库之后刷新运行时，并把"是否真的热加载上"写进响应。
async fn refreshed(state: &AdminState) -> Value {
    if let Some(bot) = state.bot.clone() {
        crate::sync_plugin_block_list(&bot).await;
    }
    match crate::surf_entry::reload_access().await {
        Ok(crate::surf_entry::AccessReload::Scheduled) => json!({
            "ok": true,
            "applied": false,
            "pending": true,
            "warning": "名单已保存；她正在跑一个回合，这一轮结束后自动生效",
        }),
        Ok(_) => json!({ "ok": true, "applied": true }),
        Err(error) => {
            // 细节只进日志：接口回给浏览器的是运维能据以行动的一句结论。
            warn!("访问黑名单已写入，但热加载当前会话失败: {error}");
            json!({
                "ok": true,
                "applied": false,
                "warning": "名单已保存，但当前会话热加载失败；重启后生效，详见服务端日志",
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_NOTE_CHARS, normalize_kind, normalize_note};

    /// 只认两个 kind：拼错（例如 `gropu`）必须报错，而不是静默写进一条永不生效的行。
    /// 变异：把 `_ => Err(...)` 改成 `_ => Ok("group")` → 本条红。
    #[test]
    fn kind_must_be_group_or_friend() {
        assert_eq!(normalize_kind("group").unwrap(), "group");
        assert_eq!(normalize_kind(" friend ").unwrap(), "friend");
        assert!(normalize_kind("gropu").is_err());
        assert!(normalize_kind("").is_err());
    }

    /// 备注长度按**字符**算：中文备注 200 个字是 600 字节，按字节卡会误伤。
    /// 变异：把 `chars().count()` 换成 `len()` → 第一条断言红。
    #[test]
    fn note_limit_counts_characters() {
        let note = "鱼".repeat(MAX_NOTE_CHARS);
        assert!(note.len() > MAX_NOTE_CHARS, "字节数应大于字符数");
        assert!(normalize_note(&note).is_ok(), "200 个汉字应当接受");
        assert!(
            normalize_note(&"鱼".repeat(MAX_NOTE_CHARS + 1)).is_err(),
            "201 个汉字应当拒绝"
        );
        assert_eq!(normalize_note("  刷屏  ").expect("trim"), "刷屏");
    }
}
