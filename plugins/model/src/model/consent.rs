//! 主人对高风险 QQ 动作的单次同意。
//!
//! 记录只活在宿主进程里，不进 `yunxi-core`，也不写 `bot.conf.override.toml`。
//! 高档一律 `single_use`：过期、指纹不符、已消费、主人对不上，都不执行、不续期、
//! 不降级成照样发送。模型不能自己签发；只有主人在私聊送回确认码才写入记录。

use crate::config::{self, ConsentConfig};
use kovi::RuntimeBot;
use sha2::{Digest, Sha256};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

pub(crate) const CONFIRM_CODE_LEN: usize = 8;
const MAX_LIVE: usize = 64;
const PREVIEW_CHARS: usize = 40;

/// 与设计草案第 3 节对应的稳定动作类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionClass {
    GroupMessageSend,
    PrivateMessageSend,
    CallDial,
}

impl ActionClass {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::GroupMessageSend => "qq.group.message.send",
            Self::PrivateMessageSend => "qq.private.message.send",
            Self::CallDial => "qq.call.dial",
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::GroupMessageSend => "跨群发言",
            Self::PrivateMessageSend => "给好友发私聊",
            Self::CallDial => "外呼",
        }
    }

    fn not_done(self) -> &'static str {
        match self {
            Self::CallDial => "没有拨出",
            Self::GroupMessageSend | Self::PrivateMessageSend => "没有发送",
        }
    }

    fn window(self, config: &ConsentConfig) -> Duration {
        match self {
            Self::GroupMessageSend => config.group_message_ttl(),
            Self::PrivateMessageSend => config.private_message_ttl(),
            Self::CallDial => config.call_ttl(),
        }
    }
}

/// 同意绑在哪一种目标上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeKind {
    Group,
    User,
    Call,
}

impl ScopeKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::User => "user",
            Self::Call => "call",
        }
    }

    fn label(self, id: i64) -> String {
        match self {
            Self::Group => format!("群 {id}"),
            Self::User => format!("好友 {id}"),
            Self::Call => format!("通话对端 {id}"),
        }
    }
}

/// 这一次想执行的动作。指纹覆盖动作类、目标、正文（外呼没有正文）和额外绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HighRiskAction {
    class: ActionClass,
    scope_kind: ScopeKind,
    scope_id: i64,
    body: Option<String>,
    binding: String,
}

impl HighRiskAction {
    #[must_use]
    pub(crate) fn group_message(group_id: i64, body: &str, collect_minutes: Option<u64>) -> Self {
        Self {
            class: ActionClass::GroupMessageSend,
            scope_kind: ScopeKind::Group,
            scope_id: group_id,
            body: Some(body.to_string()),
            binding: match collect_minutes {
                Some(minutes) => format!("collect:{minutes}"),
                None => "collect:none".to_string(),
            },
        }
    }

    #[must_use]
    pub(crate) fn private_message(user_id: i64, body: &str) -> Self {
        Self {
            class: ActionClass::PrivateMessageSend,
            scope_kind: ScopeKind::User,
            scope_id: user_id,
            body: Some(body.to_string()),
            binding: String::new(),
        }
    }

    #[must_use]
    pub(crate) fn call(peer: i64) -> Self {
        Self {
            class: ActionClass::CallDial,
            scope_kind: ScopeKind::Call,
            scope_id: peer,
            body: None,
            binding: String::new(),
        }
    }

    fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.class.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(self.scope_kind.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(self.scope_id.to_le_bytes());
        hasher.update([0]);
        if let Some(body) = &self.body {
            hasher.update(body.as_bytes());
        }
        hasher.update([0]);
        hasher.update(self.binding.as_bytes());
        hex_encode(&hasher.finalize())
    }

    fn preview(&self) -> String {
        let Some(body) = &self.body else {
            return "（外呼，无正文）".to_string();
        };
        let mut preview: String = body.chars().take(PREVIEW_CHARS).collect();
        if body.chars().count() > PREVIEW_CHARS {
            preview.push('…');
        }
        preview
    }
}

/// 签发或核销时的主人身份。`person_id` 未配置时为空，退回 Kovi 主管理员。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerIdentity {
    pub(crate) qq: i64,
    pub(crate) person_id: Option<Uuid>,
}

impl OwnerIdentity {
    #[must_use]
    pub(crate) const fn new(qq: i64, person_id: Option<Uuid>) -> Self {
        Self { qq, person_id }
    }

