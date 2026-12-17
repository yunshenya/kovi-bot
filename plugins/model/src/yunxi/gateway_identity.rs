// SPDX-License-Identifier: GPL-3.0-only
//! WP-A 网关侧只读身份与空间映射。
//!
//! 将 QQ 网关的 `group:<id>` / `private:<id>`、发言人 QQ 号与主/管名单映射为
//! [`yunxi_contracts::identity`] 内部强类型 ID，沿用 [`surf::admin_identity::owner_tag`]
//! 区分主人与第二管理员；**纯只读映射**，不改变现有发言与发布权限。

use yunxi_contracts::identity::{
    AccountBinding, AgentId, Conversation, ConversationId, PlatformKind, Principal, PrincipalId,
    PrincipalRole, Space, SpaceId, SpaceKind,
};

pub const DEFAULT_AGENT_ID: &str = "agent:yunxi";

/// 映射 QQ 会话键（`group:<id>` 或 `private:<id>`）到内部 [`Space`] 与 [`Conversation`]。
pub(crate) fn map_qq_space(
    key: &str,
    member_count: Option<u32>,
    generation: u64,
) -> Option<(Space, Conversation)> {
    let (kind, raw_id) = if let Some(id) = key.strip_prefix("group:") {
        (SpaceKind::Group, id)
    } else {
        let id = key.strip_prefix("private:")?;
        (SpaceKind::DirectMessage, id)
    };
    let raw_id = raw_id.trim();
    if raw_id.is_empty() || !raw_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let space_id = SpaceId(format!("space:qq:{key}"));
    let quiet_hours = match kind {
        SpaceKind::DirectMessage => Some((23 * 60 + 30, 7 * 60)),
        _ => None,
    };
    let space = Space {
        id: space_id.clone(),
        kind,
        platform: PlatformKind::Qq,
        external_key: key.to_string(),
        member_count,
        quiet_hours,
    };
    let conversation = Conversation {
        id: ConversationId(format!("conv:qq:{key}")),
        agent_id: AgentId(DEFAULT_AGENT_ID.into()),
        space_id,
        generation,
        active: true,
    };
    Some((space, conversation))
}

/// 只读映射 QQ 账号到内部 [`Principal`]，沿用 `surf::admin_identity::owner_tag` 区分主人与第二管理员。
pub(crate) fn map_qq_principal(
    user_id: &str,
    display_name: &str,
    owner_qq: &str,
    admin_qqs: &[String],
    self_qq: &str,
    verified: bool,
) -> Principal {
    let uid = user_id.trim();
    let role = if !self_qq.trim().is_empty() && uid == self_qq.trim() {
        PrincipalRole::SelfActor
    } else if !owner_qq.trim().is_empty()
        && surf::admin_identity::owner_tag(owner_qq, uid) == "主人"
    {
        PrincipalRole::Owner
    } else if admin_qqs.iter().any(|a| a.trim() == uid) {
        PrincipalRole::Admin
    } else {
        PrincipalRole::Peer
    };
    let callable = display_name.trim();
    Principal {
        id: PrincipalId(format!("principal:qq:{uid}")),
        role,
        callable_name: if callable.is_empty() {
            uid.to_string()
        } else {
            callable.chars().take(16).collect()
        },
        bindings: vec![AccountBinding {
            platform: PlatformKind::Qq,
            external_id: uid.to_string(),
            binding_version: 1,
            verified,
            revoked_at: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_owner_second_admin_self_and_peer_without_conflating_roles() {
        let admins = vec!["10001".to_string(), "20002".to_string()];
        let owner = map_qq_principal("10001", "云深", "10001", &admins, "99999", true);
        let second_admin = map_qq_principal("20002", "二管", "10001", &admins, "99999", true);
        let peer = map_qq_principal("30003", "群友", "10001", &admins, "99999", true);
        let self_actor = map_qq_principal("99999", "芸汐", "10001", &admins, "99999", true);

        assert_eq!(owner.role, PrincipalRole::Owner);
        assert_eq!(second_admin.role, PrincipalRole::Admin);
        assert_eq!(peer.role, PrincipalRole::Peer);
        assert_eq!(self_actor.role, PrincipalRole::SelfActor);
        assert_eq!(owner.id, PrincipalId("principal:qq:10001".into()));
    }

    #[test]
    fn maps_group_and_private_keys_and_rejects_malformed_keys() {
        let (group, gconv) = map_qq_space("group:556677", Some(42), 3).expect("group");
        assert_eq!(group.kind, SpaceKind::Group);
        assert_eq!(group.member_count, Some(42));
        assert_eq!(gconv.generation, 3);

        let (dm, _) = map_qq_space("private:10001", None, 3).expect("dm");
        assert_eq!(dm.kind, SpaceKind::DirectMessage);
        assert_eq!(dm.quiet_hours, Some((23 * 60 + 30, 7 * 60)));

        assert!(map_qq_space("group:abc", None, 1).is_none());
        assert!(map_qq_space("other:123", None, 1).is_none());
    }
}
