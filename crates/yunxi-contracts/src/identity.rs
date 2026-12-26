// SPDX-License-Identifier: GPL-3.0-only
//! 统一身份、授权、代次围栏与跨空间人际关系契约（WP-A & WP-C）。
//!
//! 设计原则：
//! - 平台无关、零数据库依赖；
//! - 身份绑定带 `binding_version` 与 `revoked_at`，绑定轮换或撤销时旧授权自动失效；
//! - 关系熟络度（`Relationship`）跨空间延续，只影响语气与互动温度，**绝不赋予任何管理或发布权限**；
//! - 代次围栏（`GenerationFence`）保证停机切换后旧二进制/旧代次写入被直接拒绝。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DAY_MS: f64 = 86_400_000.0;
const EXCHANGE_HALF_LIFE_MS: f64 = 14.0 * DAY_MS;
const WARMTH_HALF_LIFE_MS: f64 = 7.0 * DAY_MS;

/// 智能体自身标识（同一份人格跨所有渠道共享唯一 AgentId）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentId(pub String);

/// 参与者主标识（跨群、跨 QQ / Minecraft / 语音统一指向同一个人）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PrincipalId(pub String);

/// 空间标识（群、私聊、Minecraft 世界、工坊）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SpaceId(pub String);

/// 会话标识。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConversationId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    Qq,
    Minecraft,
    VoiceCall,
    Workshop,
    LocalCli,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    Owner,
    Admin,
    Peer,
    SelfActor,
    System,
}

/// 外部平台账号到内部 [`PrincipalId`] 的版本化绑定。
///
/// 账号不等于本人：未验证绑定（`verified = false`）或已撤销绑定不可用于任何特权授权。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBinding {
    pub platform: PlatformKind,
    pub external_id: String,
    pub binding_version: u32,
    pub verified: bool,
    pub revoked_at: Option<i64>,
}

impl AccountBinding {
    pub fn is_active_for(&self, required_version: u32) -> bool {
        self.verified && self.revoked_at.is_none() && self.binding_version == required_version
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: PrincipalId,
    pub role: PrincipalRole,
    pub callable_name: String,
    pub bindings: Vec<AccountBinding>,
}

impl Principal {
    /// 查找该主体的最高有效绑定版本（若全部撤销或未验证返回 `None`）。
    pub fn active_binding_version(&self, platform: PlatformKind) -> Option<u32> {
        self.bindings
            .iter()
            .filter(|b| b.platform == platform && b.verified && b.revoked_at.is_none())
            .map(|b| b.binding_version)
            .max()
    }

    /// 撤销指定平台绑定（例如盗号、换号或撤权）。
    pub fn revoke_binding(
        &mut self,
        platform: PlatformKind,
        external_id: &str,
        now_ms: i64,
    ) -> bool {
        let mut changed = false;
        for b in &mut self.bindings {
            if b.platform == platform && b.external_id == external_id && b.revoked_at.is_none() {
                b.revoked_at = Some(now_ms);
                changed = true;
            }
        }
        changed
    }