    fn matches_grant(&self, grantor_qq: i64, grantor_person_id: Option<Uuid>) -> bool {
        self.qq == grantor_qq && self.person_id == grantor_person_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsentReason {
    Missing,
    Expired,
    FingerprintMismatch,
    Consumed,
    OwnerMismatch,
    CommitRejected,
    OwnerUnresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsentBlocked {
    reason: ConsentReason,
    message: String,
    confirm_code: Option<String>,
    challenge_expires_at: Option<SystemTime>,
}

impl ConsentBlocked {
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn reason(&self) -> ConsentReason {
        self.reason
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn confirm_code(&self) -> Option<&str> {
        self.confirm_code.as_deref()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn challenge_expires_at(&self) -> Option<SystemTime> {
        self.challenge_expires_at
    }
}

impl std::fmt::Display for ConsentBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ConsentBlocked {}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantView {
    pub(crate) grantor_qq: i64,
    pub(crate) grantor_person_id: Option<Uuid>,
    pub(crate) action: ActionClass,
    pub(crate) scope_kind: ScopeKind,
    pub(crate) scope_id: i64,
    pub(crate) payload_fingerprint: String,
    pub(crate) expires_at: SystemTime,
    pub(crate) consumed_at: Option<SystemTime>,
    pub(crate) created_at: SystemTime,
    pub(crate) single_use: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsentMode {
    SingleUse,
}

struct Challenge {
    code: String,
    fingerprint: String,
    action: ActionClass,
    scope_kind: ScopeKind,
    scope_id: i64,
    preview: String,
    window: Duration,
    expires_at: SystemTime,
}

struct Grant {
    id: String,
    grantor_qq: i64,
    grantor_person_id: Option<Uuid>,
    action: ActionClass,
    scope_kind: ScopeKind,
    scope_id: i64,
    payload_fingerprint: String,
    mode: ConsentMode,
    expires_at: SystemTime,
    consumed_at: Option<SystemTime>,
    /// 写入时刻。核销只看过期和是否已消费；测试会读它，确认窗口从签发时起算。
    #[allow(dead_code)]
    created_at: SystemTime,
}

struct Permit {
    grant_id: String,
}

struct LedgerInner {
    challenges: Vec<Challenge>,
    grants: Vec<Grant>,
}

/// 进程内同意表。短窗口、单次使用，重启即失效（失败即关闭）。
pub(crate) struct Ledger {
    inner: Mutex<LedgerInner>,
}

impl Ledger {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(LedgerInner {
                challenges: Vec::new(),
                grants: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LedgerInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 查找一份仍有效的单次同意并立即消费。没有、过期、指纹不符或已用过都拒绝。
    pub(crate) fn take(
        &self,
        owner: &OwnerIdentity,
        action: &HighRiskAction,
        now: SystemTime,
        ttl: Duration,
    ) -> Result<(), ConsentBlocked> {
        let permit = self.decide(owner, action, now, ttl)?;
        self.commit(permit, owner, action, now, ttl)
    }

    fn decide(
        &self,
        owner: &OwnerIdentity,
        action: &HighRiskAction,
        now: SystemTime,
        ttl: Duration,
    ) -> Result<Permit, ConsentBlocked> {
        let mut guard = self.lock();
        prune(&mut guard, now);
        let fingerprint = action.fingerprint();
        if let Some(permit) = live_permit(&guard, owner, action, &fingerprint, now) {
            return Ok(permit);
        }
        let reason = denial_reason(&guard, owner, action, &fingerprint, now);
        let challenge = ensure_challenge(&mut guard, action, &fingerprint, now, ttl);
        Err(blocked(
            reason,
            action,
            Some(challenge.code.as_str()),
            Some(challenge.expires_at),
            ttl,
        ))
    }

    fn commit(
        &self,
        permit: Permit,
        owner: &OwnerIdentity,
        action: &HighRiskAction,
        now: SystemTime,
        ttl: Duration,
    ) -> Result<(), ConsentBlocked> {
        let mut guard = self.lock();
        prune(&mut guard, now);
        let Some(grant) = guard
            .grants
            .iter_mut()
            .find(|grant| grant.id == permit.grant_id)
        else {
            let fingerprint = action.fingerprint();
            let challenge = ensure_challenge(&mut guard, action, &fingerprint, now, ttl);
            return Err(blocked(
                ConsentReason::CommitRejected,
                action,
                Some(challenge.code.as_str()),
                Some(challenge.expires_at),
                ttl,
            ));
        };
        if !owner.matches_grant(grant.grantor_qq, grant.grantor_person_id) {
            return Err(blocked(
                ConsentReason::OwnerMismatch,
                action,
                None,
                None,
                ttl,
            ));
        }
        if grant.consumed_at.is_some() {
            return Err(blocked(ConsentReason::Consumed, action, None, None, ttl));
        }
        if now >= grant.expires_at {
            // 过期只拒绝，不改 expires_at，也不写成已消费。
            return Err(blocked(ConsentReason::Expired, action, None, None, ttl));
        }
        grant.consumed_at = Some(now);
        Ok(())
    }

    /// 主人用确认码签发一条单次同意。不是主人、码不对、过期：不写入、不续期。
    pub(crate) fn accept_confirmation(
        &self,
        confirmer_is_owner: bool,
        confirmer: &OwnerIdentity,
        code: &str,
        now: SystemTime,
    ) -> Result<String, ConsentBlocked> {
        if !confirmer_is_owner {
            return Err(ConsentBlocked {
                reason: ConsentReason::OwnerMismatch,
                message: "只有主人能签发这次同意。副管理员确认不会放行。".to_string(),
                confirm_code: None,
                challenge_expires_at: None,
            });
        }
        let mut guard = self.lock();
        // 先认码再清理：过期的确认码要说「过期、没有续期」，不能和根本没签发过混成一类。
        let code = code.to_ascii_lowercase();
        let Some(index) = guard
            .challenges
            .iter()
            .position(|challenge| challenge.code == code)
        else {
            prune(&mut guard, now);
            return Err(ConsentBlocked {
                reason: ConsentReason::Missing,
                message: "没有这个确认码，动作没有放行。".to_string(),
                confirm_code: None,
                challenge_expires_at: None,
            });
        };
        if now >= guard.challenges[index].expires_at {
            guard.challenges.remove(index);
            prune(&mut guard, now);
            return Err(ConsentBlocked {
                reason: ConsentReason::Expired,
                message: "确认码已过期，没有续期，动作没有放行。".to_string(),
                confirm_code: None,
                challenge_expires_at: None,
            });
        }
        let challenge = guard.challenges.remove(index);
        prune(&mut guard, now);
        let expires_at = now + challenge.window;
        guard.grants.push(Grant {
            id: Uuid::new_v4().simple().to_string(),
            grantor_qq: confirmer.qq,
            grantor_person_id: confirmer.person_id,
            action: challenge.action,
            scope_kind: challenge.scope_kind,
            scope_id: challenge.scope_id,
            payload_fingerprint: challenge.fingerprint,
            mode: ConsentMode::SingleUse,
            expires_at,
            consumed_at: None,
            created_at: now,
        });
        bound(&mut guard.grants, MAX_LIVE, |grant| grant.expires_at);
        let minutes = challenge.window.as_secs().div_ceil(60).max(1);
        let target = challenge.scope_kind.label(challenge.scope_id);
        Ok(match challenge.action {
            ActionClass::CallDial => format!(
                "已记下你的单次同意：{}，目标 {target}。{minutes} 分钟内有效，只能用一次。请再让我拨这一次。",
                challenge.action.label()
            ),
            ActionClass::GroupMessageSend | ActionClass::PrivateMessageSend => format!(
                "已记下你的单次同意：{}，目标 {target}，正文「{}」。{minutes} 分钟内有效，只能用一次。请再让我发这一次。",
                challenge.action.label(),
                challenge.preview
            ),
        })
    }

    #[cfg(test)]
    fn grants(&self) -> Vec<GrantView> {
        self.lock()
            .grants
            .iter()
            .map(|grant| GrantView {
                grantor_qq: grant.grantor_qq,
                grantor_person_id: grant.grantor_person_id,
                action: grant.action,
                scope_kind: grant.scope_kind,
                scope_id: grant.scope_id,
                payload_fingerprint: grant.payload_fingerprint.clone(),
                expires_at: grant.expires_at,
                consumed_at: grant.consumed_at,
                created_at: grant.created_at,
                single_use: grant.mode == ConsentMode::SingleUse,
            })
            .collect()
    }

    #[cfg(test)]
    fn clear(&self) {
        let mut guard = self.lock();
        guard.challenges.clear();
        guard.grants.clear();
    }
}

fn live_permit(
    guard: &LedgerInner,
    owner: &OwnerIdentity,
    action: &HighRiskAction,
    fingerprint: &str,
    now: SystemTime,
) -> Option<Permit> {
    guard.grants.iter().find_map(|grant| {
        let matches = grant.mode == ConsentMode::SingleUse
            && grant.action == action.class
            && grant.scope_kind == action.scope_kind
            && grant.scope_id == action.scope_id
            && grant.payload_fingerprint == fingerprint
            && grant.consumed_at.is_none()
            && now < grant.expires_at
            && owner.matches_grant(grant.grantor_qq, grant.grantor_person_id);
        matches.then(|| Permit {
            grant_id: grant.id.clone(),
        })
    })
}

fn denial_reason(
    guard: &LedgerInner,
    owner: &OwnerIdentity,
    action: &HighRiskAction,
    fingerprint: &str,
    now: SystemTime,
) -> ConsentReason {
    let same_fingerprint: Vec<_> = guard
        .grants
        .iter()
        .filter(|grant| {
            grant.action == action.class
                && grant.scope_kind == action.scope_kind
                && grant.scope_id == action.scope_id
                && grant.payload_fingerprint == fingerprint
        })
        .collect();
    if same_fingerprint
        .iter()
        .any(|grant| !owner.matches_grant(grant.grantor_qq, grant.grantor_person_id))
        && !same_fingerprint
            .iter()
            .any(|grant| owner.matches_grant(grant.grantor_qq, grant.grantor_person_id))
    {
        return ConsentReason::OwnerMismatch;
    }
    if same_fingerprint.iter().any(|grant| {
        owner.matches_grant(grant.grantor_qq, grant.grantor_person_id)
            && grant.consumed_at.is_some()
            && now < grant.expires_at
    }) {
        return ConsentReason::Consumed;
    }
    if same_fingerprint.iter().any(|grant| {
        owner.matches_grant(grant.grantor_qq, grant.grantor_person_id) && now >= grant.expires_at
    }) {
        return ConsentReason::Expired;
    }
    let mismatched = guard.grants.iter().any(|grant| {
        grant.action == action.class
            && grant.scope_kind == action.scope_kind
            && grant.scope_id == action.scope_id
            && grant.payload_fingerprint != fingerprint
            && grant.consumed_at.is_none()
            && now < grant.expires_at
            && owner.matches_grant(grant.grantor_qq, grant.grantor_person_id)
    });
    if mismatched {
        ConsentReason::FingerprintMismatch
    } else {
        ConsentReason::Missing
    }
}

struct OpenChallenge {
    code: String,
    expires_at: SystemTime,
}

fn ensure_challenge(
    guard: &mut LedgerInner,
    action: &HighRiskAction,
    fingerprint: &str,
    now: SystemTime,
    ttl: Duration,
) -> OpenChallenge {
    if let Some(existing) = guard
        .challenges
        .iter()
        .find(|challenge| challenge.fingerprint == fingerprint && now < challenge.expires_at)
    {
        return OpenChallenge {
            code: existing.code.clone(),
            expires_at: existing.expires_at,
        };
    }
    guard
        .challenges
        .retain(|challenge| challenge.fingerprint != fingerprint);
    let code = unique_code(&guard.challenges);
    let expires_at = now + ttl;
    guard.challenges.push(Challenge {
        code: code.clone(),
        fingerprint: fingerprint.to_string(),
        action: action.class,
        scope_kind: action.scope_kind,
        scope_id: action.scope_id,
        preview: action.preview(),
        window: ttl,
        expires_at,
    });
    let keep_code = code.clone();
    bound_except(&mut guard.challenges, MAX_LIVE, &keep_code);
    OpenChallenge { code, expires_at }
}

/// 超上限时丢掉最早过期的其它确认码，刚签发的这一枚留下。
fn bound_except(challenges: &mut Vec<Challenge>, max: usize, keep_code: &str) {
    while challenges.len() > max {
        let Some(drop_at) = challenges
            .iter()
            .enumerate()
            .filter(|(_, challenge)| challenge.code != keep_code)
            .min_by_key(|(_, challenge)| challenge.expires_at)
            .map(|(index, _)| index)
        else {
            break;
        };
        challenges.remove(drop_at);
    }
}

fn unique_code(challenges: &[Challenge]) -> String {
    loop {
        let code = Uuid::new_v4().simple().to_string();
        let code = code[..CONFIRM_CODE_LEN].to_ascii_lowercase();
        if challenges.iter().all(|challenge| challenge.code != code) {
            return code;
        }
    }
}

fn blocked(
    reason: ConsentReason,
    action: &HighRiskAction,
    code: Option<&str>,
    challenge_expires_at: Option<SystemTime>,
    ttl: Duration,
) -> ConsentBlocked {
    let why = match reason {
        ConsentReason::Missing => "还没有主人的单次同意",
        ConsentReason::Expired => "上一份同意已经过期，没有续期",
        ConsentReason::FingerprintMismatch => "已有的同意对不上这次目标或正文，没有改用别的同意",
        ConsentReason::Consumed => "这份同意已经用过",
        ConsentReason::OwnerMismatch => "同意记录的主人对不上当前主人",
        ConsentReason::CommitRejected => "同意在提交前失效",
        ConsentReason::OwnerUnresolved => "无法确认主人",
    };
    let minutes = ttl.as_secs().div_ceil(60).max(1);
    let target = action.scope_kind.label(action.scope_id);
    let message = match code {
        Some(code) => format!(
            "{}。{why}。动作是 {}，目标是 {target}。请把确认码交给主人，让主人在私聊发送「#同意 {code}」。这只针对这一次、这一句（外呼则是这一个对端），大约 {minutes} 分钟内有效，用过一次就作废。过期或内容变了都要重新同意。主人确认之前先说明还没执行；确认之后再用同样的参数调用一次。",
            action.class.not_done(),
            action.class.as_str()
        ),
        None => format!(
            "{}。{why}。动作是 {}，目标是 {target}。这次不会执行。",
            action.class.not_done(),
            action.class.as_str()
        ),
    };
    ConsentBlocked {
        reason,
        message,
        confirm_code: code.map(str::to_string),
        challenge_expires_at,
    }
}

fn prune(guard: &mut LedgerInner, now: SystemTime) {
    guard
        .challenges
        .retain(|challenge| now < challenge.expires_at);
    let keep_after = now.checked_sub(Duration::from_secs(60 * 60)).unwrap_or(now);
    guard.grants.retain(|grant| {
        grant.expires_at > keep_after
            || grant
                .consumed_at
                .is_some_and(|consumed_at| consumed_at > keep_after)
    });
}

fn bound<T>(items: &mut Vec<T>, max: usize, expires_at: impl Fn(&T) -> SystemTime) {
    if items.len() <= max {
        return;
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|index| expires_at(&items[*index]));
    let drop_count = items.len() - max;
    let mut doomed = vec![false; items.len()];
    for index in order.into_iter().take(drop_count) {
        doomed[index] = true;
    }
    let mut index = 0;
    items.retain(|_| {
        let drop_this = doomed[index];
        index += 1;
        !drop_this
    });
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

static LEDGER: std::sync::LazyLock<Ledger> = std::sync::LazyLock::new(Ledger::new);

#[must_use]
pub(crate) fn global() -> &'static Ledger {
    &LEDGER
}

/// 当前规范主人。配置了主人却没有唯一 QQ 时失败关闭，不改发给别的管理员。
pub(crate) fn resolve_owner(bot: Option<&RuntimeBot>) -> Result<OwnerIdentity, ConsentBlocked> {
    #[cfg(test)]
    if let Some(owner) = test_owner_override() {
        return Ok(owner);
    }
    let person_id = config::get().identity().owner_person_id();
    let qq = match crate::yunxi::canonical_owner_qq_id() {
        Some(Some(qq)) => qq,
        Some(None) => {
            return Err(unresolved(
                "规范主人没有唯一 QQ，这次没有执行，也不会改发到别的账号。",
            ));
        }
        None => {
            let Some(bot) = bot else {
                return Err(unresolved("无法确认主人，这次没有执行。"));
            };
            bot.get_main_admin()
                .map_err(|_| unresolved("无法确认主人，这次没有执行。"))?
        }
    };
    if qq <= 0 {
        return Err(unresolved("无法确认主人，这次没有执行。"));
    }
    Ok(OwnerIdentity::new(qq, person_id))
}

fn unresolved(message: &str) -> ConsentBlocked {
    ConsentBlocked {
        reason: ConsentReason::OwnerUnresolved,
        message: message.to_string(),
        confirm_code: None,
        challenge_expires_at: None,
    }
}

/// 工具提交点：核销一份对得上的同意。失败时不执行。
pub(crate) fn take_now(
    bot: Option<&RuntimeBot>,
    action: &HighRiskAction,
) -> Result<(), ConsentBlocked> {
    let owner = resolve_owner(bot)?;
    let ttl = action.class.window(config::get().consent());
    global().take(&owner, action, SystemTime::now(), ttl)
}

/// `#同意配置` 不是这条命令。配置自调会写盘，和「签发一次 QQ 动作、先不执行」不是同一件事。
#[must_use]
pub(crate) fn is_confirmation_command(message: &str) -> bool {
    let text = message.trim();
    text == "#同意" || text.starts_with("#同意 ")
}

pub(crate) fn handle_owner_confirmation(owner: &OwnerIdentity, message: &str) -> String {
    match parse_confirmation(message) {
        ConfirmationCommand::Usage => {
            "格式：#同意 确认码。确认码在跨群发言、给好友发私聊或外呼被拦住时的结果里，只对那一次动作有效。".to_string()
        }
        ConfirmationCommand::Confirm(code) => global()
            .accept_confirmation(true, owner, &code, SystemTime::now())
            .unwrap_or_else(|error| error.to_string()),
    }
}

enum ConfirmationCommand {
    Usage,
    Confirm(String),
}

fn parse_confirmation(message: &str) -> ConfirmationCommand {
    let Some(rest) = message.trim().strip_prefix("#同意") else {
        return ConfirmationCommand::Usage;
    };
    let rest = rest.trim();
    if rest.len() == CONFIRM_CODE_LEN && rest.chars().all(|character| character.is_ascii_hexdigit())
    {
        ConfirmationCommand::Confirm(rest.to_ascii_lowercase())
    } else {
        ConfirmationCommand::Usage
    }
}

#[cfg(test)]
fn test_owner_override() -> Option<OwnerIdentity> {
    TEST_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[cfg(test)]
static TEST_OWNER: Mutex<Option<OwnerIdentity>> = Mutex::new(None);

/// 串行化会改全局同意表的用例，避免并行测试互相看见对方的同意。
#[cfg(test)]
pub(crate) struct TestOwnerGuard {
    _lock: MutexGuard<'static, ()>,
}

#[cfg(test)]
static TEST_OWNER_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn set_test_owner(owner: OwnerIdentity) -> TestOwnerGuard {
    let lock = TEST_OWNER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *TEST_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(owner);
    global().clear();
    TestOwnerGuard { _lock: lock }
}

#[cfg(test)]
impl Drop for TestOwnerGuard {
    fn drop(&mut self) {
        *TEST_OWNER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        global().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActionClass, ConfirmationCommand, ConsentReason, HighRiskAction, Ledger, OwnerIdentity,
        ScopeKind, is_confirmation_command, parse_confirmation,
    };
    use std::time::{Duration, SystemTime};
    use uuid::Uuid;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn owner(qq: i64) -> OwnerIdentity {
        OwnerIdentity::new(qq, None)
    }

    fn owner_person(qq: i64, person: Uuid) -> OwnerIdentity {
        OwnerIdentity::new(qq, Some(person))
    }

    fn group(body: &str) -> HighRiskAction {
        HighRiskAction::group_message(42, body, None)
    }

    fn issue(ledger: &Ledger, action: &HighRiskAction, when: SystemTime) -> String {
        let blocked = ledger
            .take(&owner(7), action, when, Duration::from_secs(600))
            .expect_err("没有同意时必须拒绝");
        blocked
            .confirm_code()
            .expect("拒绝里要带确认码")
            .to_string()
    }

    fn grant(ledger: &Ledger, action: &HighRiskAction, when: SystemTime) {
        let code = issue(ledger, action, when);
        ledger
            .accept_confirmation(true, &owner(7), &code, when)
            .expect("主人确认应签发");
    }

    #[test]
    fn missing_consent_refuses_without_a_grant() {
        let ledger = Ledger::new();
        let action = group("今晚八点集合");
        let blocked = ledger
            .take(&owner(7), &action, at(1_000), Duration::from_secs(600))
            .expect_err("无同意必须拒绝");
        assert_eq!(blocked.reason(), ConsentReason::Missing);
        assert!(blocked.to_string().contains("没有发送"), "{}", blocked);
        assert!(blocked.to_string().contains("#同意 "), "{}", blocked);
        assert!(!blocked.to_string().contains("已经拨出去"), "{}", blocked);
        assert!(ledger.grants().is_empty(), "拒绝时不能先写一份同意");
    }

    #[test]
    fn expired_grant_is_not_renewed() {
        let ledger = Ledger::new();
        let action = group("原句");
        grant(&ledger, &action, at(1_000));
        let before = ledger.grants()[0].expires_at;
        let blocked = ledger
            .take(&owner(7), &action, before, Duration::from_secs(600))
            .expect_err("到期瞬间必须拒绝");
        assert_eq!(blocked.reason(), ConsentReason::Expired);
        assert!(blocked.to_string().contains("没有续期"), "{}", blocked);
        assert!(blocked.to_string().contains("没有发送"), "{}", blocked);
        let after = &ledger.grants()[0];
        assert_eq!(after.expires_at, before, "过期不能把窗口往后推");
        assert!(after.consumed_at.is_none(), "过期拒绝不能记成已消费");
    }

    #[test]
    fn fingerprint_mismatch_does_not_spend_or_extend_the_other_grant() {
        let ledger = Ledger::new();
        let original = group("原句");
        grant(&ledger, &original, at(1_000));
        let before = ledger.grants()[0].clone();
        let blocked = ledger
            .take(
                &owner(7),
                &group("另一句"),
                at(1_100),
                Duration::from_secs(600),
            )
            .expect_err("正文变了必须拒绝");
        assert_eq!(blocked.reason(), ConsentReason::FingerprintMismatch);
        assert!(blocked.to_string().contains("对不上"), "{}", blocked);
        assert!(blocked.to_string().contains("没有发送"), "{}", blocked);
        let grants = ledger.grants();
        assert_eq!(grants.len(), 1, "不匹配不能另写一份放行记录");
        assert_eq!(grants[0].expires_at, before.expires_at);
        assert_eq!(grants[0].consumed_at, None);
        assert_eq!(grants[0].payload_fingerprint, before.payload_fingerprint);
        ledger
            .take(&owner(7), &original, at(1_100), Duration::from_secs(600))
            .expect("原句的同意仍应可用");
        assert!(ledger.grants()[0].consumed_at.is_some());
    }

    #[test]
    fn a_consumed_grant_cannot_be_reused_inside_the_window() {
        let ledger = Ledger::new();
        let action = group("只发一次");
        grant(&ledger, &action, at(1_000));
        ledger
            .take(&owner(7), &action, at(1_200), Duration::from_secs(600))
            .expect("窗口内第一次应成功");
        let consumed_at = ledger.grants()[0].consumed_at.expect("应已消费");
        let expires_at = ledger.grants()[0].expires_at;
        let blocked = ledger
            .take(&owner(7), &action, at(1_201), Duration::from_secs(600))
            .expect_err("用过不能再用");
        assert_eq!(blocked.reason(), ConsentReason::Consumed);
        assert!(blocked.to_string().contains("用过"), "{}", blocked);
        assert!(blocked.to_string().contains("没有发送"), "{}", blocked);
        assert_eq!(ledger.grants()[0].expires_at, expires_at, "失败不能续期");
        assert_eq!(ledger.grants()[0].consumed_at, Some(consumed_at));
    }

    #[test]
    fn owner_grant_allows_exactly_one_execution_inside_the_window() {
        let ledger = Ledger::new();
        let action = HighRiskAction::private_message(99, "到了叫我");
        let when = at(5_000);
        grant(&ledger, &action, when);
        let view = &ledger.grants()[0];
        assert_eq!(view.grantor_qq, 7);
        assert_eq!(view.action, ActionClass::PrivateMessageSend);
        assert_eq!(view.scope_kind, ScopeKind::User);
        assert_eq!(view.scope_id, 99);
        assert!(view.single_use);
        assert_eq!(view.payload_fingerprint.len(), 64);
        assert_eq!(view.expires_at, when + Duration::from_secs(600));
        assert_eq!(view.created_at, when);
        assert!(view.consumed_at.is_none());

        ledger
            .take(
                &owner(7),
                &action,
                when + Duration::from_secs(599),
                Duration::from_secs(600),
            )
            .expect("窗口最后一秒仍应成功");
        assert!(ledger.grants()[0].consumed_at.is_some());
        assert!(
            ledger
                .take(
                    &owner(7),
                    &action,
                    when + Duration::from_secs(599),
                    Duration::from_secs(600)
                )
                .is_err(),
            "成功消费后同一窗口不能再执行"
        );
    }

    #[test]
    fn call_consent_binds_the_peer_and_uses_its_own_window() {
        let ledger = Ledger::new();
        let action = HighRiskAction::call(1001);
        let blocked = ledger
            .take(&owner(7), &action, at(10), Duration::from_secs(300))
            .expect_err("外呼同样要同意");
        assert!(blocked.to_string().contains("没有拨出"), "{}", blocked);
        let code = blocked.confirm_code().expect("确认码").to_string();
        ledger
            .accept_confirmation(true, &owner(7), &code, at(20))
            .expect("主人应能签发外呼同意");
        assert_eq!(
            ledger.grants()[0].expires_at,
            at(20) + Duration::from_secs(300)
        );
        ledger
            .take(&owner(7), &action, at(30), Duration::from_secs(300))
            .expect("对端一致时应成功");
        assert!(
            ledger
                .take(
                    &owner(7),
                    &HighRiskAction::call(1002),
                    at(31),
                    Duration::from_secs(300)
                )
                .is_err(),
            "换一个对端不能沿用"
        );
    }

    #[test]
    fn repeating_the_same_request_does_not_extend_the_challenge() {
        let ledger = Ledger::new();
        let action = group("同一句");
        let first = ledger
            .take(&owner(7), &action, at(100), Duration::from_secs(600))
            .expect_err("第一次应待确认");
        let second = ledger
            .take(&owner(7), &action, at(150), Duration::from_secs(600))
            .expect_err("重复请求仍应待确认");
        assert_eq!(first.confirm_code(), second.confirm_code());
        assert_eq!(first.challenge_expires_at(), second.challenge_expires_at());
    }

    #[test]
    fn an_expired_code_does_not_issue_a_grant() {
        let ledger = Ledger::new();
        let action = group("过期码");
        let code = issue(&ledger, &action, at(100));
        let error = ledger
            .accept_confirmation(true, &owner(7), &code, at(100) + Duration::from_secs(600))
            .expect_err("过期确认码不能签发");
        assert_eq!(error.reason(), ConsentReason::Expired);
        assert!(error.to_string().contains("没有续期"), "{error}");
        assert!(ledger.grants().is_empty());
    }

    #[test]
    fn only_the_owner_can_issue_and_a_rebound_owner_invalidates_the_grant() {
        let ledger = Ledger::new();
        let action = group("只给主人");
        let code = issue(&ledger, &action, at(100));
        let refused = ledger
            .accept_confirmation(false, &owner(8), &code, at(110))
            .expect_err("副管理员不能签发");
        assert_eq!(refused.reason(), ConsentReason::OwnerMismatch);
        assert!(ledger.grants().is_empty());
        ledger
            .accept_confirmation(true, &owner(7), &code, at(120))
            .expect("原确认码仍应能被主人使用");

        let person = Uuid::from_u128(9);
        let rebound = ledger
            .take(
                &owner_person(7, person),
                &action,
                at(130),
                Duration::from_secs(600),
            )
            .expect_err("改绑主人后旧同意失效");
        assert_eq!(rebound.reason(), ConsentReason::OwnerMismatch);
        assert!(ledger.grants()[0].consumed_at.is_none());
        assert_eq!(
            ledger.grants()[0].expires_at,
            at(120) + Duration::from_secs(600)
        );
    }

    #[test]
    fn collect_minutes_are_part_of_the_group_fingerprint() {
        let ledger = Ledger::new();
        let plain = HighRiskAction::group_message(5, "问一句", None);
        let collecting = HighRiskAction::group_message(5, "问一句", Some(10));
        grant(&ledger, &plain, at(1));
        assert!(
            ledger
                .take(&owner(7), &collecting, at(2), Duration::from_secs(600))
                .is_err()
        );
        assert!(ledger.grants()[0].consumed_at.is_none());
    }

    #[test]
    fn confirmation_command_parsing_is_strict() {
        assert!(is_confirmation_command("#同意"));
        assert!(is_confirmation_command("  #同意 abcd1234 "));
        assert!(!is_confirmation_command("#同意群"));
        assert!(!is_confirmation_command("同意 abcd1234"));
        assert!(matches!(
            parse_confirmation("#同意 ABCD1234"),
            ConfirmationCommand::Confirm(code) if code == "abcd1234"
        ));
        assert!(matches!(
            parse_confirmation("#同意"),
            ConfirmationCommand::Usage
        ));
        assert!(matches!(
            parse_confirmation("#同意 abcd1234 多余"),
            ConfirmationCommand::Usage
        ));
    }
}
