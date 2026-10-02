#![expect(
    dead_code,
    reason = "QQ canonical reference helpers are consumed by the Core bridge"
)]

use thiserror::Error;
use yunxi_core::{
    ConversationKind, ExternalConversation, ExternalIdentity, ExternalReferenceError, PlatformId,
};

const QQ_PLATFORM: &str = "qq";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QqReferenceError {
    #[error("{field} must be a positive QQ identifier")]
    NonPositiveId { field: &'static str },
    #[error(transparent)]
    InvalidExternalReference(#[from] ExternalReferenceError),
}

pub fn person(user_id: i64) -> Result<ExternalIdentity, QqReferenceError> {
    positive(user_id, "user_id")?;
    Ok(ExternalIdentity::new(platform()?, user_id.to_string())?)
}

pub fn group(group_id: i64) -> Result<ExternalConversation, QqReferenceError> {
    positive(group_id, "group_id")?;
    Ok(ExternalConversation::new(
        platform()?,
        format!("group:{group_id}"),
        ConversationKind::Group,
    )?)
}

pub fn direct(self_id: i64, peer_user_id: i64) -> Result<ExternalConversation, QqReferenceError> {
    positive(self_id, "self_id")?;
    positive(peer_user_id, "peer_user_id")?;
    Ok(ExternalConversation::new(
        platform()?,
        format!("direct:{self_id}:{peer_user_id}"),
        ConversationKind::Direct,
    )?)
}

/// **`group()` 的逆运算**：从外部会话键取回 QQ 群号。
///
/// 放在构造器隔壁，是因为这个格式（`group:123`）由本模块定义，解析也必须认同一份
/// 约定。2026-10-02 线上事故正是调用方按"裸整数"解析：`"group:641996763"` 在
/// `str::parse::<i64>()` 上必然失败，于是每一次群聊自主开口都被判成
/// `group_id_unresolved` 而跳过——12 小时里 29 次尝试，0 次开口。
///
/// 与 `group()` 一起看：那边 `format!` 出什么，这边就必须能读回来（有用例对拍）。
/// 注意**私聊的人 id 确实是裸整数**（见 `person()`），两者格式不同，不要混用。
pub(crate) fn group_id_from_external(external_id: &str) -> Option<i64> {
    external_id
        .strip_prefix("group:")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
}

fn platform() -> Result<PlatformId, ExternalReferenceError> {
    PlatformId::new(QQ_PLATFORM)
}

fn positive(value: i64, field: &'static str) -> Result<(), QqReferenceError> {
    if value <= 0 {
        return Err(QqReferenceError::NonPositiveId { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{QqReferenceError, direct, group, group_id_from_external, person};
    use yunxi_core::ConversationKind;

    #[test]
    fn qq_ids_have_stable_canonical_external_keys() {
        let person = person(123).expect("positive user id");
        let group = group(456).expect("positive group id");
        let direct = direct(789, 123).expect("positive direct ids");

        assert_eq!(person.platform().as_str(), "qq");
        assert_eq!(person.external_id(), "123");
        assert_eq!(group.external_id(), "group:456");
        assert_eq!(group.kind(), ConversationKind::Group);
        assert_eq!(direct.external_id(), "direct:789:123");
        assert_eq!(direct.kind(), ConversationKind::Direct);
    }

    /// **构造器写出来的键，解析器必须能原样读回来。**
    ///
    /// 这条把两侧钉在一起：`group()` 改成别的格式、或解析蹭回"裸整数"，
    /// 它都会红。线上真实取值取自 2026-10-02 生产库
    /// （`yunxi_external_conversations.external_id = 'group:641996763'`）。
    #[test]
    fn group_ids_round_trip_through_the_external_key() {
        let built = group(456).expect("positive group id");
        assert_eq!(group_id_from_external(built.external_id()), Some(456));

        // 线上原样：带前缀、两位数以上，曾经被 `parse::<i64>()` 判失败。
        assert_eq!(group_id_from_external("group:641996763"), Some(641_996_763));
        assert_eq!(group_id_from_external("group:751966140"), Some(751_966_140));

        // 缺前缀（即旧写法按裸整数解析的那一种）不是合法群键。
        assert_eq!(group_id_from_external("641996763"), None);
        assert_eq!(group_id_from_external("direct:789:123"), None);
        assert_eq!(group_id_from_external("group:"), None);
        assert_eq!(group_id_from_external("group:0"), None);
        assert_eq!(group_id_from_external("group:-5"), None);
        assert_eq!(group_id_from_external("group:abc"), None);
    }

    #[test]
    fn direct_keys_include_the_bot_and_cannot_collide_with_groups() {
        let first_bot = direct(10, 20).expect("valid direct key");
        let second_bot = direct(11, 20).expect("valid direct key");
        let group = group(20).expect("valid group key");

        assert_ne!(first_bot, second_bot);
        assert_ne!(first_bot.external_id(), group.external_id());
    }

    #[test]
    fn non_positive_qq_ids_are_rejected() {
        assert_eq!(
            person(0),
            Err(QqReferenceError::NonPositiveId { field: "user_id" })
        );
        assert_eq!(
            group(-1),
            Err(QqReferenceError::NonPositiveId { field: "group_id" })
        );
        assert_eq!(
            direct(0, 1),
            Err(QqReferenceError::NonPositiveId { field: "self_id" })
        );
        assert_eq!(
            direct(1, 0),
            Err(QqReferenceError::NonPositiveId {
                field: "peer_user_id"
            })
        );
    }
}