    /// 轮换绑定版本：撤销旧版并写入新版本号。旧版本签发的 [`Grant`] 立即失效。
    pub fn rotate_binding(
        &mut self,
        platform: PlatformKind,
        external_id: &str,
        now_ms: i64,
    ) -> u32 {
        let next_ver = self
            .bindings
            .iter()
            .filter(|b| b.platform == platform && b.external_id == external_id)
            .map(|b| b.binding_version)
            .max()
            .unwrap_or(0)
            + 1;
        self.revoke_binding(platform, external_id, now_ms);
        self.bindings.push(AccountBinding {
            platform,
            external_id: external_id.to_string(),
            binding_version: next_ver,
            verified: true,
            revoked_at: None,
        });
        next_ver
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceKind {
    Group,
    DirectMessage,
    MinecraftWorld,
    Workshop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub id: SpaceId,
    pub kind: SpaceKind,
    pub platform: PlatformKind,
    pub external_key: String,
    pub member_count: Option<u32>,
    /// 可选安静时段（本地时间分钟数 `[start, end)`，例如 `(1410, 420)` 表示 23:30–07:00）。
    pub quiet_hours: Option<(u16, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub agent_id: AgentId,
    pub space_id: SpaceId,
    pub generation: u64,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    Speak,
    ProactiveOutreach,
    PublishQzone,
    PublishBlog,
    RelayToGroup,
    RunWorkshop,
    ControlMinecraft,
    CollectCadence,
}

impl GrantScope {
    /// 是否属于「仅主人可持有」的高危权限。第二管理员与熟人一律不可持有。
    pub const fn owner_only(self) -> bool {
        matches!(
            self,
            Self::PublishQzone
                | Self::PublishBlog
                | Self::RelayToGroup
                | Self::RunWorkshop
                | Self::ControlMinecraft
                | Self::CollectCadence
        )
    }
}

/// 绑定到主体与绑定版本的显式授权。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub principal_id: PrincipalId,
    pub platform: PlatformKind,
    pub binding_version: u32,
    pub scope: GrantScope,
    pub space_id: Option<SpaceId>,
    pub issued_at: i64,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantLedger {
    grants: Vec<Grant>,
}

impl GrantLedger {
    pub fn purge_space(&mut self, space: &SpaceId) {
        self.grants.retain(|g| g.space_id.as_ref() != Some(space));
    }

    pub fn issue(&mut self, grant: Grant) {
        self.grants.push(grant);
    }

    pub fn revoke(&mut self, grant_id: &str, now_ms: i64) -> bool {
        let mut revoked = false;
        for g in &mut self.grants {
            if g.id == grant_id && g.revoked_at.is_none() {
                g.revoked_at = Some(now_ms);
                revoked = true;
            }
        }
        revoked
    }

    pub fn revoke_all_for_principal(&mut self, principal_id: &PrincipalId, now_ms: i64) -> usize {
        let mut count = 0;
        for g in &mut self.grants {
            if &g.principal_id == principal_id && g.revoked_at.is_none() {
                g.revoked_at = Some(now_ms);
                count += 1;
            }
        }
        count
    }

    /// 严格 fail-closed 鉴权：检查角色边界、有效已验证绑定版本、空间范围、有效期与撤销状态。
    pub fn is_authorized(
        &self,
        principal: &Principal,
        scope: GrantScope,
        space_id: Option<&SpaceId>,
        now_ms: i64,
    ) -> bool {
        if scope.owner_only() && principal.role != PrincipalRole::Owner {
            return false;
        }
        self.grants.iter().any(|g| {
            if g.principal_id != principal.id || g.scope != scope {
                return false;
            }
            if g.revoked_at.is_some() {
                return false;
            }
            if let Some(exp) = g.expires_at
                && now_ms >= exp
            {
                return false;
            }
            if let Some(req_space) = &g.space_id
                && space_id != Some(req_space)
            {
                return false;
            }
            principal
                .bindings
                .iter()
                .any(|b| b.platform == g.platform && b.is_active_for(g.binding_version))
        })
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }
}

/// WP-C 代次围栏：单向停机切换后，旧代次进程的任何写入与外发必须被直接拒绝。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationFence {
    pub agent_id: AgentId,
    pub active_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleGenerationError {
    pub attempted: u64,
    pub active: u64,
}

impl GenerationFence {
    pub fn new(agent_id: AgentId, generation: u64) -> Self {
        Self {
            agent_id,
            active_generation: generation,
        }
    }

    /// 切换到下一代次（不可逆递增）。
    pub fn advance(&mut self) -> u64 {
        self.active_generation = self.active_generation.saturating_add(1);
        self.active_generation
    }

    /// 校验一次写入或动作提交是否来自当前活跃代次。
    pub fn verify_write(&self, generation: u64) -> Result<(), StaleGenerationError> {
        if generation == self.active_generation {
            Ok(())
        } else {
            Err(StaleGenerationError {
                attempted: generation,
                active: self.active_generation,
            })
        }
    }
}

/// 跨空间的真实人际熟络度层级。只影响表达与亲近感，**绝不参与权限判定**。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FamiliarityTier {
    Stranger,
    Acquaintance,
    Friendly,
    Close,
    Owner,
}

impl FamiliarityTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stranger => "陌生",
            Self::Acquaintance => "脸熟",
            Self::Friendly => "聊得来",
            Self::Close => "熟人",
            Self::Owner => "主人",
        }
    }
}

/// 芸汐对某个主体的跨空间关系状态（按时间自然衰减，可跨群与 MC 延续）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Relationship {
    pub principal_id: PrincipalId,
    pub exchanges_decayed: f64,
    pub brief_decayed: f64,
    /// 互动温度（`-1.0` 被冷落/嫌吵 ~ `+1.0` 聊得投缘），随时间缓慢回落到 0。
    pub warmth: f64,
    pub last_interaction_ms: i64,
    pub shared_spaces: Vec<SpaceId>,
    pub notable_traits: Vec<String>,
}

impl Relationship {
    pub fn new(principal_id: PrincipalId, now_ms: i64) -> Self {
        Self {
            principal_id,
            exchanges_decayed: 0.0,
            brief_decayed: 0.0,
            warmth: 0.0,
            last_interaction_ms: now_ms,
            shared_spaces: Vec::new(),
            notable_traits: Vec::new(),
        }
    }

    fn decay_factor(elapsed_ms: f64, half_life_ms: f64) -> f64 {
        if elapsed_ms <= 0.0 || !elapsed_ms.is_finite() {
            1.0
        } else {
            (-elapsed_ms / half_life_ms).exp2()
        }
    }

    /// 计算在 `now_ms` 时刻衰减后的真实来回次数与互动温度。
    pub fn snapshot_at(&self, now_ms: i64) -> (f64, f64, f64) {
        let elapsed = (now_ms.saturating_sub(self.last_interaction_ms)) as f64;
        let ex = (self.exchanges_decayed * Self::decay_factor(elapsed, EXCHANGE_HALF_LIFE_MS))
            .clamp(0.0, 24.0);
        let brief = (self.brief_decayed * Self::decay_factor(elapsed, EXCHANGE_HALF_LIFE_MS))
            .clamp(0.0, 24.0);
        let warmth =
            (self.warmth * Self::decay_factor(elapsed, WARMTH_HALF_LIFE_MS)).clamp(-1.0, 1.0);
        (ex, brief, warmth)
    }

    /// 记录一次真实的双向来回（不从单方面刷屏或围观推断交情）。
    pub fn record_reciprocal_exchange(
        &mut self,
        space_id: &SpaceId,
        short_reply: bool,
        warmth_delta: f64,
        now_ms: i64,
    ) {
        let (ex, brief, warmth) = self.snapshot_at(now_ms);
        self.exchanges_decayed = (ex + 1.0).min(24.0);
        self.brief_decayed = (brief + f64::from(short_reply)).min(24.0);
        self.warmth = (warmth + warmth_delta.clamp(-0.5, 0.5)).clamp(-1.0, 1.0);
        self.last_interaction_ms = now_ms;
        if !self.shared_spaces.contains(space_id) && self.shared_spaces.len() < 16 {
            self.shared_spaces.push(space_id.clone());
        }
    }

    /// 记录一次被冷落或被嫌吵的负反馈，降低互动温度，促使她保持克制。
    pub fn record_cold_shoulder(&mut self, penalty: f64, now_ms: i64) {
        let (ex, brief, warmth) = self.snapshot_at(now_ms);
        self.exchanges_decayed = ex;
        self.brief_decayed = brief;
        self.warmth = (warmth - penalty.abs().min(0.6)).clamp(-1.0, 1.0);
        self.last_interaction_ms = now_ms;
    }

    pub fn tier_at(&self, role: PrincipalRole, now_ms: i64) -> FamiliarityTier {
        if role == PrincipalRole::Owner {
            return FamiliarityTier::Owner;
        }
        let (ex, _, warmth) = self.snapshot_at(now_ms);
        if warmth < -0.35 {
            return FamiliarityTier::Stranger;
        }
        if ex >= 8.0 && warmth >= 0.25 {
            FamiliarityTier::Close
        } else if ex >= 3.0 && warmth >= 0.0 {
            FamiliarityTier::Friendly
        } else if ex >= 1.0 {
            FamiliarityTier::Acquaintance
        } else {
            FamiliarityTier::Stranger
        }
    }

    /// 面向情境卡的极简自然语言关系提示（不编造共同经历）。
    pub fn card_hint(&self, role: PrincipalRole, now_ms: i64) -> String {
        let (ex, brief, warmth) = self.snapshot_at(now_ms);
        let tier = self.tier_at(role, now_ms);
        let mut parts = vec![tier.label().to_string()];
        if role != PrincipalRole::Owner {
            if warmth <= -0.3 {
                parts.push("之前略冷淡，保持克制少打扰".into());
            } else if tier == FamiliarityTier::Close {
                parts.push("跨次聊过不少，语气可放松自然".into());
            } else if tier == FamiliarityTier::Stranger {
                parts.push("不太熟，礼貌慢热、话少些".into());
            }
        }
        if ex >= 2.5 && brief >= 0.7 * ex {
            parts.push("对方习惯短句".into());
        }
        parts.join("；")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RelationshipStore {
    by_principal: BTreeMap<PrincipalId, Relationship>,
}

impl RelationshipStore {
    pub fn purge_space(&mut self, space: &SpaceId) {
        self.by_principal.retain(|_, r| {
            let was_here = r.shared_spaces.contains(space);
            r.shared_spaces.retain(|s| s != space);
            !was_here || !r.shared_spaces.is_empty()
        });
    }

    pub fn get(&self, id: &PrincipalId) -> Option<&Relationship> {
        self.by_principal.get(id)
    }

    pub fn get_or_create(&mut self, id: PrincipalId, now_ms: i64) -> &mut Relationship {
        self.by_principal
            .entry(id.clone())
            .or_insert_with(|| Relationship::new(id, now_ms))
    }

    pub fn len(&self) -> usize {
        self.by_principal.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_principal.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner_principal() -> Principal {
        Principal {
            id: PrincipalId("p:owner".into()),
            role: PrincipalRole::Owner,
            callable_name: "云深".into(),
            bindings: vec![AccountBinding {
                platform: PlatformKind::Qq,
                external_id: "10001".into(),
                binding_version: 1,
                verified: true,
                revoked_at: None,
            }],
        }
    }

    fn admin_principal() -> Principal {
        Principal {
            id: PrincipalId("p:admin2".into()),
            role: PrincipalRole::Admin,
            callable_name: "二管".into(),
            bindings: vec![AccountBinding {
                platform: PlatformKind::Qq,
                external_id: "20002".into(),
                binding_version: 1,
                verified: true,
                revoked_at: None,
            }],
        }
    }

    fn peer_principal() -> Principal {
        Principal {
            id: PrincipalId("p:peer".into()),
            role: PrincipalRole::Peer,
            callable_name: "熟友".into(),
            bindings: vec![AccountBinding {
                platform: PlatformKind::Qq,
                external_id: "30003".into(),
                binding_version: 1,
                verified: true,
                revoked_at: None,
            }],
        }
    }

    /// 第二版第 15.1 节「克制与身份」合成测试：
    /// 1. 绑定轮换或撤销后，旧授权立即失效；
    /// 2. 第二管理员与高熟络度熟人绝不能获得主人专属权限；
    /// 3. 未验证绑定（账号不等于本人）不获授权。
    #[test]
    fn restraint_and_identity_enforce_binding_version_revocation_and_owner_boundary() {
        let mut owner = owner_principal();
        let admin = admin_principal();
        let peer = peer_principal();
        let dm = SpaceId("space:qq:private:10001".into());
        let now = 1_700_000_000_000;

        let mut ledger = GrantLedger::default();
        ledger.issue(Grant {
            id: "g-owner-pub".into(),
            principal_id: owner.id.clone(),
            platform: PlatformKind::Qq,
            binding_version: 1,
            scope: GrantScope::PublishQzone,
            space_id: Some(dm.clone()),
            issued_at: now,
            expires_at: Some(now + 60_000),
            revoked_at: None,
        });
        // 即使误给第二管理员或熟人签了 PublishQzone，owner_only 仍必须硬拒绝。
        ledger.issue(Grant {
            id: "g-admin-pub".into(),
            principal_id: admin.id.clone(),
            platform: PlatformKind::Qq,
            binding_version: 1,
            scope: GrantScope::PublishQzone,
            space_id: None,
            issued_at: now,
            expires_at: None,
            revoked_at: None,
        });
        ledger.issue(Grant {
            id: "g-peer-workshop".into(),
            principal_id: peer.id.clone(),
            platform: PlatformKind::Qq,
            binding_version: 1,
            scope: GrantScope::RunWorkshop,
            space_id: None,
            issued_at: now,
            expires_at: None,
            revoked_at: None,
        });

        assert!(ledger.is_authorized(&owner, GrantScope::PublishQzone, Some(&dm), now + 10));
        assert!(
            !ledger.is_authorized(&owner, GrantScope::PublishQzone, Some(&dm), now + 60_000),
            "过期授权必须失效"
        );
        assert!(
            !ledger.is_authorized(&admin, GrantScope::PublishQzone, Some(&dm), now + 10),
            "第二管理员不能冒领主人发布权"
        );
        assert!(
            !ledger.is_authorized(&peer, GrantScope::RunWorkshop, None, now + 10),
            "熟人绝不能获得工坊权限"
        );

        // 轮换主人绑定版本后，版本 1 的旧授权必须立即失效。
        let v2 = owner.rotate_binding(PlatformKind::Qq, "10001", now + 20);
        assert_eq!(v2, 2);
        assert!(
            !ledger.is_authorized(&owner, GrantScope::PublishQzone, Some(&dm), now + 25),
            "绑定轮换后旧版授权必须失效"
        );

        // 未验证账号（例如账号历史未验证来源）绝不可通过鉴权。
        let mut unverified_owner = owner_principal();
        unverified_owner.bindings[0].verified = false;
        assert!(!ledger.is_authorized(
            &unverified_owner,
            GrantScope::PublishQzone,
            Some(&dm),
            now + 10
        ));
    }

    /// 跨空间关系熟络度可跨群延续，但冷落会降温，且从不越权。
    #[test]
    fn cross_space_relationship_grows_decays_and_never_elevates_authority() {
        let peer = peer_principal();
        let group_a = SpaceId("space:qq:group:100".into());
        let group_b = SpaceId("space:qq:group:200".into());
        let now = 1_700_000_000_000;

        let mut store = RelationshipStore::default();
        let rel = store.get_or_create(peer.id.clone(), now);
        assert_eq!(rel.tier_at(peer.role, now), FamiliarityTier::Stranger);

        for i in 0..9 {
            let space = if i % 2 == 0 { &group_a } else { &group_b };
            rel.record_reciprocal_exchange(space, true, 0.12, now + i * 60_000);
        }
        assert_eq!(rel.shared_spaces.len(), 2);
        assert_eq!(
            rel.tier_at(peer.role, now + 9 * 60_000),
            FamiliarityTier::Close
        );
        assert!(
            rel.card_hint(peer.role, now + 9 * 60_000)
                .contains("对方习惯短句")
        );

        // 连续被冷落会降温，促使其保持克制。
        rel.record_cold_shoulder(0.45, now + 10 * 60_000);
        rel.record_cold_shoulder(0.45, now + 11 * 60_000);
        assert!(rel.tier_at(peer.role, now + 11 * 60_000) < FamiliarityTier::Close);

        // 两个月不互动自然衰减回冷启动。
        let two_months_later = now + (60.0 * DAY_MS) as i64;
        assert_eq!(
            rel.tier_at(peer.role, two_months_later),
            FamiliarityTier::Stranger
        );
    }

    /// WP-C 合成测试：旧代次写入必须被代次围栏拒绝。
    #[test]
    fn generation_fence_rejects_stale_generation_writes() {
        let mut fence = GenerationFence::new(AgentId("yunxi".into()), 1);
        assert!(fence.verify_write(1).is_ok());

        let next = fence.advance();
        assert_eq!(next, 2);
        assert_eq!(
            fence.verify_write(1),
            Err(StaleGenerationError {
                attempted: 1,
                active: 2,
            })
        );
        assert!(fence.verify_write(2).is_ok());
    }
}
