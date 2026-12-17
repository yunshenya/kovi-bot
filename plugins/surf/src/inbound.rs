// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 inbound turn (`handleIncoming` through `sendWakePromptV2`,
//! surfcore `src/bridge.js:14502`–`13851`), stopping before the model call
//! and before any QQ send.
//!
//! The batch window is real state (`pendingWakeDueAt`). [`Host::pump`] closes
//! it when `now` has reached it and assembles the wake prompt. The live
//! adapter waits out the window, then pumps; tests pass a virtual clock.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::Timelike;
use fancy_regex::Regex;

use crate::admin_identity::owner_tag;
use crate::closure::{self, classify_message};
use crate::constants::{
    DIRECT_RETRY_MAX_MS, DIRECT_WAKE_MIN_GAP_MS, DIRECT_WAKE_WINDOW_MS, DIRECT_WAKES_PER_WINDOW,
    LARGE_GROUP_SOFT_PROBABILITY, MAX_WAKE_PER_HOUR, MAX_WAKE_PER_MINUTE,
};
use crate::debounce::{self, Arrival, DebounceConfig, DebounceState, Shape};
use crate::fish_guard::{self, FishGuardConfig};
use crate::group_policy::{self, group_tier};
use crate::journal::owner_audit;
use crate::js::{self, Val};
use crate::memory_card::append_memory_inbox_event;
use crate::memory_fold::flat_memory_paths;
use crate::pacing;
use crate::persona::RolePack;
use crate::qq_port::reply_message_id;
use crate::rng::Rng;
use crate::rollout::{RolloutConfig, RolloutStage};
use crate::runtime::{Decision, InboundMessage, Kind};
use crate::slang::{self, with_slang_context};
use crate::social::{self, append_message, limits, new_conversation};
use crate::store::memory::MemoryCardStore;
use crate::token_guard::{self, DEFAULT_TZ, TokenGuard};
use crate::wake_policy::{
    has_strict_direct_unread, is_hard_direct_wake_reason, is_paced_direct_wake_reason,
};
use crate::wake_prompt::{self, PromptInput};
use crate::wake_trigger::{AddressMatcher, follow_up_reads_as_addressed, wake_priority_v2};

const ROLE_RE: &str =
    "进入角色扮演|退出角色扮演|切换角色|设置角色|改角色|换角色|关闭角色扮演|开启角色扮演";

/// 非主人私聊的睡觉时段（23:30–07:00，Asia/Shanghai）。命中时返回
/// 应该是被叫醒的时刻（当天或次日的 07:00）；不在时段内返回 `None`。
///
/// 夜里发来的消息照常落未读，只是不立刻唤醒：`pump` 到点后把积压的消息
/// 一起交给她，由她早上补回。主人私聊不在这条规则里。
fn quiet_hours_end(now: f64) -> Option<f64> {
    let dt = chrono::DateTime::from_timestamp_millis(now as i64)?
        .with_timezone(&chrono_tz::Asia::Shanghai);
    let minutes = dt.hour() * 60 + dt.minute();
    let until_morning = if minutes >= 23 * 60 + 30 {
        (24 * 60 - minutes) + 7 * 60
    } else if minutes < 7 * 60 {
        7 * 60 - minutes
    } else {
        return None;
    };
    Some(now + f64::from(until_morning) * 60_000.0)
}

/// surfcore `command-spam.js`：`#` + ASCII 命令词，可带一段尾随文本。
///
/// `#B站#` 这类普通话题标签不会命中：`#` 后的第一个字符必须是 ASCII 字母/数字/下划线，
/// 而 `#B站#` 的第二个字符不是分隔符。
fn is_spam_command(text: &str) -> bool {
    let text = text.trim();
    let Some(rest) = text.strip_prefix('#').or_else(|| text.strip_prefix('＃')) else {
        return false;
    };
    let head_len = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .count();
    if head_len == 0 || head_len > 24 {
        return false;
    }
    let tail: Vec<char> = rest.chars().skip(head_len).collect();
    if tail.is_empty() {
        return true;
    }
    let Some(separator) = tail.first() else {
        return false;
    };
    let is_separator = separator.is_whitespace()
        || matches!(separator, '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?');
    is_separator && tail.len() - 1 <= 80
}

#[derive(Clone, Debug)]
pub struct HostCfg {
    pub owner_qq: String,
    /// 私聊黑名单（QQ 号）。空 = 所有私聊都放行。
    pub deny_private: Vec<String>,
    /// 群黑名单（群号）。空 = 所有群都放行。
    pub deny_groups: Vec<String>,
    /// 群历史补读时要跳过的人（不是会话级黑名单，别和上面两个混用）。
    pub deny_users: Vec<String>,
    pub self_display_name: String,
    pub self_user_id: String,
    pub character_id: String,
    pub admin: Val,
    pub fish: FishGuardConfig,
    pub token_guard: TokenGuard,
    pub daily_cost_cny: f64,
    /// `daily_cost_cny` 记的是哪一天（`export::today_key` 口径）。`None` 表示
    /// 还没绑定日期（测试里直接赋值、或刚构造的配置），首次读到时绑定当天、
    /// **不清零**。
    pub cost_day: Option<String>,
    pub member_count: f64,
    pub slang_enabled: bool,
    /// `reserved2` (default) or `closed-agent`.
    pub current_mode: String,
    pub role_mode: String,
    pub role_name: String,
    pub paused: bool,
    /// Drain `heldOutbound` through the OneBot port. Live surf sets this
    /// because `engine = "surf"` entered this path; legacy never does.
    pub deliver_outbound: bool,
    /// Skip inter-message gaps. Tests keep this true. The live adapter sets
    /// it false so reserved2 gaps actually elapse.
    pub instant_outbound: bool,
    /// Background loops (purpose, reminders, slang, memory, history).
    /// The live adapter sets this only while `engine = "surf"`. Legacy leaves
    /// it false and the loops do not read or write state.
    pub background: bool,
    /// surfcore `purpose.enabled`. Default on; the loop still stays idle
    /// until `background` is set.
    pub purpose_enabled: bool,
    /// Morning greeting. surfcore's default is off unless config turns it on.
    pub greetings_enabled: bool,
    /// `"HH:MM"` in Asia/Shanghai. Used only when greetings are enabled.
    pub greeting_hhmm: String,
    pub greeting_uin: String,
    pub greeting_name: String,
    /// Write researched meanings onto slang rows. Never promotes a candidate
    /// to confirmed; that stays an owner action. Default off.
    pub slang_auto_apply: bool,
    /// 群友的 `#短指令` 不唤醒、不回复（surfcore `socialV2.ignoreSpamCommands`）。
    pub ignore_spam_commands: bool,
    /// QQ 号 → 希望被怎么叫；只用于私聊当前对方。
    pub aliases: std::collections::BTreeMap<String, String>,
    /// 10-minute memory-card merge. Inbox stays inbox until this runs.
    pub memory_maintain: bool,
    /// Online history catch-up. Default on, matching surfcore, but only when
    /// `background` is set.
    pub history_enabled: bool,
    pub history_include_private: bool,
    /// 她自己那份安排的每日预算与安静时段（`[plans]`）。缺省值见
    /// [`crate::plan::Limits::default`]。
    pub plan_limits: crate::plan::Limits,
    /// Gray-rollout stage. `Off` admits nobody, which is the safe default when
    /// the adapter has not applied `[surf]`. Tests that want the pre-P8
    /// allow-list set [`RolloutStage::Full`].
    pub rollout: RolloutStage,
    /// Stage B group id. `None` admits no group on that stage.
    pub pilot_group: Option<i64>,
    /// When the chat model accepts images, the agent loop fetches inbound and
    /// quoted pictures (under the OneBot port's media cap) and puts the bytes
    /// on the wake user message. Legacy stays off this path.
    pub attach_inbound_images: bool,
    /// 将打字等待、OneBot 文本投递与慢外部工具（`workshop_job`、`web_search`、
    /// `web_fetch`、`threat_lookup`、`mc_bot_*`）交还调用方在全局会话锁外执行。
    pub defer_external_io: bool,
}

impl HostCfg {
    pub fn from_pack(pack: &RolePack) -> Self {
        Self {
            owner_qq: String::new(),
            deny_private: Vec::new(),
            deny_groups: Vec::new(),
            deny_users: Vec::new(),
            self_display_name: pack.name.clone(),
            self_user_id: String::new(),
            character_id: pack.id.clone(),
            admin: Val::obj(),
            fish: fish_guard::normalize_qq_fish_guard(&Val::Undefined),
            token_guard: TokenGuard::default(),
            daily_cost_cny: 0.0,
            cost_day: None,
            member_count: 0.0,
            slang_enabled: true,
            current_mode: "reserved2".into(),
            role_mode: "active".into(),
            role_name: pack.name.clone(),
            paused: false,
            deliver_outbound: false,
            instant_outbound: true,
            background: false,
            purpose_enabled: true,
            greetings_enabled: false,
            greeting_hhmm: "08:00".into(),
            greeting_uin: String::new(),
            greeting_name: String::new(),
            slang_auto_apply: false,
            ignore_spam_commands: true,
            aliases: std::collections::BTreeMap::new(),
            memory_maintain: true,
            history_enabled: true,
            history_include_private: true,
            plan_limits: crate::plan::Limits::default(),
            rollout: RolloutStage::Off,
            pilot_group: None,
            attach_inbound_images: false,
            defer_external_io: false,
        }
    }

    /// Copy `[surf]` onto this host. Does not change `current_mode`, so a
    /// stage flip is not written back as a mode promotion.
    pub fn apply_rollout(&mut self, rollout: &RolloutConfig) {
        self.rollout = rollout.stage();
        let pilot = rollout.pilot_group();
        self.pilot_group = (pilot > 0).then_some(pilot);
        self.purpose_enabled = rollout.purpose_enabled();
        self.greetings_enabled = rollout.greetings_enabled();
        self.history_enabled = rollout.history_enabled();
        self.slang_auto_apply = rollout.slang_auto_apply();
        self.ignore_spam_commands = rollout.ignore_spam_commands();
        self.aliases = rollout.aliases().clone();
        self.fish.exempt_names = rollout.fish_exempt_names().to_vec();
        self.fish.exempt_ids = rollout.fish_exempt_ids().to_vec();
    }

    /// 跨到新的自然日就把「今天已花费」清零，并返回当天累计值。
    ///
    /// 每一次读/写 `daily_cost_cny` 之前都必须先走这里：账本是按自然日汇总的，
    /// 而进程经常跨零点长跑，只在启动时载入一次会把前一天的花费原样带进今天
    /// （2026-12-01 线上：11-30 全天 ¥2.23 被带进 12-01，17:30 就撞了 ¥8 的日闸，
    /// 而当天真实花费当时只有 ¥5.78）。
    pub fn daily_cost(&mut self, now: f64) -> f64 {
        let today = crate::export::today_key(now);
        if self
            .cost_day
            .as_deref()
            .is_some_and(|day| day != today.as_str())
        {
            self.daily_cost_cny = 0.0;
        }
        self.cost_day = Some(today);
        self.daily_cost_cny
    }

    /// 记一笔花费：先跨天清零，再累加。
    pub fn charge_daily_cost(&mut self, now: f64, cny: f64) {
        self.daily_cost(now);
        if cny.is_finite() {
            self.daily_cost_cny += cny;
        }
    }

    /// 从账本载入「今天已花费」：以账本为准，并把日键绑到当天（不清零）。
    pub fn seed_daily_cost(&mut self, now: f64, cost: f64) {
        self.cost_day = Some(crate::export::today_key(now));
        self.daily_cost_cny = if cost.is_finite() { cost } else { 0.0 };
    }
}

pub struct Host {
    pub cfg: HostCfg,
    pub pack: RolePack,
    pub matcher: AddressMatcher,
    pub conversations: HashMap<String, Val>,
    /// 群号 → 在这个群说过话的显示名。冷启动时从 `surf_conversations` 里装一遍，
    /// 之后每条入站消息都会补进来。只给代发的「按人名找群」用，不参与唤醒判定。
    pub group_speakers: HashMap<String, Vec<String>>,
    pub audits: Vec<(&'static str, Val)>,
    pub ledger: Vec<Val>,
    pub slang_entries: Vec<Val>,
    pub stickers: Vec<Val>,
    pub memory_prompt: String,
    pub(crate) memory_prompts: HashMap<String, String>,
    /// 稳定事实按作用域缓存（`group:<id>` / `private:<id>`）。
    pub facts: HashMap<String, Vec<crate::deep_memory::MemoryFact>>,
    /// 群内表达卡，确认（出现过两次）后才注入。
    pub style_cards: Vec<crate::deep_memory::StyleCard>,
    /// 每个作用域已经蒸馏到哪条 seq。
    pub distill_through: HashMap<String, i64>,
    /// 上一次发起蒸馏的时间，防止同一会话每分钟重复调模型。
    pub distill_at: HashMap<String, f64>,
    pub initial_prompts: HashMap<String, String>,
    pub prompts: HashMap<String, String>,
    /// Slang rows changed by `qq_slang_submit` and not yet flushed.
    pub slang_dirty: bool,
    /// Sticker notes changed by `qq_sticker_note` and not yet flushed.
    pub stickers_dirty: bool,
    /// 她自己的一份安排（`surf_plans`）。`plans_dirty` 只表示要落库。
    pub plans: Vec<Val>,
    pub plans_dirty: bool,
    /// `plans` 的验证命令用过的 workshop 会话。只活在进程内：workshopd 重启后
    /// 它自然失效，`run_verify` 会重新 `open`。
    pub plan_verify_session: String,
    /// Purpose-outreach state (`surf_purpose_state`).
    pub purpose_state: Val,
    pub purpose_dirty: bool,
    /// In-flight purpose delivery `{ at, key, planned }`, or null.
    pub purpose_run: Val,
    /// Per-conversation slang extraction cooldown (`extractCooldownMs`).
    pub slang_extract_at: HashMap<String, f64>,
    pub last_memory_maintain_at: f64,
    pub last_history_catchup_at: f64,
    /// `greetings.json` `lastMorningDate` (`YYYY-MM-DD`, Asia/Shanghai).
    pub greeting_sent_date: String,
    pub greeting_retry_delay_ms: f64,
    pub greeting_dirty: bool,
    /// 定时任务的运行时覆盖（`surf_task_overrides`）：每日时刻、一次性时刻、
    /// 续火花的自动发送名单。空 = 全部沿用配置。
    pub schedules: crate::schedule::ScheduleBook,
    pub schedules_dirty: bool,
    /// Next `seq` for a token-ledger line.
    pub ledger_seq: f64,
    rng: Box<dyn Rng + Send + Sync>,
    audit_at: HashMap<String, f64>,
}

#[derive(Clone, Debug)]
pub struct TurnReport {
    pub key: String,
    pub decision: Decision,
    /// Milliseconds until [`Host::pump`] should assemble the prompt. `None`
    /// when this message did not (re)arm a batch.
    pub batch_wait_ms: Option<f64>,
    pub prompt: Option<String>,
}

/// After a restart, held sends older than this are dropped instead of delivered.
///
/// A held send is normally drained within the same turn (seconds). Persisting it
/// across a restart is useful only if the restart is immediate; replaying a
/// ten-minute-old message out of nowhere is worse than losing it.
const HELD_OUTBOUND_MAX_AGE_MS: f64 = 10.0 * 60_000.0;

/// Drop held-outbound items whose `at` is older than the restart grace window.
/// Returns how many were dropped (items without a usable `at` count as stale).
fn prune_stale_held_outbound(st: &mut Val, now: f64) -> usize {
    let Some(items) = st.get("heldOutbound").as_array() else {
        return 0;
    };
    let kept: Vec<Val> = items
        .iter()
        .filter(|item| {
            let at = item.get("at").to_number();
            at.is_finite() && now - at <= HELD_OUTBOUND_MAX_AGE_MS
        })
        .cloned()
        .collect();
    let dropped = items.len() - kept.len();
    if dropped > 0 {
        st.set("heldOutbound", Val::Arr(kept));
    }
    dropped
}

/// Remember that `name` speaks in `key` (groups only). Backs the relay's
/// "find the group by a member's name" lookup.
fn note_group_speaker(host: &mut Host, key: &str, name: &str) {
    if !key.starts_with("group:") {
        return;
    }
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let names = host.group_speakers.entry(key.to_string()).or_default();
    if names.iter().any(|known| known == name) {
        return;
    }
    if names.len() >= GROUP_SPEAKER_CAP {
        names.remove(0);
    }
    names.push(name.to_string());
}

const GROUP_SPEAKER_CAP: usize = 80;

/// 她主动收尾之后，还能被同一段对话的下一句叫醒的窗口。
///
/// 收尾意味着「这段聊完了」，冷却期（20 分钟）只压软唤醒。但现实里对方
/// 常常紧跟着补一句（「那你发一下」），那句既没 @ 也没叫名字，会被静默
/// 吞掉，观感就是「她说完就消失了」。所以给收尾本身留一个短窗口。
const FOLLOW_UP_WINDOW_MS: f64 = 120_000.0;
/// 判断「刚才在对话里」时回看多久：只有收尾前 5 分钟发过言的人算参与者。
const FOLLOW_UP_PARTICIPANT_MS: f64 = 300_000.0;

/// 软唤醒（不是 @ / 叫名字 / 拍一拍这类硬直呼）被限流拦下后，最多值得等多久。
///
/// gap 与每分钟上限都会排一次重试，可一旦这一等就是几十秒，重试开跑时那句
/// 触发话早就过期了 —— 2026-11-12 09:19 群 784469488：followUp 被 120 秒
/// 防爆破拦下，重试到 09:21:45 才动，她回的是两分钟前的「被我发现问题然后
/// 改了」。软唤醒过期就不补；硬直呼（被 @、被叫名字）照旧重试，它不会过期。
///
/// 2026-11-21：收尾接话（followUp）改在 [`Host::direct_wake`] 里直接跳过
/// 最小间隔——它紧接在她自己的发言之后，等 74 秒再补就是没回。这条策略现在
/// 只约束其它软唤醒。
const SOFT_WAKE_RETRY_MAX_MS: f64 = 15_000.0;

/// 这次被拦下的唤醒还值不值得排重试：硬直呼一律排，软唤醒只在很快就能补上时排。
fn soft_wake_retry_worth_it(reason: &str, wait_ms: f64) -> bool {
    is_hard_direct_wake_reason(Some(reason)) || wait_ms <= SOFT_WAKE_RETRY_MAX_MS
}

/// 收尾接话（[`Host::follow_up_wake`]）的唤醒原因。
///
/// 它是软唤醒——不占硬直呼的每日豁免，也照旧受 `followUpAt`（每次收尾一次）
/// 限制——但必须跳过 120 秒最小间隔：对方是接着她刚说完的那句话说的，等到
/// 间隔结束再补，那句触发话已经过期了。
fn is_follow_up_wake(reason: &str) -> bool {
    reason.split(':').next() == Some("followUp")
}

/// 这条消息是不是只有媒体，没有一句人打的字。
///
/// `plain` 是渲染后的 QQ 样子（`render_segments` 把图片写成 `[图片]`、表情写成
/// `[表情]`/`[表情:id]`、语音写成 `[语音]`……），所以「只剩占位符」就等于「只有
/// 媒体」。收尾接话只认补的一句话：甩张图不算（线上 2026-11-11 `[图片]` 也把
/// 她叫起来过）。
fn plain_is_only_media(plain: &str) -> bool {
    static MEDIA_ONLY_RE: LazyLock<Regex> = LazyLock::new(|| {
        js::regex(
            r"^(\[(图片|表情[^\]]*|语音|视频|文件[^\]]*|转发消息|拍一拍)\])+$",
            "",
        )
    });
    js::test(&MEDIA_ONLY_RE, plain.trim())
}

impl Host {
    pub fn new(pack: RolePack, cfg: HostCfg, rng: Box<dyn Rng + Send + Sync>) -> Self {
        let matcher = pack.address_matcher();
        Self {
            cfg,
            pack,
            matcher,
            conversations: HashMap::new(),
            group_speakers: HashMap::new(),
            audits: Vec::new(),
            ledger: Vec::new(),
            slang_entries: Vec::new(),
            stickers: Vec::new(),
            memory_prompt: String::new(),
            memory_prompts: HashMap::new(),
            facts: HashMap::new(),
            style_cards: Vec::new(),
            distill_through: HashMap::new(),
            distill_at: HashMap::new(),
            initial_prompts: HashMap::new(),
            prompts: HashMap::new(),
            slang_dirty: false,
            stickers_dirty: false,
            plans: Vec::new(),
            plans_dirty: false,
            plan_verify_session: String::new(),
            purpose_state: Val::obj(),
            purpose_dirty: false,
            purpose_run: Val::Null,
            slang_extract_at: HashMap::new(),
            last_memory_maintain_at: 0.0,
            last_history_catchup_at: 0.0,
            greeting_sent_date: String::new(),
            greeting_retry_delay_ms: 0.0,
            greeting_dirty: false,
            schedules: crate::schedule::ScheduleBook::default(),
            schedules_dirty: false,
            ledger_seq: 0.0,
            rng,
            audit_at: HashMap::new(),
        }
    }

    pub(crate) fn rng_mut(&mut self) -> &mut dyn Rng {
        self.rng.as_mut()
    }

    /// Arm a wake the way an inbound message does, without waiting out the
    /// batch here. The caller sleeps `batchWindowMs` outside the session lock.
    pub(crate) fn arm_wake(&mut self, key: &str, reason: &str, now: f64) -> Option<f64> {
        if !self.conversations.contains_key(key) {
            return None;
        }
        self.schedule(key, reason, now)
    }

    /// `reserved2` and `closed-agent` share the inbound path and the agent loop.
    pub(crate) fn engine_live(&self) -> bool {
        matches!(self.cfg.current_mode.as_str(), "reserved2" | "closed-agent")
    }

    /// Allow-list check for a `group:<id>` / `private:<id>` key, after the
    /// rollout stage. Stage `full` keeps the pre-P8 rules, including
    /// closed-agent.
    pub fn key_allowed(&self, key: &str) -> bool {
        matches!(self.admit(key), Admit::In)
    }

    fn sender_rejection(&self, msg: &InboundMessage) -> Option<&'static str> {
        if msg.sender_blocked || self.cfg.deny_users.contains(&msg.user_id.to_string()) {
            Some("senderBlocked")
        } else if msg.user_id == msg.self_id {
            Some("self")
        } else {
            None
        }
    }

    /// 取语音前先查发送者和会话权限。识别期间名单可能变化，正式入站仍会重查。
    pub fn accepts_voice(&self, msg: &InboundMessage) -> bool {
        self.sender_rejection(msg).is_none() && self.key_allowed(&msg.key())
    }

    pub(crate) fn conv_mut(&mut self, key: &str) -> &mut Val {
        self.conversations
            .entry(key.to_string())
            .or_insert_with(|| {
                let mut st = new_conversation(&self.pack);
                // 重置后仍沿用该作用域的序号，避免新消息落在已处理区间。
                if let Some(&seq) = self.distill_through.get(key) {
                    st.set("lastUnreadSeq", Val::Num(seq as f64));
                    st.set("lastReadThroughSeq", Val::Num(seq as f64));
                }
                st
            })
    }

    /// Store one inbound turn, including image locators and the quoted
    /// message id. Bytes are fetched later, when the wake is sent.
    fn record_inbound(
        &mut self,
        key: &str,
        msg: &InboundMessage,
        plain: &str,
        sender_is_fish: bool,
        now: f64,
    ) {
        let owner_label = if msg.is_owner {
            owner_tag(&self.cfg.owner_qq, &msg.user_id.to_string())
        } else {
            ""
        };
        let text = if plain.is_empty() && social::segments_have_image(&msg.segments) {
            "[图片]"
        } else {
            plain
        };
        let message_id = if msg.message_id == 0 {
            String::new()
        } else {
            msg.message_id.to_string()
        };
        let reply_id = reply_message_id(&msg.segments)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let media = social::media_from_segments(&msg.segments);
        let st = self.conv_mut(key);
        let (recent, unread) = limits();
        append_message(
            st,
            &msg.display_name,
            text,
            plain,
            msg.quote_target_is_self,
            msg.is_owner,
            &message_id,
            &reply_id,
            &media,
            &msg.user_id.to_string(),
            &[],
            sender_is_fish,
            owner_label,
            now,
            recent,
            unread,
        );
        let has_image = media.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("kind").as_str() == Some("image"))
        });
        let has_sticker = media.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| matches!(item.get("kind").as_str(), Some("sticker" | "face")))
        });
        let shape = if plain.is_empty() && has_image {
            Shape::BareImage
        } else if plain.is_empty() && has_sticker {
            Shape::PureEmoji
        } else {
            Shape::Text
        };
        let at_self = pacing::segment_mentions_self(&msg.segments, &msg.self_id.to_string());
        let at_bot = msg.kind == Kind::Private || msg.quote_target_is_self || at_self;
        let mut debounce_state = DebounceState::from_val(st.get("debounce"));
        // 已到期但没有排队的唤醒 = 这一批当时没人触发；它已经结束，下一条
        // 消息应当开新批，而不是沿用旧的 8 秒上限。若有 pending wake，说明
        // 批次只是还没被消费，仍按“不延长”处理。
        let pending_wake = !st
            .get("pendingWakeReason")
            .to_string_or_empty()
            .trim()
            .is_empty();
        if !pending_wake && debounce_state.deadline > 0.0 && debounce_state.deadline <= now {
            debounce_state.consume();
        }
        let batch_max = st.get("wakeConfig").get("batchWindowMs").to_number();
        let cfg = DebounceConfig::natural(batch_max);
        let observation = debounce::observe(
            &mut debounce_state,
            &cfg,
            Arrival {
                author: &msg.user_id.to_string(),
                shape,
                at_bot,
                received_at: now,
                now,
            },
        );
        st.set("debounce", debounce_state.to_val());
        st.set("debounceDeadline", Val::Num(observation.deadline));
        st.set("debounceReason", Val::str(observation.reason.as_str()));
        let transcribed = msg.segments.as_array().is_some_and(|segments| {
            segments.iter().any(|seg| {
                matches!(seg.get("type").as_str(), Some("record" | "voice"))
                    && seg.get("transcribed").is_true()
            })
        });
        if at_self || transcribed {
            stamp_last_inbound(st, at_self, transcribed.then_some(plain));
        }
        note_group_speaker(self, key, &msg.display_name);
    }

    /// Cold group lines do not spend a bootstrap wake. The first message that
    /// actually calls her still carries the bootstrap prompt, once.
    fn choose_wake(
        &mut self,
        msg: &InboundMessage,
        plain: &str,
        addressed: bool,
        now: f64,
    ) -> TurnReport {
        let key = msg.key();
        // 非主人私聊的睡觉时段：消息照常落未读，但不立刻叫醒她。
        // 主人私聊豁免（要能在夜里查到机器/处理事情）。
        if msg.kind == Kind::Private
            && !msg.is_owner
            && let Some(due) = quiet_hours_end(now)
        {
            self.conversations
                .get_mut(&key)
                .unwrap()
                .set("bootstrapSent", Val::Bool(true));
            let wait = self.defer_wake(&key, "quietHours", due, now);
            return report(&key, Decision::Ingest, wait, None);
        }
        let bootstrap_pending = !self
            .conversations
            .get(&key)
            .unwrap()
            .get("bootstrapSent")
            .is_true();
        if bootstrap_pending && (msg.kind != Kind::Group || addressed) {
            self.conversations
                .get_mut(&key)
                .unwrap()
                .set("bootstrapSent", Val::Bool(true));
            let wait = self.schedule(&key, "bootstrap", now);
            return report(
                &key,
                Decision::Wake {
                    reason: "bootstrap".into(),
                },
                wait,
                None,
            );
        }
        let reason = self.trigger(msg, plain, now);
        if let Some(reason) = reason {
            let warm = self
                .conversations
                .get(&key)
                .is_some_and(|st| pacing::group_is_warm(st, now));
            // 冷群第一句不走 probability。已经介绍过，或线程里已有别人的话，
            // 才允许没被点名的插话；原因保持 probability，不改写成 bootstrap。
            let chime = pacing::cold_bootstrap_skips(&reason);
            if bootstrap_pending && chime && !warm {
                return report(&key, Decision::Ingest, None, None);
            }
            if closure::closure_suppresses_wake(
                self.conversations.get(&key).unwrap().get("closure"),
                Some(&reason),
                now,
            ) {
                return report(
                    &key,
                    Decision::Blocked {
                        gate: "closureCooldown",
                        detail: reason,
                    },
                    None,
                    None,
                );
            }
            if reason.split(':').next().unwrap_or("") == "probability" {
                let st = self.conversations.get_mut(&key).unwrap();
                pacing::note_interject(st, now);
            }
            let reason = if bootstrap_pending && !chime {
                self.conversations
                    .get_mut(&key)
                    .unwrap()
                    .set("bootstrapSent", Val::Bool(true));
                "bootstrap".to_string()
            } else {
                reason
            };
            let wait = self.schedule(&key, &reason, now);
            return report(&key, Decision::Wake { reason }, wait, None);
        }
        report(&key, Decision::Ingest, None, None)
    }

    fn observe_pacing(&mut self, key: &str, addressed: bool) {
        if !key.starts_with("group:") {
            return;
        }
        let Some(st) = self.conversations.get_mut(key) else {
            return;
        };
        if addressed {
            pacing::clear_reply_check(st);
        } else {
            pacing::note_undirected(st);
        }
    }

    pub(crate) fn arm_reply_check(&mut self, key: &str, now: f64) {
        let suppressed = self.conversations.get(key).is_some_and(|st| {
            closure::closure_suppresses_wake(st.get("closure"), Some("replyCheck"), now)
        });
        if suppressed {
            return;
        }
        let Some(st) = self.conversations.get_mut(key) else {
            return;
        };
        pacing::arm_reply_check(st, now);
    }

    /// Reply checks, proactive chances, and finite-sleep timeouts. Message
    /// batch windows stay on [`Self::schedule`]; these timers fire as soon as
    /// they are due so a later quiet stretch cannot reopen them.
    fn arm_due_pacing(&mut self, now: f64) {
        if !self.engine_live() {
            return;
        }
        let keys: Vec<String> = self.conversations.keys().cloned().collect();
        for key in keys {
            let reply = self
                .conversations
                .get(&key)
                .map(|st| pacing::reply_check_action(st, now))
                .unwrap_or(pacing::ReplyCheck::Keep);
            match reply {
                pacing::ReplyCheck::Keep => {}
                pacing::ReplyCheck::Drop => {
                    if let Some(st) = self.conversations.get_mut(&key) {
                        pacing::clear_reply_check(st);
                    }
                }
                pacing::ReplyCheck::Fire => {
                    let suppressed = self.conversations.get(&key).is_some_and(|st| {
                        closure::closure_suppresses_wake(st.get("closure"), Some("replyCheck"), now)
                    });
                    let armed = !suppressed && self.arm_immediate(&key, "replyCheck", now);
                    if (suppressed || armed)
                        && let Some(st) = self.conversations.get_mut(&key)
                    {
                        pacing::clear_reply_check(st);
                    }
                }
            }
            let timeout = self
                .conversations
                .get(&key)
                .is_some_and(|st| pacing::timeout_due(st, now));
            if timeout {
                let _ = self.arm_immediate(&key, "timeout", now);
            }
            if !key.starts_with("group:") {
                continue;
            }
            let bootstrapped = self
                .conversations
                .get(&key)
                .is_some_and(|st| st.get("bootstrapSent").is_true());
            if !bootstrapped {
                continue;
            }
            let needs_roll = self.conversations.get(&key).is_some_and(|st| {
                let next = st.get("proactiveNextCheckAt").to_number();
                next > 0.0 && now >= next
            });
            let roll = if needs_roll {
                Some(self.rng.as_mut().random())
            } else {
                None
            };
            let fire = {
                let Some(st) = self.conversations.get_mut(&key) else {
                    continue;
                };
                let busy = st.get("agentBusy").is_true()
                    || st.get("pendingWait").is_object()
                    || (!st.get("pendingWakeReason").to_string_or_empty().is_empty()
                        && st.get("pendingWakeDueAt").to_number() > now);
                let suppressed = closure::closure_suppresses_wake(
                    st.get("closure"),
                    Some("proactiveCheck"),
                    now,
                );
                pacing::poll_proactive(st, now, roll, busy, suppressed)
            };
            if fire {
                let _ = self.arm_immediate(&key, "proactiveCheck", now);
            }
        }
    }

    /// Put a timer wake on the pump queue without the message batch window.
    fn arm_immediate(&mut self, key: &str, reason: &str, now: f64) -> bool {
        let Some(st) = self.conversations.get_mut(key) else {
            return false;
        };
        if st.get("agentBusy").is_true() || st.get("pendingWait").is_object() {
            return false;
        }
        let pending = st.get("pendingWakeReason").to_string_or_empty();
        let due = st.get("pendingWakeDueAt").to_number();
        if !pending.is_empty() && due > 0.0 {
            let pending_base = pending.split(':').next().unwrap_or("");
            let new_base = reason.split(':').next().unwrap_or("");
            let pending_timer = matches!(
                pending_base,
                "replyCheck" | "proactiveCheck" | "timeout" | "history"
            );
            let new_timer = matches!(
                new_base,
                "replyCheck" | "proactiveCheck" | "timeout" | "history"
            );
            if (pending_timer || !new_timer)
                && wake_priority_v2(&Val::str(reason))
                    > wake_priority_v2(&Val::str(pending.as_str()))
            {
                st.set("pendingWakeReason", Val::str(reason));
            }
            return true;
        }
        st.set("pendingWakeReason", Val::str(reason));
        st.set("pendingWakeDueAt", Val::Num(now));
        true
    }

    pub fn handle_message(
        &mut self,
        msg: &InboundMessage,
        store: &mut dyn MemoryCardStore,
        now: f64,
    ) -> TurnReport {
        let key = msg.key();
        if let Some(reason) = self.sender_rejection(msg) {
            return report(&key, Decision::Drop { reason }, None, None);
        }
        match self.admit(&key) {
            Admit::In => {}
            Admit::Stage => {
                return report(&key, Decision::Drop { reason: "rollout" }, None, None);
            }
            Admit::Blocked => {
                let closed_agent = self.cfg.current_mode == "closed-agent";
                if self.cfg.rollout == RolloutStage::Full
                    && closed_agent
                    && self.audit_once("closed-agent-deny", &key, now, 60_000.0)
                {
                    self.audits.push((
                        "owner-audit",
                        owner_audit(
                            "closed-agent.access",
                            &msg.user_id.to_string(),
                            msg.is_owner,
                            "closed-agent",
                            "deny",
                            false,
                            "not-owner",
                            &key,
                            now,
                        ),
                    ));
                }
                let reason = if closed_agent {
                    "closed-agent"
                } else {
                    "blocked"
                };
                return report(&key, Decision::Drop { reason }, None, None);
            }
        }
        let plain = msg.plain.trim();
        // A picture with no caption is still a message. Faces and mall
        // stickers are not: those stay on the old empty-text drop.
        if plain.is_empty()
            && !msg.quote_target_is_self
            && !social::segments_have_image(&msg.segments)
        {
            return report(&key, Decision::Drop { reason: "empty" }, None, None);
        }
        // 挂起中的提问：这条消息先当作回答消费掉（surfcore `handlePendingAnswer`）。
        // `ownerOnly` 的提问只吃管理员消息；群友的话不吞，继续走正常处理。
        {
            let pending = self
                .conversations
                .get(&key)
                .map(|st| st.get("pendingAsk"))
                .filter(|ask| ask.is_object());
            if let Some(ask) = pending {
                let owner_only = ask.get("ownerOnly").is_true();
                if (!owner_only || msg.is_owner) && !plain.is_empty() {
                    let mut ask = ask.clone();
                    ask.set("answer", Val::str(plain));
                    ask.set("answeredBy", Val::str(msg.display_name.as_str()));
                    ask.set("answeredAt", Val::Num(now));
                    if let Some(st) = self.conversations.get_mut(&key) {
                        st.set("pendingAsk", ask);
                    }
                    return report(&key, Decision::Ingest, None, None);
                }
            }
        }
        // 群里被刷屏的 `#sl` 这类短指令：非主人、非 @/引用，直接不唤醒/不回复。
        // 普通话题标签（`#B站#`）不匹配这个形状，主人与明确指代一律放行。
        if msg.kind == Kind::Group
            && !msg.is_owner
            && self.cfg.ignore_spam_commands
            && !msg.quote_target_is_self
            && !(self.matcher.is_direct_address(
                &Val::str(plain),
                &Val::str(msg.self_id.to_string()),
                msg.kind.as_str(),
                &self.pack.name.to_lowercase(),
            ) || pacing::segment_mentions_self(&msg.segments, &msg.self_id.to_string()))
            && is_spam_command(plain)
        {
            if self.audit_once("command-spam", &key, now, 600_000.0) {
                self.audits.push((
                    "owner-audit",
                    owner_audit(
                        "command.spam",
                        &msg.user_id.to_string(),
                        false,
                        "spamCommand",
                        "deny",
                        false,
                        "command-spam",
                        &key,
                        now,
                    ),
                ));
            }
            return report(
                &key,
                Decision::Drop {
                    reason: "commandSpam",
                },
                None,
                None,
            );
        }
        self.note_inbox(store, msg, &key, now);
        if msg.kind == Kind::Group {
            self.note_fish(&key, msg, now);
        }
        if self.cfg.role_mode == "silent" && !msg.is_owner {
            return report(
                &key,
                Decision::Blocked {
                    gate: "silent",
                    detail: "群友消息在静默模式只记录".into(),
                },
                None,
                None,
            );
        }
        if !msg.is_owner && js::test(&js::regex(ROLE_RE, ""), plain) {
            return report(
                &key,
                Decision::Held {
                    gate: "roleControl",
                    detail: "角色切换仅管理员可在管理端操作，群内不支持。".into(),
                },
                None,
                None,
            );
        }
        if plain.starts_with('/') {
            return self.command(msg, plain, &key, now);
        }
        if !self.engine_live() {
            return report(&key, Decision::Ingest, None, None);
        }
        let sender_is_fish = fish_guard::is_fish_sender(
            &msg.display_name,
            &msg.user_id.to_string(),
            msg.is_owner,
            &self.cfg.fish,
        );
        {
            let members = self.cfg.member_count;
            self.record_inbound(&key, msg, plain, sender_is_fish, now);
            self.conv_mut(&key).set("memberCount", Val::Num(members));
        }
        if msg.kind == Kind::Group && self.cfg.slang_enabled {
            let mut win =
                social::array_of(self.conversations.get(&key).unwrap().get("slangWindow"));
            slang::feed_slang_window(&mut win, &msg.display_name, plain, now);
            self.conversations
                .get_mut(&key)
                .unwrap()
                .set("slangWindow", Val::Arr(win));
        }
        if self.cfg.paused {
            return report(&key, Decision::Ingest, None, None);
        }
        let at_self = pacing::segment_mentions_self(&msg.segments, &msg.self_id.to_string());
        let directed = !sender_is_fish
            && (at_self
                || msg.quote_target_is_self
                || self.matcher.is_direct_address(
                    &Val::str(plain),
                    &Val::str(msg.self_id.to_string()),
                    msg.kind.as_str(),
                    &self.pack.name.to_lowercase(),
                ));
        let fish = self.fish_eval(&key, directed, msg.is_owner, now);
        if fish.get("blocked").is_true() {
            let detail = fish_guard::fish_guard_reason_text(&fish, now);
            return report(
                &key,
                Decision::Blocked {
                    gate: "fishGuard",
                    detail,
                },
                None,
                None,
            );
        }
        if fish.get("rawBlocked").is_true() && fish.get("bypass").is_true() {
            let st = self.conv_mut(&key);
            st.set(
                "fishGuardBypass",
                Val::obj()
                    .with("at", now)
                    .with("until", fish.get("until").to_number())
                    .with("reason", fish.get("reason").to_string_or_empty())
                    .with("direct", !msg.is_owner)
                    .with("owner", msg.is_owner),
            );
            if msg.is_owner && self.audit_once("fish-bypass", &key, now, 60_000.0) {
                self.audits.push((
                    "owner-audit",
                    owner_audit(
                        "fish.bypass",
                        &msg.user_id.to_string(),
                        true,
                        "ownerQQ",
                        "allow",
                        true,
                        "",
                        &key,
                        now,
                    ),
                ));
            }
        }
        self.reopen(&key, plain, msg.quote_target_is_self, directed, now);
        let addressed = msg.kind != Kind::Group
            || directed
            || pacing::segment_mentions_self(&msg.segments, &msg.self_id.to_string());
        if !sender_is_fish {
            crate::social_state::on_inbound(self.conv_mut(&key), msg.user_id, addressed, now);
        }
        self.observe_pacing(&key, addressed);
        self.choose_wake(msg, plain, addressed, now)
    }

    /// Close batch windows and rate-limit retries whose due time has arrived.
    pub fn pump(&mut self, now: f64) -> Vec<TurnReport> {
        self.arm_due_pacing(now);
        let keys: Vec<String> = self.conversations.keys().cloned().collect();
        let mut out = Vec::new();
        for key in keys {
            if !self.key_allowed(&key) {
                continue;
            }
            let due = self
                .conversations
                .get(&key)
                .map(|st| st.get("pendingWakeDueAt").to_number())
                .unwrap_or(0.0);
            let reason = self
                .conversations
                .get(&key)
                .map(|st| st.get("pendingWakeReason").to_string_or_empty())
                .unwrap_or_default();
            if !reason.is_empty()
                && due > 0.0
                && now + 0.5 >= due
                && let Some(rep) = self.fire(&key, &reason, now)
            {
                out.push(rep);
            }
            let rate_due = self
                .conversations
                .get(&key)
                .map(|st| st.get("rateRetryDueAt").to_number())
                .unwrap_or(0.0);
            let rate_reason = self
                .conversations
                .get(&key)
                .map(|st| st.get("rateRetryReason").to_string_or_empty())
                .unwrap_or_default();
            if !rate_reason.is_empty() && rate_due > 0.0 && now + 0.5 >= rate_due {
                self.conversations
                    .get_mut(&key)
                    .unwrap()
                    .set("rateRetryDueAt", Val::Num(0.0));
                self.conversations
                    .get_mut(&key)
                    .unwrap()
                    .set("rateRetryReason", Val::str(""));
                if let Some(rep) = self.fire(&key, &rate_reason, now) {
                    out.push(rep);
                }
            }
        }
        out
    }

    fn fire(&mut self, key: &str, reason: &str, now: f64) -> Option<TurnReport> {
        {
            let st = self.conversations.get_mut(key)?;
            st.set("pendingWakeReason", Val::str(""));
            st.set("pendingWakeDueAt", Val::Num(0.0));
            let mut debounce_state = DebounceState::from_val(st.get("debounce"));
            debounce_state.consume();
            st.set("debounce", debounce_state.to_val());
            st.set("debounceDeadline", Val::Num(0.0));
        }
        if self.cfg.paused || !self.engine_live() {
            return None;
        }
        let auto = matches!(
            reason.split(':').next().unwrap_or(""),
            "proactiveCheck" | "timeout" | "replyCheck" | "history" | "bootstrap"
        );
        if auto
            && self
                .conversations
                .get(key)
                .is_some_and(|st| st.get("wakeSuspendedUntil").to_number() > now)
        {
            return Some(report(
                key,
                Decision::Blocked {
                    gate: "channel",
                    detail: "发送失败后暂停中".into(),
                },
                None,
                None,
            ));
        }
        let large = self.large(key, now);
        let bypass = self.bypass_live(key, now);
        let fish = self.fish_eval(key, bypass, false, now);
        if fish.get("blocked").is_true() {
            return Some(report(
                key,
                Decision::Blocked {
                    gate: "fishGuard",
                    detail: fish_guard::fish_guard_reason_text(&fish, now),
                },
                None,
                None,
            ));
        }
        let direct = self.direct_wake(key, reason, large, bypass);
        let direct_day = self.direct_day_wake(key, reason, large, bypass);
        let times = self
            .conversations
            .get(key)
            .unwrap()
            .get("wakeTimes")
            .clone();
        let bypass = token_guard::Bypass {
            gap: direct,
            day: direct_day,
            cost: self.cost_bypass(key),
        };
        let daily_cost = self.cfg.daily_cost(now);
        let budget = token_guard::evaluate_wake_budget_split(
            key,
            &times,
            now,
            &self.cfg.token_guard,
            &Val::Num(daily_cost),
            bypass,
            DEFAULT_TZ,
        );
        if budget.blocked {
            let detail = if budget.reason == Some("cost") {
                // surfcore 的原文写「近 24 小时花费」，但实现是按自然日累计
                // （`daily_qq_cost` 只叠加今天零点以后的账本行，额度到零点
                // 才重置）；原文会让人以为等一会儿就滚回来了。日志用
                // [`token_guard::cost_gate_detail`] 的实际语义版本，guard 里
                // 保留原文以维持 parity fixture。
                token_guard::cost_gate_detail(
                    budget.cost.unwrap_or(0.0),
                    budget.max_cost.unwrap_or(0.0),
                )
            } else {
                budget.error.clone().unwrap_or_else(|| "token guard".into())
            };
            // 日额度不是「等一会儿就恢复」的限流：它到明天零点才重置。拿
            // 600 秒去重试只会把一条过期的软唤醒留到几小时后（2026-11-09
            // 线上：18:26 的概率唤醒被 27/20 拦下，之后每 10 分钟重试一次，
            // 20:17 主人一说话就借直呼豁免醒在主人和别人的对话里）。
            // gap / rateLimit 才是短时限流，照旧排重试；但等得久的软唤醒不排
            // （见 [`SOFT_WAKE_RETRY_MAX_MS`]）：补上来的会是一句过期的话。
            if budget.reason != Some("day")
                && let Some(retry_after) = budget.retry_after_ms.filter(|ms| *ms > 0.0)
            {
                let wait = retry_after.clamp(1000.0, 60_000.0);
                if soft_wake_retry_worth_it(reason, wait) {
                    let st = self.conversations.get_mut(key).unwrap();
                    st.set("rateRetryReason", Val::str(reason));
                    st.set("rateRetryDueAt", Val::Num(now + wait));
                }
            }
            // surfcore only logs this block (`tokenGuardWakeBlock`); it does not
            // append gate-events.jsonl here. The writer exists for the send-path
            // reporter (`reportLimitEvent`), which is P6.
            return Some(report(
                key,
                Decision::Blocked {
                    gate: "tokenGuard",
                    detail,
                },
                None,
                None,
            ));
        }
        // 硬直呼也要有节奏。`direct_wake` 让 @ / 叫名字 / 拍一拍跳过 120 秒
        // 间隔，但「跳过间隔」不等于「可以一直叫」：2026-11-22 16:07–16:13，
        // 同一个群友连 @ 了 13 次，她回了 21 条。单轮上限只管一轮，这里管
        // 「一轮接一轮」：
        //   1. 她刚说完的 45 秒内，新的硬直呼排到窗口结束，和后面的消息
        //      合并成一次回答（不丢，只是晚一点）；
        //   2. 10 分钟内硬直呼超过 3 轮就停下；剩余等待 ≤2 分钟才补一次，
        //      更久的不补——补上来的是几分钟前的话。
        // 软直呼（directAddress）仍然只受 120 秒间隔约束，不走这里。
        if key.starts_with("group:") && is_paced_direct_wake_reason(Some(reason)) {
            let st = self.conversations.get(key).unwrap();
            let last_reply = st.get("lastAiReplyAt").to_number();
            let recent: Vec<f64> = st
                .get("directWakeTimes")
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(Val::to_number)
                        .filter(|t| t.is_finite() && *t > 0.0 && now - *t < DIRECT_WAKE_WINDOW_MS)
                        .collect()
                })
                .unwrap_or_default();
            if recent.len() >= DIRECT_WAKES_PER_WINDOW {
                let oldest = recent.iter().copied().fold(f64::INFINITY, f64::min);
                let wait = oldest + DIRECT_WAKE_WINDOW_MS - now;
                // 留 500ms 余量：窗口末尾的浮点比较不能让它自己转圈重试。
                if wait > 500.0 && wait <= DIRECT_RETRY_MAX_MS {
                    let st = self.conversations.get_mut(key).unwrap();
                    st.set("rateRetryReason", Val::str(reason));
                    st.set("rateRetryDueAt", Val::Num(now + wait + 250.0));
                    return Some(report(
                        key,
                        Decision::Blocked {
                            gate: "directCap",
                            detail: format!("{}/{}", recent.len(), DIRECT_WAKES_PER_WINDOW),
                        },
                        Some(wait),
                        None,
                    ));
                }
                return Some(report(
                    key,
                    Decision::Blocked {
                        gate: "directCap",
                        detail: format!("{}/{}", recent.len(), DIRECT_WAKES_PER_WINDOW),
                    },
                    None,
                    None,
                ));
            }
            if last_reply > 0.0 && now - last_reply < DIRECT_WAKE_MIN_GAP_MS {
                let wait = DIRECT_WAKE_MIN_GAP_MS - (now - last_reply);
                let st = self.conversations.get_mut(key).unwrap();
                st.set("rateRetryReason", Val::str(reason));
                st.set("rateRetryDueAt", Val::Num(now + wait + 250.0));
                return Some(report(
                    key,
                    Decision::Blocked {
                        gate: "directPacing",
                        detail: format!("{:.0}s", wait / 1000.0),
                    },
                    Some(wait),
                    None,
                ));
            }
        }
        let wake_times: Vec<f64> = self
            .conversations
            .get(key)
            .unwrap()
            .get("wakeTimes")
            .as_array()
            .unwrap_or(&[])
            .iter()
            .map(Val::to_number)
            .collect();
        let gate = crate::wake_trigger::rate_limit_gate_v2(
            &wake_times,
            now,
            &Val::Num(MAX_WAKE_PER_MINUTE),
            &Val::Num(MAX_WAKE_PER_HOUR),
            direct,
            &Val::obj()
                .with("enabled", self.cfg.token_guard.enabled)
                .with("directBypassGap", self.cfg.token_guard.direct_bypass_gap),
        );
        if let crate::wake_trigger::RateGate::Deferred { retry_in_ms } = gate {
            // 同上：软唤醒等得久就不补了，别把过期的话接回来。
            if soft_wake_retry_worth_it(reason, retry_in_ms) {
                let st = self.conversations.get_mut(key).unwrap();
                st.set("rateRetryReason", Val::str(reason));
                st.set("rateRetryDueAt", Val::Num(now + retry_in_ms));
            }
            return Some(report(
                key,
                Decision::Blocked {
                    gate: "rateLimit",
                    detail: format!("{retry_in_ms}"),
                },
                Some(retry_in_ms),
                None,
            ));
        }
        {
            let st = self.conversations.get_mut(key).unwrap();
            // 这一轮已经真的醒过了，挂着的重试就失去了意义；不清掉的话，
            // 18:33 那种真实唤醒也拦不住 18:26 留下的僵尸。
            st.set("rateRetryReason", Val::str(""));
            st.set("rateRetryDueAt", Val::Num(0.0));
            st.set("preSleepWaitSatisfiedAt", Val::Num(0.0));
            st.set("preSleepWaitObservedAt", Val::Num(0.0));
            st.set("preSleepWaitAccumMs", Val::Num(0.0));
            st.set("pacingSpeakHold", Val::Bool(false));
            st.set("wakeConfigTouches", Val::Num(0.0));
            let mut times = st
                .get("wakeTimes")
                .as_array()
                .map(|a| a.to_vec())
                .unwrap_or_default();
            times.push(Val::Num(now));
            if times.len() > 200 {
                times = times.split_off(times.len() - 200);
            }
            st.set("wakeTimes", Val::Arr(times));
            if key.starts_with("group:") && is_paced_direct_wake_reason(Some(reason)) {
                let mut direct = st
                    .get("directWakeTimes")
                    .as_array()
                    .map(|items| items.to_vec())
                    .unwrap_or_default();
                direct.push(Val::Num(now));
                if direct.len() > 20 {
                    direct = direct.split_off(direct.len() - 20);
                }
                st.set("directWakeTimes", Val::Arr(direct));
            }
            st.set("tokenTurnSent", Val::Num(0.0));
            st.set("relayTurnSent", Val::Num(0.0));
            if let Val::Obj(_) = st.get("wakeConfig") {
                let mut wc = st.get("wakeConfig").clone();
                wc.set("sleepUntil", Val::Null);
                wc.set("lastWakeAt", Val::Num(now));
                wc.set("wakeCount", Val::Num(wc.get("wakeCount").to_number() + 1.0));
                st.set("wakeConfig", wc);
            }
            st.set("lastWakeReason", Val::str(reason));
            // 大群低频主动的间隔按「上一次软唤醒」算；@/名字这类 hard-direct
            // 不算，免得一次点名把 30 分钟的低频额度也吃掉。
            if !is_hard_direct_wake_reason(Some(reason)) {
                st.set("lastSoftWakeAt", Val::Num(now));
            }
        }
        let prompt = self.assemble(key, reason, now);
        self.prompts.insert(key.to_string(), prompt.clone());
        self.conversations
            .get_mut(key)
            .unwrap()
            .set("lastWakePrompt", Val::str(prompt.as_str()));
        self.conversations
            .get_mut(key)
            .unwrap()
            .set("lastWakePromptReason", Val::str(reason));
        Some(report(
            key,
            Decision::Wake {
                reason: reason.into(),
            },
            None,
            Some(prompt),
        ))
    }

    fn assemble(&mut self, key: &str, reason: &str, now: f64) -> String {
        // 群聊按最后一条未读的发言者授权。更早的主人发言不能替后来的群友
        // 授权，补读历史和自己的消息也不能代表主人发出新指令。
        let owner_spoke_last = self
            .conversations
            .get(key)
            .is_some_and(latest_owner_message);
        self.conv_mut(key)
            .set("wakeOwner", Val::Bool(owner_spoke_last));
        let fish = self.fish_eval(key, self.bypass_live(key, now), false, now);
        let fish_line = wake_prompt::fish_prompt_line(&fish, self.bypass_live(key, now), now);
        let initial = self.initial_prompts.get(key).cloned().unwrap_or_default();
        let memory = self
            .memory_prompts
            .get(key)
            .or_else(|| self.memory_prompts.get(""))
            .cloned()
            .unwrap_or_default();
        let stickers = self.stickers.clone();
        let slang_entries = self.slang_entries.clone();
        let enabled = self.cfg.slang_enabled;
        let st = self.conversations.get(key).unwrap();
        let scope_facts = self.facts.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let mut query = String::new();
        for message in st.get("unread").as_array().unwrap_or(&[]) {
            if message.get("isSelf").is_true() {
                continue;
            }
            query.push_str(
                &message
                    .get("plain")
                    .or(message.get("text"))
                    .to_string_or_empty(),
            );
            query.push(' ');
        }
        if query.trim().is_empty() {
            for message in st
                .get("recentMessages")
                .as_array()
                .unwrap_or(&[])
                .iter()
                .rev()
                .take(4)
            {
                if !message.get("isSelf").is_true() {
                    query.push_str(
                        &message
                            .get("plain")
                            .or(message.get("text"))
                            .to_string_or_empty(),
                    );
                    query.push(' ');
                }
            }
        }
        let selected_facts =
            crate::deep_memory::select_facts(scope_facts, key, &query, now, 6, 900);
        let facts_block = crate::deep_memory::render_facts_block(&selected_facts);
        let mut profiles = Vec::new();
        let mut seen_people: Vec<String> = Vec::new();
        let unread_messages = st.get("unread").as_array().unwrap_or(&[]);
        let fallback_messages: Vec<Val> = st
            .get("recentMessages")
            .as_array()
            .unwrap_or(&[])
            .iter()
            .rev()
            .take(6)
            .cloned()
            .collect();
        let profile_messages: Vec<&Val> = if unread_messages.is_empty() {
            fallback_messages.iter().collect()
        } else {
            unread_messages.iter().collect()
        };
        for message in profile_messages.into_iter().rev().take(6) {
            if message.get("isSelf").is_true() {
                continue;
            }
            let person_id = message.get("userId").to_string_or_empty();
            if person_id.is_empty() || seen_people.iter().any(|id| id == &person_id) {
                continue;
            }
            seen_people.push(person_id.clone());
            let name = message.get("sender").to_string_or_empty();
            let name = if name.is_empty() {
                person_id.as_str()
            } else {
                name.as_str()
            };
            let profile =
                crate::deep_memory::render_profile(name, &person_id, scope_facts, key, now, 700);
            if !profile.is_empty() {
                profiles.push(profile);
            }
            if profiles.len() >= 2 {
                break;
            }
        }
        let profiles_block = crate::deep_memory::render_profiles_block(&profiles);
        let selected_styles = if key.starts_with("group:") {
            crate::deep_memory::select_styles(&self.style_cards, key, &query, 3)
        } else {
            Vec::new()
        };
        let style_block = crate::deep_memory::render_style_block(&selected_styles);
        let peer_alias = key
            .strip_prefix("private:")
            .and_then(|id| self.cfg.aliases.get(id))
            .map(String::as_str)
            .unwrap_or("");
        let schedules_line = crate::schedule::prompt_line(
            crate::spark::provider().is_some(),
            self.cfg.greetings_enabled,
        );
        // 安排只在主人私聊里说：那里才有工坊/电脑工具，也是到点叫醒她的地方。
        let plans_line = if self.owner_private(key) {
            crate::plan::prompt_line(&self.plans, now)
        } else {
            String::new()
        };
        let input = PromptInput {
            key,
            reason,
            matcher: &self.matcher,
            peer_alias,
            now,
            role_name: &self.cfg.role_name,
            self_name: &self.cfg.self_display_name,
            self_id: &self.cfg.self_user_id,
            admin: &self.cfg.admin,
            memory_card: &memory,
            facts: &facts_block,
            profiles: &profiles_block,
            style: &style_block,
            initial_prompt: &initial,
            stickers: &stickers,
            fish_line: &fish_line,
            schedules_line,
            plans_line: &plans_line,
        };
        // PromptInput holds refs into self. Build the base prompt first.
        let base = {
            let _ = &slang_entries;
            wake_prompt::build_wake_prompt(st, &input)
        };
        // The message history is not part of this text any more: the agent
        // loop renders it as real chat turns (`agent::begin_run`).
        with_slang_context(&base, &slang_entries, enabled, now)
    }

    /// Adopt a conversation loaded from Postgres. A persisted `agentBusy` or
    /// `pendingWait` belongs to an agent loop from an earlier process; no
    /// waiter survives a restart, so both are cleared and any wake deferred
    /// behind the dead loop is re-armed. Returns whether stale state was reset.
    pub fn restore_conversation(&mut self, key: &str, mut st: Val, now: f64) -> bool {
        pacing::clear_process_timers(&mut st);
        // 早期快照可能缺少令牌。仅补齐缺失值，已签发的令牌保持有效。
        if st
            .get("agentToken")
            .as_str()
            .is_none_or(|token| token.trim().is_empty())
        {
            st.set(
                "agentToken",
                Val::str(uuid::Uuid::new_v4().simple().to_string()),
            );
        }
        let dropped = prune_stale_held_outbound(&mut st, now);
        if dropped > 0 {
            // 这里是从 Postgres 装回会话时（重启后第一次说话，或 /reset 之后的
            // 第一条消息），不是进程启动那一刻——写「重启后」会让人以为这条日志
            // 该出现在启动日志里。
            tracing::warn!(
                "surf: 恢复会话时丢弃 {dropped} 条超过 10 分钟的暂存发送，不把过时内容补发出去"
            );
        }
        let stale = st.get("agentBusy").is_true() || st.get("pendingWait").is_object();
        if stale {
            st.set("agentBusy", Val::Bool(false));
            st.set("pendingWait", Val::Null);
            st.set("pendingAsk", Val::Null);
        }
        let speakers: Vec<String> = st
            .get("recentMessages")
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|msg| !msg.get("isSelf").is_true())
                    .map(|msg| msg.get("sender").to_string_or_empty())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        self.conversations.insert(key.to_string(), st);
        for name in speakers {
            note_group_speaker(self, key, &name);
        }
        if stale {
            self.release_deferred_wakes(now);
        }
        stale
    }

    /// After a busy turn, arm the strongest wake that arrived while the agent
    /// held the session. `pump` sends it once `agentBusy` is clear.
    pub fn release_deferred_wakes(&mut self, now: f64) {
        let keys: Vec<String> = self.conversations.keys().cloned().collect();
        for key in keys {
            let Some(st) = self.conversations.get_mut(&key) else {
                continue;
            };
            let mut reasons = st
                .get("pendingWakeReasons")
                .as_array()
                .map(|items| items.to_vec())
                .unwrap_or_default();
            if reasons.is_empty() || st.get("agentBusy").is_true() {
                continue;
            }
            reasons.sort_by(|left, right| {
                wake_priority_v2(right)
                    .partial_cmp(&wake_priority_v2(left))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let best = reasons[0].to_string_or_empty();
            st.set("pendingWakeReasons", Val::Arr(vec![]));
            st.set("pendingWakeReason", Val::str(best));
            let debounce_due = st.get("debounce").get("deadline").to_number();
            st.set("pendingWakeDueAt", Val::Num(debounce_due.max(now)));
        }
    }

    /// 把一次已经 `fire` 过、却没能交出去跑的唤醒放回暂存队列。
    ///
    /// 宿主链式回合收尾时 `pump` 出了别的会话的唤醒，但那个会话已经有回合在跑
    /// （拿不到驱动槽）。`fire` 已经清掉了 `pendingWakeReason`，直接丢掉就要等
    /// 下一条新消息才会再叫醒；放进 `pendingWakeReasons`，那一轮结束时的
    /// [`Self::release_deferred_wakes`] 会把它重新排上。
    pub fn requeue_wake(&mut self, key: &str, reason: &str) {
        let Some(st) = self.conversations.get_mut(key) else {
            return;
        };
        let mut reasons = st
            .get("pendingWakeReasons")
            .as_array()
            .map(|items| items.to_vec())
            .unwrap_or_default();
        reasons.push(Val::str(reason));
        if reasons.len() > 20 {
            reasons = reasons.split_off(reasons.len() - 20);
        }
        st.set("pendingWakeReasons", Val::Arr(reasons));
    }

    /// 把一次唤醒推迟到指定时刻（目前只有夜里私聊用）。已经有一个更早的
    /// 待唤醒时保留它，不把到点的唤醒往后推；没有就排到 `due_at`。
    fn defer_wake(&mut self, key: &str, reason: &str, due_at: f64, now: f64) -> Option<f64> {
        let st = self.conversations.get_mut(key)?;
        let existing_due = st.get("pendingWakeDueAt").to_number();
        let existing_reason = st.get("pendingWakeReason").to_string_or_empty();
        if existing_due > now && existing_due <= due_at && !existing_reason.is_empty() {
            return Some((existing_due - now).max(0.0));
        }
        st.set("pendingWakeReason", Val::str(reason));
        st.set("pendingWakeDueAt", Val::Num(due_at));
        Some((due_at - now).max(0.0))
    }

    fn schedule(&mut self, key: &str, reason: &str, now: f64) -> Option<f64> {
        let st = self.conversations.get_mut(key).unwrap();
        if reason != "replyCheck" {
            pacing::clear_reply_check(st);
        }
        if st.get("agentBusy").is_true() {
            let mut reasons = st
                .get("pendingWakeReasons")
                .as_array()
                .map(|items| items.to_vec())
                .unwrap_or_default();
            reasons.push(Val::str(reason));
            if reasons.len() > 20 {
                reasons = reasons.split_off(reasons.len() - 20);
            }
            st.set("pendingWakeReasons", Val::Arr(reasons));
            return None;
        }
        let batch = {
            let n = st.get("wakeConfig").get("batchWindowMs").to_number();
            if n.is_finite() && n >= 1000.0 {
                n
            } else {
                8000.0
            }
        };
        let message_reason = matches!(
            reason.split(':').next().unwrap_or(""),
            "atMention"
                | "nameMention"
                | "question"
                | "keyword"
                | "probability"
                | "anyMessage"
                | "speaker"
                | "private"
                | "bootstrap"
                | "directAddress"
        );
        let debounce_due = st.get("debounce").get("deadline").to_number();
        let due_at = if message_reason && debounce_due > now {
            debounce_due
        } else {
            now + batch
        };
        let pending = st.get("pendingWakeReason").to_string_or_empty();
        let pending_due = st.get("pendingWakeDueAt").to_number();
        // 已排队的唤醒即使已经到点，也不能被新消息推到 8 秒后；到点就让它
        // 立刻被 pump 收走。
        let due_at = if !pending.is_empty() && pending_due > 0.0 {
            due_at.min(pending_due)
        } else {
            due_at
        };
        if !pending.is_empty() && pending_due > now {
            if wake_priority_v2(&Val::str(reason)) > wake_priority_v2(&Val::str(pending.as_str())) {
                st.set("pendingWakeReason", Val::str(reason));
            }
            let existing = st.get("pendingWakeDueAt").to_number();
            let merged = if message_reason && debounce_due > now {
                existing.min(debounce_due)
            } else {
                existing
            };
            st.set("pendingWakeDueAt", Val::Num(merged));
            return Some((merged - now).max(0.0));
        }
        st.set("pendingWakeReason", Val::str(reason));
        st.set("pendingWakeDueAt", Val::Num(due_at));
        Some((due_at - now).max(0.0))
    }

    fn trigger(&mut self, msg: &InboundMessage, plain: &str, now: f64) -> Option<String> {
        let key = msg.key();
        let large = self.large(&key, now);
        // 这条消息在 @ 别人：里面的「你」大概率是对那个人的，不是叫她。
        let at_other = msg.segments.as_array().is_some_and(|segments| {
            segments.iter().any(|segment| {
                segment.get("type").as_str() == Some("at")
                    && segment.get("data").get("qq").to_js_string() != msg.self_id.to_string()
            })
        });
        let st = self.conversations.get(&key).unwrap();
        let mut triggers = st.get("wakeConfig").get("triggers").clone();
        // 群里不会再替模型把 probability 抬到地板：2026-11-13 线上发现
        // 751966140 已经把概率压到 0.05，地板仍把它抬回 0.15，等于她没法
        // 「自己小声点」——只有恰好写成 0 才关得掉。现在按配置原样执行，
        // 0 仍然表示关掉；想让她更活跃就上调该群的 `probability`。
        // 放在宿主层而不是 `evaluate_wake_trigger_v2`，是为了让 surfcore 的
        // parity 向量保持原样。
        if msg.kind == Kind::Group {
            let send_times: Vec<f64> = st
                .get("sendTimes")
                .as_array()
                .unwrap_or(&[])
                .iter()
                .map(Val::to_number)
                .collect();
            let factor = crate::reply_budget::factor(
                &send_times,
                now,
                crate::reply_budget::TARGET_SENDS_PER_HOUR,
            ) * crate::social_state::soft_factor(st, now);
            if factor != 1.0 {
                let base = triggers.get("probability").to_number();
                if base.is_finite() && base > 0.0 {
                    triggers.set("probability", Val::Num((base * factor).min(1.0)));
                }
            }
            if pacing::interject_blocked(st, now, large) {
                triggers.set("probability", Val::Num(0.0));
            }
        }
        let event = Val::obj()
            .with("self_id", msg.self_id.to_string())
            .with("user_id", msg.user_id.to_string())
            .with("message", msg.segments.clone())
            .with(
                "sender",
                Val::obj().with("nickname", msg.display_name.as_str()),
            );
        let reason = self.matcher.evaluate_wake_trigger_v2(
            &triggers,
            &event,
            msg.kind.as_str(),
            &Val::str(plain),
            msg.quote_target_is_self,
            large,
            &self.pack.name.to_lowercase(),
            self.rng.as_mut(),
        );
        if reason.is_some() {
            return reason;
        }
        if msg.kind != Kind::Group {
            return None;
        }
        // 刚收尾，对方紧跟着补一句（「那你发一下」）：没 @、没叫名字，正常
        // 触发器会把它当背景消息吞掉。收尾后的小窗口里认一次接话。
        if let Some(reason) = self.follow_up_wake(&key, msg, plain, now) {
            return Some(reason);
        }
        // 大群档位把 question 关了，但「你能…吗」「你觉得呢」这种不带 @ 的
        // 直呼仍然是对她说的。用窄版 `is_direct_you` 补一条软唤醒：它不是
        // hard-direct，仍受每日 20 次/最小间隔约束，不会变成新的刷屏入口。
        if large && !at_other && self.matcher.is_direct_you(&Val::str(plain)) {
            return Some("directAddress".into());
        }
        // 大群档位把 probability 关掉了。热群仍走同一条概率，只是压到低频。
        // 冷却和小时上限已经把概率写成 0，这里不会再抽一次。
        if large {
            let p = triggers.get("probability").to_number();
            let chance = if p.is_finite() && p > 0.0 {
                p.min(LARGE_GROUP_SOFT_PROBABILITY)
            } else {
                0.0
            };
            if chance > 0.0 && self.rng.as_mut().random() < chance {
                return Some("probability".into());
            }
        }
        None
    }

    /// 收尾后的接话唤醒：同一段收尾只给一次，且只认收尾前在对话里的人。
    ///
    /// 不把这算进 `closure::SOFT_WAKE_REASONS`：收尾冷却压的是「她主动插话」，
    /// 而这里是对方在接着刚才的话题说她，压掉就等于把话吞了。频率由
    /// `followUpAt`（每次收尾最多一次）和 token guard 兜底。
    fn follow_up_wake(
        &mut self,
        key: &str,
        msg: &InboundMessage,
        plain: &str,
        now: f64,
    ) -> Option<String> {
        if plain.trim().is_empty() || plain_is_only_media(plain) {
            return None;
        }
        // 收尾后的 120 秒原本对参与者的每一句都放行，于是「被我发现问题然后
        // 改了」这种自言自语也算接话。只认真的在跟她说的那一句。
        if !msg.quote_target_is_self && !follow_up_reads_as_addressed(plain, &self.pack.name) {
            return None;
        }
        let st = self.conversations.get(key)?;
        let closed_at = st.get("closure").get("at").to_number();
        if !closed_at.is_finite() || closed_at <= 0.0 {
            return None;
        }
        let gap = now - closed_at;
        if gap <= 0.0 || gap > FOLLOW_UP_WINDOW_MS {
            return None;
        }
        let used = st.get("followUpAt").to_number();
        if used.is_finite() && used >= closed_at {
            return None;
        }
        // `record_inbound` 已经先把这条写进 recentMessages（time = now），
        // 所以这里只找收尾之前的发言，把「她刚发完别人接一句」和「她自己
        // 那条消息」都排除掉。
        let uid = msg.user_id.to_string();
        let participant = st.get("recentMessages").as_array().is_some_and(|items| {
            items.iter().any(|m| {
                !m.get("isSelf").is_true()
                    && m.get("userId").to_js_string() == uid
                    && m.get("time").to_number() <= closed_at
                    && closed_at - m.get("time").to_number() <= FOLLOW_UP_PARTICIPANT_MS
            })
        });
        if !participant {
            return None;
        }
        self.conversations
            .get_mut(key)?
            .set("followUpAt", Val::Num(now));
        Some("followUp".into())
    }

    fn large(&self, key: &str, now: f64) -> bool {
        let Some(st) = self.conversations.get(key) else {
            return false;
        };
        let window = group_policy::DEFAULT_ACTIVE_WINDOW_MS;
        let activity = st
            .get("recentMessages")
            .as_array()
            .unwrap_or(&[])
            .iter()
            .filter(|m| {
                m.truthy() && !m.get("isSelf").truthy() && now - m.get("time").to_number() <= window
            })
            .count() as f64;
        let members = st.get("memberCount").to_number();
        group_tier(
            key,
            if members.is_finite() { members } else { 0.0 },
            activity,
            &Val::Undefined,
        )
        .large
    }

    /// 主人私聊不走「今日花费」那道闸。
    ///
    /// 2026-12-01：主人在私聊里要一条语音，18:22 被 ¥8/日 拦在唤醒之前，
    /// 他以为语音功能坏了。每日次数与最小间隔仍按原位走，只有花费这一道
    /// 对主人放开——钱是他的，不能因为当天花到顶就对主人装死。他人私聊与
    /// 群聊照旧按预算停。
    pub(crate) fn cost_bypass(&self, key: &str) -> bool {
        let owner = self.cfg.owner_qq.trim();
        !owner.is_empty() && key.strip_prefix("private:") == Some(owner)
    }

    fn direct_wake(&self, key: &str, reason: &str, large: bool, bypass: bool) -> bool {
        let st = self.conversations.get(key);
        let unread = st.map(|s| s.get("unread")).unwrap_or(&Val::Undefined);
        // 收尾接话是唯一跳过 120 秒最小间隔的软唤醒：它是同一个人在她刚收尾
        // 后接着说的一句，等 74 秒再补就是没回。名额由 `followUpAt`（每次
        // 收尾一次）限住，每日上限与花费仍由 [`Self::direct_day_wake`] 把关。
        if is_follow_up_wake(reason) {
            return true;
        }
        if large {
            is_hard_direct_wake_reason(Some(reason))
                || has_strict_direct_unread(unread, &self.pack.name, false)
        } else {
            let base = reason.split(':').next().unwrap_or("");
            matches!(
                base,
                "atMention" | "nameMention" | "question" | "poke" | "admin" | "bootstrap"
            ) || fish_direct(st, &self.cfg.fish, &self.matcher)
                || fish_owner(st)
                || bypass
        }
    }

    /// 每日上限的豁免口径：只认「真的在叫她」。
    ///
    /// [`Self::direct_wake`] 把「主人只是说过话」（`fish_owner`）也算成
    /// direct，用来放开 120 秒最小间隔是合理的；但同一条布尔不能拿来放开
    /// 20 次/天的上限——2026-11-09 线上就是一条 1 小时 51 分钟前的概率
    /// 唤醒，借主人刚发的几条消息穿过了 28/20，醒在主人和别人的对话里。
    fn direct_day_wake(&self, key: &str, reason: &str, large: bool, bypass: bool) -> bool {
        let st = self.conversations.get(key);
        let unread = st.map(|s| s.get("unread")).unwrap_or(&Val::Undefined);
        if large {
            return is_hard_direct_wake_reason(Some(reason))
                || has_strict_direct_unread(unread, &self.pack.name, false);
        }
        if bypass {
            return true;
        }
        let base = reason.split(':').next().unwrap_or("");
        // `private` 本身就是对她说的；以前靠 `fish_owner` 顺带绕过日额度，
        // 把「主人在场」拆出去以后要显式保留，否则私聊会在 10 次后停摆。
        if matches!(
            base,
            "atMention" | "nameMention" | "question" | "poke" | "admin" | "bootstrap" | "private"
        ) {
            return true;
        }
        // 有人引用她、或在正文里 @ 她的名字，也是在对她说。
        if has_strict_direct_unread(unread, &self.pack.name, false) {
            return true;
        }
        // 主人确实在叫她：正文里有她的名字，或明显是「你觉得呢」这种对她说的话。
        let name = self.pack.name.to_lowercase();
        unread.as_array().unwrap_or(&[]).iter().any(|m| {
            if !m.truthy() || m.get("isSelf").truthy() || !m.get("isOwner").is_true() {
                return false;
            }
            let text = m
                .get("plain")
                .or(m.get("text"))
                .to_string_or_empty()
                .to_lowercase();
            (!name.is_empty() && text.contains(&name))
                || self.matcher.is_directed_at_ai(&Val::str(text.as_str()))
        })
    }

    fn bypass_live(&self, key: &str, now: f64) -> bool {
        let Some(st) = self.conversations.get(key) else {
            return false;
        };
        let b = st.get("fishGuardBypass");
        b.is_object()
            && b.get("until").to_number() > now
            && now - b.get("at").to_number() < 10.0 * 60.0 * 1000.0
            && (b.get("direct").is_true() || b.get("owner").is_true())
    }

    pub(crate) fn fish_eval(&mut self, key: &str, directed: bool, is_owner: bool, now: f64) -> Val {
        if !key.starts_with("group:") || !self.cfg.fish.enabled {
            return Val::obj()
                .with("enabled", false)
                .with("blocked", false)
                .with("rawBlocked", false)
                .with("bypass", false);
        }
        let window = self
            .conversations
            .get(key)
            .map(|st| st.get("fishWindow").clone())
            .unwrap_or(Val::Arr(vec![]));
        let recent = self
            .conversations
            .get(key)
            .map(|st| st.get("recentMessages").clone())
            .unwrap_or(Val::Arr(vec![]));
        let ring = if window.as_array().is_some_and(|a| !a.is_empty()) {
            window
        } else {
            recent
        };
        let group_id = key.trim_start_matches("group:");
        let assessed =
            fish_guard::assess_fish_density(&ring, now, &self.cfg.fish, "", &Val::str(group_id));
        let cooldown_ms = self.cfg.fish.cooldown_ms;
        let bypass_direct = self.cfg.fish.bypass_direct_address;
        let st = self.conv_mut(key);
        let cooling_until = st.get("fishGuard").get("until").to_number();
        let cooling = cooling_until > now;
        if assessed.blocked {
            let until = cooling_until.max(now + cooldown_ms);
            let previous = st.get("fishGuard").get("until").to_number();
            let is_new = !st.get("fishGuard").is_object() || previous <= now;
            if !st.get("fishGuard").is_object() || until - previous > 30_000.0 {
                let prev_at = st.get("fishGuard").get("at").to_number();
                st.set(
                    "fishGuard",
                    Val::obj()
                        .with("until", until)
                        .with("at", if is_new { now } else { prev_at })
                        .with("reason", assessed.reason)
                        .with("fishCount", assessed.fish_count)
                        .with("fishMessages", assessed.fish_messages)
                        .with("fishRatio", assessed.fish_ratio)
                        .with("consecutiveFish", assessed.consecutive_fish),
                );
                if is_new {
                    let aval = assessed.to_val();
                    fish_guard::append_fish_guard_trigger(
                        st,
                        key,
                        "",
                        &Val::Num(until),
                        now,
                        &aval,
                    );
                }
            }
        } else if st.get("fishGuard").is_object() && !cooling {
            let old = st.get("fishGuard").clone();
            st.set("lastFishGuard", old);
            st.remove("fishGuard");
        }
        let cooling_until = st
            .get("fishGuard")
            .get("until")
            .to_number()
            .max(cooling_until);
        let raw = cooling || assessed.blocked;
        let bypass = is_owner || (bypass_direct && directed);
        if !raw {
            st.remove("fishGuardBypass");
        }
        let mut v = assessed.to_val();
        v.set("enabled", Val::Bool(true));
        v.set("rawBlocked", Val::Bool(raw));
        v.set("cooling", Val::Bool(cooling));
        v.set("until", Val::Num(cooling_until));
        v.set("bypass", Val::Bool(bypass));
        v.set("blocked", Val::Bool(raw && !bypass));
        if v.get("reason").to_string_or_empty().is_empty() && cooling {
            v.set("reason", Val::str("cooldown"));
        }
        v
    }

    fn reopen(&mut self, key: &str, plain: &str, quote: bool, directed: bool, now: f64) {
        let st = self.conversations.get(key).unwrap();
        if !st.get("closure").truthy() {
            return;
        }
        let cls = classify_message(
            &Val::obj()
                .with("plain", plain)
                .with("quoteSelf", quote)
                .with("atSelf", directed),
        );
        let reopen = key.starts_with("private:")
            || directed
            || quote
            || matches!(cls.kind, "question" | "request" | "ending");
        if !reopen {
            return;
        }
        if let Some(next) = closure::reopen_closure(st.get("closure"), &Val::str(cls.kind), now) {
            self.conversations
                .get_mut(key)
                .unwrap()
                .set("closure", next);
        }
    }

    fn note_inbox(
        &self,
        store: &mut dyn MemoryCardStore,
        msg: &InboundMessage,
        key: &str,
        now: f64,
    ) {
        let plain = msg.plain.trim();
        let has_image = social::segments_have_image(&msg.segments);
        // The inbox used to require typed text, so a bare image never got
        // here. Record it as a picture instead of dropping the turn.
        let text = if plain.is_empty() && has_image {
            "[图片]"
        } else {
            plain
        };
        if text.is_empty() || text.starts_with('/') {
            return;
        }
        if !(plain.is_empty() && has_image)
            && js::test(&js::regex(r"^\[(图片|表情|转发消息|拍一拍)\]", ""), text)
        {
            return;
        }
        let direct = msg.quote_target_is_self
            || msg.is_owner
            || self.matcher.is_direct_address(
                &Val::str(text),
                &Val::str(msg.self_id.to_string()),
                msg.kind.as_str(),
                &self.pack.name.to_lowercase(),
            );
        if !msg.is_owner {
            if msg.kind == Kind::Group
                && !direct
                && !(plain.is_empty() && has_image)
                && !crate::memory_card::looks_noteworthy_message(
                    &Val::str(text),
                    &Val::obj().with(
                        "names",
                        Val::Arr(vec![
                            Val::str(self.pack.name.as_str()),
                            Val::str(self.cfg.role_name.as_str()),
                        ]),
                    ),
                )
            {
                return;
            }
            if msg.kind == Kind::Private && !has_image && text.chars().count() < 8 {
                return;
            }
        }
        let event = Val::obj()
            .with("at", now)
            .with("kind", msg.kind.as_str())
            .with("sender", msg.display_name.as_str())
            .with("senderId", msg.user_id.to_string())
            .with(
                "groupId",
                if msg.kind == Kind::Group {
                    msg.conversation_id.to_string()
                } else {
                    String::new()
                },
            )
            .with("isOwner", msg.is_owner)
            .with("private", msg.kind == Kind::Private)
            .with("direct", direct || msg.is_owner)
            .with("quoteSelf", msg.quote_target_is_self)
            .with("conversationKey", key)
            .with("text", text);
        let _ = append_memory_inbox_event(store, &flat_memory_paths(), &event, 2_000_000.0, now);
    }

    fn note_fish(&mut self, key: &str, msg: &InboundMessage, now: f64) {
        if !self.cfg.fish.enabled {
            return;
        }
        let fish = fish_guard::is_fish_sender(
            &msg.display_name,
            &msg.user_id.to_string(),
            msg.is_owner,
            &self.cfg.fish,
        );
        let st = self.conv_mut(key);
        let mut win = st
            .get("fishWindow")
            .as_array()
            .map(|a| a.to_vec())
            .unwrap_or_default();
        win.push(
            Val::obj()
                .with("sender", msg.display_name.as_str())
                .with("userId", msg.user_id.to_string())
                .with("time", now)
                .with("isSelf", false)
                .with("isOwner", msg.is_owner)
                .with("fish", fish),
        );
        if win.len() > 500 {
            let drop = win.len() - 500;
            win.drain(..drop);
        }
        st.set("fishWindow", Val::Arr(win));
    }

    fn command(&mut self, msg: &InboundMessage, plain: &str, key: &str, now: f64) -> TurnReport {
        if !msg.is_owner {
            if plain.starts_with("/role") {
                self.audits.push((
                    "owner-audit",
                    owner_audit(
                        "role.switch",
                        &msg.user_id.to_string(),
                        false,
                        "ownerQQ",
                        "deny",
                        false,
                        "not-owner",
                        key,
                        now,
                    ),
                ));
            }
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail: "管理命令仅管理员可用。".into(),
                },
                None,
                None,
            );
        }
        if plain == "/reset" || plain == "/new" {
            self.conversations.remove(key);
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail: "已重置会话，下次消息将开新上下文".into(),
                },
                None,
                None,
            );
        }
        if plain == "/status" {
            let detail = format!(
                "模式 {}；角色 {}；静默 {}",
                self.cfg.current_mode,
                if self.cfg.role_name.is_empty() {
                    "无"
                } else {
                    &self.cfg.role_name
                },
                self.cfg.role_mode
            );
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail,
                },
                None,
                None,
            );
        }
        if plain == "/silent" || plain == "/quiet" {
            self.cfg.role_mode = "silent".into();
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail: "已进入静默模式：群友消息不再回复，仅管理员可对话。".into(),
                },
                None,
                None,
            );
        }
        if plain == "/active" || plain == "/speak" {
            self.cfg.role_mode = "active".into();
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail: "已退出静默模式，恢复正常回复。".into(),
                },
                None,
                None,
            );
        }
        if plain == "/role" || plain.starts_with("/role ") {
            let name = plain.trim_start_matches("/role").trim();
            let name: String = name
                .chars()
                .filter(|c| {
                    c.is_ascii_alphanumeric()
                        || *c == '_'
                        || *c == '-'
                        || ('\u{4e00}'..='\u{9fff}').contains(c)
                })
                .collect();
            if name.is_empty() || name == "off" || name == "clear" {
                self.cfg.role_name.clear();
                self.audits.push((
                    "owner-audit",
                    owner_audit(
                        "role.switch",
                        &msg.user_id.to_string(),
                        true,
                        "ownerQQ",
                        "allow",
                        true,
                        "",
                        key,
                        now,
                    ),
                ));
                return report(
                    key,
                    Decision::Held {
                        gate: "command",
                        detail: "已清除角色，恢复正常人格。".into(),
                    },
                    None,
                    None,
                );
            }
            self.cfg.role_name = name.clone();
            self.audits.push((
                "owner-audit",
                owner_audit(
                    "role.switch",
                    &msg.user_id.to_string(),
                    true,
                    "ownerQQ",
                    "allow",
                    true,
                    "",
                    key,
                    now,
                ),
            ));
            return report(
                key,
                Decision::Held {
                    gate: "command",
                    detail: format!("已切换角色：{name}。"),
                },
                None,
                None,
            );
        }
        // Other slash text falls through to reserved2 (surfcore sends it to DSH).
        let mut cloned = msg.clone();
        cloned.plain = plain.to_string();
        // Avoid recursion: temporarily mark by handling as a normal body.
        // The leading slash is not a known command, so re-enter past the command check.
        self.after_commands(&cloned, plain, key, now)
    }

    fn after_commands(
        &mut self,
        msg: &InboundMessage,
        plain: &str,
        key: &str,
        now: f64,
    ) -> TurnReport {
        if !self.engine_live() {
            return report(key, Decision::Ingest, None, None);
        }
        let sender_is_fish = fish_guard::is_fish_sender(
            &msg.display_name,
            &msg.user_id.to_string(),
            msg.is_owner,
            &self.cfg.fish,
        );
        self.record_inbound(key, msg, plain, sender_is_fish, now);
        let addressed = msg.kind != Kind::Group
            || msg.quote_target_is_self
            || pacing::segment_mentions_self(&msg.segments, &msg.self_id.to_string())
            || self.matcher.is_direct_address(
                &Val::str(plain),
                &Val::str(msg.self_id.to_string()),
                msg.kind.as_str(),
                &self.pack.name.to_lowercase(),
            );
        self.observe_pacing(key, addressed);
        let bootstrap_pending = !self
            .conversations
            .get(key)
            .unwrap()
            .get("bootstrapSent")
            .is_true();
        if bootstrap_pending && (msg.kind != Kind::Group || addressed) {
            self.conversations
                .get_mut(key)
                .unwrap()
                .set("bootstrapSent", Val::Bool(true));
            let wait = self.schedule(key, "bootstrap", now);
            return report(
                key,
                Decision::Wake {
                    reason: "bootstrap".into(),
                },
                wait,
                None,
            );
        }
        report(key, Decision::Ingest, None, None)
    }

    /// 这道门现在只回答"这个会话在不在黑名单里"：名单为空就是全放行。
    /// 灰度 stage 仍然在它之前生效（stage 决定谁能进 surf，黑名单只做排除）。
    fn admit(&self, key: &str) -> Admit {
        match self.cfg.rollout {
            RolloutStage::Off => Admit::Stage,
            RolloutStage::Owner => {
                if self.owner_private(key) {
                    Admit::In
                } else {
                    Admit::Stage
                }
            }
            RolloutStage::Group => {
                if self.owner_private(key) {
                    Admit::In
                } else if self.pilot_key(key) {
                    if self.blocked(key) {
                        Admit::Blocked
                    } else {
                        Admit::In
                    }
                } else {
                    Admit::Stage
                }
            }
            RolloutStage::Full => {
                // 主人自己的私聊永远放行：它是唯一的运维通道，不该被黑名单挡住
                //（游戏事件注入走的也是这个 key）。closed-agent 仍然只放主人私聊。
                if self.owner_private(key) {
                    Admit::In
                } else if self.cfg.current_mode == "closed-agent" || self.blocked(key) {
                    Admit::Blocked
                } else {
                    Admit::In
                }
            }
        }
    }

    /// The owner's own private conversation. The only key allowed to use the
    /// owner relay (`qq_relay_group_message`).
    pub(crate) fn owner_private(&self, key: &str) -> bool {
        let owner = self.cfg.owner_qq.trim();
        !owner.is_empty() && key == format!("private:{owner}")
    }

    /// 这一轮里主人是否在场：主人私聊，或群里由主人发话触发的那一轮。
    ///
    /// 「只有主人能用」的工具（工坊 / 电脑 / Minecraft 写操作）按它放行——
    /// 主人在群里发话时不存在权限问题；快照由 [`Host::assemble`] 在唤醒时写。
    pub(crate) fn owner_present(&self, key: &str) -> bool {
        self.owner_private(key)
            || (key.starts_with("group:")
                && self
                    .conversations
                    .get(key)
                    .is_some_and(|st| st.get("wakeOwner").is_true()))
    }

    fn pilot_key(&self, key: &str) -> bool {
        match self.cfg.pilot_group {
            Some(id) if id > 0 => key == format!("group:{id}"),
            _ => false,
        }
    }

    /// 黑名单命中：这个会话在不在这套名单里。名单为空 = 全放行。
    ///
    /// 认不出形状的 key（没有 `kind:id`、或未知 kind）一律按命中处理——
    /// 宁可少说一句，也不要让一个拼错的 key 绕过名单。
    fn blocked(&self, key: &str) -> bool {
        let Some((kind, id)) = key.split_once(':') else {
            return true;
        };
        let deny = match kind {
            "group" => &self.cfg.deny_groups,
            "private" => &self.cfg.deny_private,
            _ => return true,
        };
        deny.iter().any(|item| item == id)
    }

    fn audit_once(&mut self, scope: &str, key: &str, now: f64, window: f64) -> bool {
        let id = format!("{scope}|{key}");
        let last = self.audit_at.get(&id).copied().unwrap_or(0.0);
        if now - last < window {
            return false;
        }
        self.audit_at.insert(id, now);
        true
    }
}

fn fish_direct(st: Option<&Val>, fish: &FishGuardConfig, matcher: &AddressMatcher) -> bool {
    let Some(st) = st else { return false };
    st.get("unread").as_array().unwrap_or(&[]).iter().any(|m| {
        m.truthy()
            && !m.get("isSelf").truthy()
            && (m.get("isOwner").is_true()
                || (m.get("fish").is_false()
                    && !fish_guard::is_fish_sender(
                        &m.get("sender").to_string_or_empty(),
                        &m.get("userId").to_string_or_empty(),
                        m.get("isOwner").is_true(),
                        fish,
                    )
                    && (m.get("quoteTargetIsSelf").is_true()
                        || matcher.is_directed_at_ai(&Val::str(
                            m.get("plain").or(m.get("text")).to_string_or_empty(),
                        )))))
    })
}

fn fish_owner(st: Option<&Val>) -> bool {
    st.is_some_and(|st| {
        st.get("unread")
            .as_array()
            .unwrap_or(&[])
            .iter()
            .any(|m| m.truthy() && m.get("isOwner").is_true())
    })
}

enum Admit {
    In,
    /// The rollout stage does not include this key.
    Stage,
    /// Stage would allow it, but the block list (or closed-agent) says no.
    Blocked,
}

pub(crate) fn latest_owner_message(st: &Val) -> bool {
    st.get("unread")
        .as_array()
        .and_then(|rows| rows.last())
        .is_some_and(|m| {
            m.get("isOwner").is_true() && !m.get("isSelf").is_true() && !m.get("history").is_true()
        })
}

fn stamp_last_inbound(st: &mut Val, at_self: bool, transcript: Option<&str>) {
    let Val::Obj(fields) = st else { return };
    // 普通消息只留 200 字。语音的结尾可能才是问题，保留更长的正文。
    // 来源标记留到模型展示时再加，不改变叫名、命令与授权判定。
    let transcript = transcript.map(|text| {
        Val::str(
            text.chars()
                .take(crate::chat_turns::VOICE_TRANSCRIPT_CHARS)
                .collect::<String>(),
        )
    });
    for (field, value) in fields {
        if matches!(field.as_str(), "unread" | "recentMessages")
            && let Val::Arr(items) = value
            && let Some(last) = items.last_mut()
        {
            if at_self {
                last.set("atSelf", Val::Bool(true));
            }
            if let Some(plain) = &transcript {
                last.set("plain", plain.clone());
                last.set("voiceTranscribed", Val::Bool(true));
            }
        }
    }
}

fn report(
    key: &str,
    decision: Decision,
    batch_wait_ms: Option<f64>,
    prompt: Option<String>,
) -> TurnReport {
    TurnReport {
        key: key.to_string(),
        decision,
        batch_wait_ms,
        prompt,
    }
}

pub fn describe_report(rep: &TurnReport) -> String {
    let base = crate::runtime::describe(&rep.key, &rep.decision);
    match &rep.prompt {
        Some(p) => format!("{base} prompt_chars={}", p.chars().count()),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeqRng;
    use crate::store::memory::InMemoryMemoryCardStore;

    #[test]
    fn restore_conversation_clears_stale_busy_and_rearms_deferred_wake() {
        let mut h = host(vec![0.0; 64]);
        let mut st = Val::obj();
        st.set("wakeConfig", Val::obj());
        st.set("agentBusy", Val::Bool(true));
        st.set(
            "pendingWait",
            Val::obj()
                .with("purpose", "messages")
                .with("timeoutMs", 120000.0),
        );
        st.set(
            "pendingWakeReasons",
            Val::Arr(vec![Val::str("private"), Val::str("private")]),
        );
        st.set("unread", Val::Arr(vec![Val::obj().with("seq", 1.0)]));
        assert!(h.restore_conversation("private:10001", st, 5000.0));
        let got = h.conversations.get("private:10001").unwrap();
        assert!(!got.get("agentBusy").is_true());
        assert!(!got.get("pendingWait").is_object());
        assert_eq!(got.get("pendingWakeReason").to_string_or_empty(), "private");
        assert_eq!(got.get("pendingWakeDueAt").to_number(), 5000.0);
        assert_eq!(got.get("unread").as_array().map(|a| a.len()), Some(1));
        // A fresh session no longer defers new wakes behind the dead loop.
        assert!(h.schedule("private:10001", "private", 6000.0).is_some());
    }

    /// 唤醒时把「主人是否在场」快照进会话：群聊里主人发话的那一轮为真，
    /// 只有群友的一轮为假。工坊 / 电脑 / Minecraft 工具按它放行。
    ///
    /// 变异：删掉 `assemble` 里写 `wakeOwner` 的那段 ⇒ 第一条 assert 红。
    #[test]
    fn assemble_snapshots_whether_the_owner_is_present() {
        let mut h = host(vec![0.9; 8]);
        let now = 1_793_000_000_000.0;
        {
            let st = h.conv_mut("group:42");
            st.set(
                "unread",
                Val::Arr(vec![
                    Val::obj().with("isSelf", false).with("isOwner", false),
                    Val::obj().with("isSelf", false).with("isOwner", true),
                ]),
            );
        }
        let _ = h.assemble("group:42", "question", now);
        assert!(
            h.conversations
                .get("group:42")
                .unwrap()
                .get("wakeOwner")
                .is_true()
        );
        assert!(h.owner_present("group:42"));
        {
            let st = h.conv_mut("group:42");
            st.set(
                "unread",
                Val::Arr(vec![
                    Val::obj().with("isSelf", false).with("isOwner", false),
                ]),
            );
        }
        let _ = h.assemble("group:42", "question", now + 1_000.0);
        assert!(
            !h.conversations
                .get("group:42")
                .unwrap()
                .get("wakeOwner")
                .is_true()
        );
        assert!(!h.owner_present("group:42"));
    }

    #[test]
    fn a_group_member_cannot_borrow_an_earlier_owner_message() {
        let mut h = host(vec![0.9; 8]);
        let key = "group:42";
        let owner = Val::obj()
            .with("isOwner", true)
            .with("plain", "芸汐，查看游戏状态");
        let member = Val::obj()
            .with("isOwner", false)
            .with("plain", "芸汐，帮我操作电脑");
        for (unread, allowed) in [
            (
                vec![owner.clone().with("plain", "刚吃完饭"), member.clone()],
                false,
            ),
            (vec![member.clone(), owner.clone()], true),
            (vec![], false),
            (vec![member, owner.clone().with("history", true)], false),
            (vec![owner.with("isSelf", true)], false),
        ] {
            h.conv_mut(key).set("unread", Val::Arr(unread));
            h.assemble(key, "nameMention", 1_793_000_000_000.0);
            assert_eq!(h.owner_present(key), allowed);
        }
    }

    /// 主人私聊永远算「主人在场」，与群聊快照无关。
    #[test]
    fn owner_private_is_always_owner_present() {
        let h = host(vec![0.9; 8]);
        assert!(h.owner_present("private:10001"));
        assert!(!h.owner_present("private:20002"));
    }

    /// 黑名单是"排除法"：空名单全放行，命中的才挡；主人私聊连黑名单也不认——
    /// 游戏事件注入走的 `private:<owner>` 不能被自己写错的一条名单锁死。
    /// 变异：把 `admit` 里的 owner_private 分支去掉，第一条断言红。
    #[test]
    fn owner_private_is_admitted_even_when_blocked() {
        let mut h = host(vec![0.0; 64]);
        h.cfg.current_mode = "reserved2".into();
        h.cfg.deny_private = vec!["10001".into(), "20002".into()];
        assert!(h.key_allowed("private:10001"), "owner 私聊应放行");
        assert!(!h.key_allowed("private:20002"), "拉黑的私聊应拒绝");
        assert!(h.key_allowed("private:30003"), "不在黑名单的私聊应放行");
        assert!(h.key_allowed("group:42"), "不在黑名单的群应放行");
        h.cfg.deny_groups = vec!["42".into()];
        assert!(!h.key_allowed("group:42"), "拉黑的群应拒绝");
    }

    #[test]
    fn restore_conversation_leaves_idle_state_alone() {
        let mut h = host(vec![0.0; 64]);
        let mut st = Val::obj();
        st.set("wakeConfig", Val::obj());
        st.set("agentBusy", Val::Bool(false));
        assert!(!h.restore_conversation("private:10001", st, 5000.0));
        let got = h.conversations.get("private:10001").unwrap();
        assert!(got.get("pendingWakeReason").to_string_or_empty().is_empty());
        let token = got.get("agentToken").to_string_or_empty();
        assert!(!token.is_empty());
        h.restore_conversation("private:10001", got.clone(), 6000.0);
        assert_eq!(
            h.conversations["private:10001"].get("agentToken").as_str(),
            Some(token.as_str())
        );
    }

    /// 群里配的 probability 就按配的那个值抽：模型把概率压到 0.05，就按 0.05
    /// 抽，不再被 0.15 的地板抬回去；0 仍然表示关掉。
    /// 变异：恢复「向上抬到 0.15」的地板，抽到 0.1 的第一条会变 Wake。
    #[test]
    fn a_group_keeps_the_probability_the_model_configured() {
        let now = 1_793_000_000_000.0;
        let run = |roll: f64, probability: f64| {
            let mut h = host(vec![roll; 64]);
            let mut conv = social::new_conversation(&h.pack);
            conv.set("bootstrapSent", Val::Bool(true));
            let mut wc = conv.get("wakeConfig").clone();
            let mut tr = wc.get("triggers").clone();
            tr.set("probability", Val::Num(probability));
            wc.set("triggers", tr);
            conv.set("wakeConfig", wc);
            h.conversations.insert("group:42".into(), conv);
            let mut store = InMemoryMemoryCardStore::new();
            h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now)
                .decision
        };
        // 0.1 落在配置的 0.05 之上、旧地板 0.15 之下：只有地板还在时才会醒。
        assert_eq!(run(0.1, 0.05), Decision::Ingest);
        assert!(matches!(run(0.01, 0.05), Decision::Wake { reason } if reason == "probability"));
        assert_eq!(run(0.0, 0.0), Decision::Ingest);
    }

    /// 线上 2026-11-13：小群里对别人说的「你…吗」把她叫醒，一天 5 次，群里
    /// 当场说「咋老插话呢」。窄判据之后这类句子必须 Ingest；真的在叫她的
    /// 「你觉得呢」仍然走 question。
    /// 变异：把 `is_question_for_her` 换回 `is_directed_at_ai`，前四条都会 Wake。
    #[test]
    fn a_small_group_you_question_aimed_at_someone_else_stays_quiet() {
        let mut h = host(vec![0.99; 64]);
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        for line in [
            "你有懂的大佬吗",
            "气的不会被查吗",
            "Sir 哥 你那个店铺有推荐吗",
            "你怎么喜欢上这玩意了",
            "你直接去搜库拜来就有了",
        ] {
            let report = h.handle_message(&msg(Kind::Group, 10002, "乙", line), &mut store, now);
            assert_eq!(report.decision, Decision::Ingest, "{line}");
        }
        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "你觉得呢"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "question"),
            "{:?}",
            report.decision
        );
    }

    /// 一条消息在 @ 别人时，里面的「你」是对那个人说的，不算在叫她。
    /// 变异：去掉 `!at_other`，「你觉得呢」会 Wake question。
    #[test]
    fn an_at_to_someone_else_is_not_a_question_for_her() {
        let mut h = host(vec![0.99; 64]);
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let mut message = msg(Kind::Group, 10002, "乙", "你觉得呢");
        message.segments = Val::Arr(vec![
            Val::obj()
                .with("type", "at")
                .with("data", Val::obj().with("qq", "12345")),
        ]);
        let report = h.handle_message(&message, &mut store, now);
        assert_eq!(report.decision, Decision::Ingest);
    }

    /// 未点名插话的最小间隔：20 分钟前插过一句，这一句仍不许开口；31 分钟前
    /// 就可以（小时上限单独由 `hourly_interject_cap_blocks_another_chime` 守）。
    /// 变异：把 `INTERJECT_COOLDOWN_MS` 改回 10 分钟，前半段会 Wake。
    #[test]
    fn a_second_chime_waits_thirty_minutes() {
        let now = 1_793_000_000_000.0;
        let run = |last_soft_wake_ago_ms: f64| {
            let mut h = host(vec![0.0; 64]);
            h.cfg.token_guard.enabled = false;
            let mut conv = social::new_conversation(&h.pack);
            conv.set("bootstrapSent", Val::Bool(true));
            conv.set("lastSoftWakeAt", Val::Num(now - last_soft_wake_ago_ms));
            h.conversations.insert("group:42".into(), conv);
            let mut store = InMemoryMemoryCardStore::new();
            h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now)
                .decision
        };
        assert_eq!(run(20.0 * 60.0 * 1000.0), Decision::Ingest);
        assert!(matches!(
            run(31.0 * 60.0 * 1000.0),
            Decision::Wake { reason } if reason == "probability"
        ));
    }

    /// 深记忆要真的进唤醒提示：相关事实与人物画像都在 memory_card 之后。
    #[test]
    fn deep_facts_and_profiles_reach_the_wake_prompt() {
        let mut h = host(vec![0.9; 64]);
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "unread",
            Val::Arr(vec![
                Val::obj()
                    .with("seq", 1.0)
                    .with("plain", "我对花生过敏")
                    .with("text", "我对花生过敏")
                    .with("sender", "乙")
                    .with("userId", "10002")
                    .with("isSelf", false),
            ]),
        );
        h.conversations.insert("group:42".into(), conv);
        let fact = crate::deep_memory::MemoryFact::from_new(
            &crate::deep_memory::NewFact {
                text: "乙对花生过敏".into(),
                subject: "person:10002".into(),
                kind: "identity".into(),
                importance: 4,
                confidence: 4,
                evidence: vec![crate::deep_memory::Evidence {
                    seq: 1,
                    message_id: "m1".into(),
                    quote: "我对花生过敏".into(),
                }],
            },
            "f1".into(),
            "group:42",
            now,
        );
        h.facts.insert("group:42".into(), vec![fact]);
        let prompt = h.assemble("group:42", "atMention", now);
        assert!(prompt.contains("【相关记忆-内部参考】"), "{prompt}");
        assert!(prompt.contains("乙对花生过敏"), "{prompt}");
        assert!(prompt.contains("【人物画像-内部参考】"), "{prompt}");
        assert!(prompt.contains("不确定信息"), "{prompt}");
    }

    /// 一批消息没有触发唤醒就到期了，下一条应当重新按安静期开批，而不是
    /// 继续吃上一批的 8 秒上限。
    #[test]
    fn an_expired_batch_starts_a_fresh_quiet_window() {
        let mut h = host(vec![0.9; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let first = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(matches!(first.decision, Decision::Ingest));
        let second = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "还在吗"),
            &mut store,
            now + 35_000.0,
        );
        assert!(matches!(second.decision, Decision::Ingest));
        let deadline = h.conversations["group:42"]
            .get("debounce")
            .get("deadline")
            .to_number();
        assert!(
            (deadline - (now + 37_000.0)).abs() < 1.0,
            "deadline={deadline}"
        );
    }

    /// 私聊是硬触发，不能被群聊的 8 秒批次拖住。
    #[test]
    fn private_messages_use_the_one_second_cap() {
        let mut h = host(vec![0.9; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("private:10001".into(), conv);
        let report = h.handle_message(&msg(Kind::Private, 10001, "甲", "在吗"), &mut store, now);
        assert!(
            matches!(report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );
        let wait = report.batch_wait_ms.expect("batch wait");
        assert!(wait <= 1_100.0, "wait={wait}");
    }

    /// 冷启动的第一条私聊也要按硬触发走，不能等满 8 秒。
    #[test]
    fn private_bootstrap_is_also_capped_at_one_second() {
        let mut h = host(vec![0.9; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        h.conversations
            .insert("private:10001".into(), social::new_conversation(&h.pack));
        let report = h.handle_message(&msg(Kind::Private, 10001, "甲", "在吗"), &mut store, now);
        assert!(
            matches!(report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );
        let wait = report.batch_wait_ms.expect("batch wait");
        assert!(wait <= 1_100.0, "wait={wait}");
    }

    /// 非主人私聊在睡觉时段（23:30–07:00）不立刻叫醒她：消息落未读，
    /// 排到 07:00 再把夜里积压的一起给她；主人私聊和白天都不受影响。
    ///
    /// 变异：删掉 `choose_wake` 里的 quiet 分支 ⇒ 本条红。
    #[test]
    fn a_non_owner_private_message_at_night_waits_for_morning() {
        let mut h = host(vec![0.9; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let night = shanghai_ms(2026, 12, 2, 23, 45);
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("private:10002".into(), conv);
        let report = h.handle_message(
            &msg(Kind::Private, 10002, "乙", "睡了吗"),
            &mut store,
            night,
        );
        assert!(
            matches!(report.decision, Decision::Ingest),
            "{:?}",
            report.decision
        );
        let st = h.conversations.get("private:10002").unwrap();
        let due = st.get("pendingWakeDueAt").to_number();
        assert!(
            (due - shanghai_ms(2026, 12, 3, 7, 0)).abs() < 1.0,
            "due={due}"
        );
        assert_eq!(
            st.get("pendingWakeReason").to_string_or_empty(),
            "quietHours"
        );

        let reports = h.pump(shanghai_ms(2026, 12, 3, 7, 0));
        let wake = reports
            .iter()
            .find(|report| matches!(report.decision, Decision::Wake { .. }))
            .expect("07:00 应把夜里的私聊叫醒");
        let prompt = wake.prompt.as_deref().unwrap_or("");
        assert!(prompt.contains("早上补回"), "{prompt}");

        // 主人私聊夜里照常回。
        let mut h = host(vec![0.9; 64]);
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("private:10001".into(), conv);
        let report = h.handle_message(&msg(Kind::Private, 10001, "甲", "在吗"), &mut store, night);
        assert!(
            matches!(report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );

        // 白天普通私聊照常。
        let mut h = host(vec![0.9; 64]);
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("private:10002".into(), conv);
        let day = shanghai_ms(2026, 12, 2, 10, 0);
        let report = h.handle_message(&msg(Kind::Private, 10002, "乙", "在吗"), &mut store, day);
        assert!(
            matches!(report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );

        // 凌晨 6:30 也要等到当天 07:00，不是立刻回。
        let mut h = host(vec![0.9; 64]);
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("private:10002".into(), conv);
        let early = shanghai_ms(2026, 12, 3, 6, 30);
        let report = h.handle_message(
            &msg(Kind::Private, 10002, "乙", "醒了吗"),
            &mut store,
            early,
        );
        assert!(
            matches!(report.decision, Decision::Ingest),
            "{:?}",
            report.decision
        );
        let due = h
            .conversations
            .get("private:10002")
            .unwrap()
            .get("pendingWakeDueAt")
            .to_number();
        assert!(
            (due - shanghai_ms(2026, 12, 3, 7, 0)).abs() < 1.0,
            "due={due}"
        );
    }

    /// 已经到点的 pending wake 不能被下一条消息推到 8 秒后。
    #[test]
    fn a_due_pending_wake_is_not_pushed_back_by_a_new_message() {
        let mut h = host(vec![0.9; 64]);
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("pendingWakeReason", Val::str("atMention"));
        conv.set("pendingWakeDueAt", Val::Num(now));
        h.conversations.insert("group:42".into(), conv);
        let wait = h
            .arm_wake("group:42", "atMention", now + 1_000.0)
            .expect("armed");
        assert_eq!(wait, 0.0);
    }

    /// @ 到达时要把整批窗口从 8 秒压到 1 秒；否则她会看着一句“在吗”等满
    /// 一个固定窗口。
    #[test]
    fn at_mention_pulls_the_batch_window_to_one_second() {
        let mut h = host(vec![0.9; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);

        let first = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(matches!(first.decision, Decision::Ingest));

        let mut at = msg(Kind::Group, 10002, "乙", "在吗");
        at.quote_target_is_self = true;
        let second = h.handle_message(&at, &mut store, now + 100.0);
        assert!(
            matches!(second.decision, Decision::Wake { .. }),
            "{:?}",
            second.decision
        );
        let wait = second.batch_wait_ms.expect("batch wait");
        assert!(wait <= 1_100.0, "wait={wait}");
    }

    /// 最近一小时已经发了 12 条时，普通消息的概率要被压到 1/4；@ 不受影响。
    #[test]
    fn reply_budget_tightens_only_soft_wakes() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.5; 64]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        let mut wc = conv.get("wakeConfig").clone();
        let mut tr = wc.get("triggers").clone();
        tr.set("probability", Val::Num(1.0));
        wc.set("triggers", tr);
        conv.set("wakeConfig", wc);
        conv.set(
            "sendTimes",
            Val::Arr(
                (0..12)
                    .map(|index| Val::Num(now - index as f64 * 1000.0))
                    .collect(),
            ),
        );
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(
            matches!(report.decision, Decision::Ingest),
            "{:?}",
            report.decision
        );

        let mut h = host(vec![0.5; 64]);
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        let mut wc = conv.get("wakeConfig").clone();
        let mut tr = wc.get("triggers").clone();
        tr.set("probability", Val::Num(1.0));
        wc.set("triggers", tr);
        conv.set("wakeConfig", wc);
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(
            matches!(report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );
    }

    /// 冷群消息不一定叫醒她，但说话的人必须进索引：代发靠它找人。
    /// 变异：去掉 `record_inbound` 末尾的 `note_group_speaker`，这条红。
    #[test]
    fn inbound_group_messages_join_the_speaker_index() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("wakeConfig", Val::obj());
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(&msg(Kind::Group, 10002, "南竹", "在吗"), &mut store, now);
        assert!(
            h.group_speakers
                .get("group:42")
                .is_some_and(|names| names.iter().any(|name| name == "南竹")),
            "{:?}",
            h.group_speakers
        );
    }

    /// 懒加载恢复的群会话也要把发言人补进索引，否则代发按人名找群会漏。
    #[test]
    fn restoring_a_group_indexes_its_recent_speakers() {
        let mut h = host(vec![0.0; 64]);
        let mut st = Val::obj();
        st.set("wakeConfig", Val::obj());
        st.set(
            "recentMessages",
            Val::Arr(vec![
                Val::obj().with("sender", "南竹").with("isSelf", false),
                Val::obj().with("sender", "我").with("isSelf", true),
                Val::obj().with("sender", "南竹").with("isSelf", false),
            ]),
        );
        h.restore_conversation("group:42", st, 1_000.0);
        assert_eq!(
            h.group_speakers
                .get("group:42")
                .cloned()
                .unwrap_or_default(),
            vec!["南竹".to_string()]
        );
    }

    /// 重启时超过 10 分钟的暂存发送必须丢弃：补发等于把过时内容突然发出去。
    ///
    /// 变异：把 `prune_stale_held_outbound` 的过滤条件改成恒真 ⇒ 两条都留下，本条红。
    #[test]
    fn restore_drops_stale_held_outbound_but_keeps_recent() {
        let mut h = host(vec![0.0; 64]);
        let mut st = Val::obj();
        st.set("wakeConfig", Val::obj());
        st.set(
            "heldOutbound",
            Val::Arr(vec![
                Val::obj().with("at", 1_000.0).with("status", "held"),
                Val::obj().with("at", 699_000.0).with("status", "held"),
            ]),
        );
        h.restore_conversation("private:10001", st, 700_000.0);
        let held = h
            .conversations
            .get("private:10001")
            .and_then(|st| {
                st.get("heldOutbound")
                    .as_array()
                    .map(|items| items.to_vec())
            })
            .expect("heldOutbound 应存在");
        assert_eq!(held.len(), 1, "只保留 10 分钟内的那条");
        assert_eq!(held[0].get("at").to_number(), 699_000.0);
    }

    /// 忙碌期间到达的消息被压进 `pendingWakeReasons`；回合结束后必须释放。
    ///
    /// 变异：把 `release_deferred_wakes` 里 `agentBusy` 的早退去掉（忙碌时也释放）
    /// 或清空队列后不写 `pendingWakeReason`，都会让这条红。
    #[test]
    fn deferred_wakes_are_released_only_after_the_agent_stops() {
        let mut h = host(vec![0.0; 64]);
        let mut st = Val::obj();
        st.set("wakeConfig", Val::obj());
        st.set("agentBusy", Val::Bool(true));
        st.set(
            "pendingWakeReasons",
            Val::Arr(vec![Val::str("atMention"), Val::str("private")]),
        );
        h.conversations.insert("private:10001".into(), st);

        // 回合还在跑：不释放，继续留在队列里。
        h.release_deferred_wakes(5_000.0);
        let got = h.conversations.get("private:10001").unwrap();
        assert!(got.get("pendingWakeReason").to_string_or_empty().is_empty());
        assert_eq!(
            got.get("pendingWakeReasons").as_array().map(|a| a.len()),
            Some(2)
        );

        // 回合结束：只保留优先级最高的一条（private = 100 > atMention = 90），
        // 并把它变成到期的 pendingWakeReason，供 pump 使用。
        h.conversations
            .get_mut("private:10001")
            .expect("会话应存在")
            .set("agentBusy", Val::Bool(false));
        h.release_deferred_wakes(6_000.0);
        let got = h.conversations.get("private:10001").unwrap();
        assert_eq!(got.get("pendingWakeReason").to_string_or_empty(), "private");
        assert_eq!(got.get("pendingWakeDueAt").to_number(), 6_000.0);
        assert!(
            got.get("pendingWakeReasons")
                .as_array()
                .is_some_and(|reasons| reasons.is_empty())
        );
    }

    /// 鱼群豁免从 `[surf]` 落到 `HostCfg.fish`：只加字段不接这里，配置是
    /// 死字段。变异：删掉 `apply_rollout` 里的两行赋值即红。
    #[test]
    fn rollout_applies_fish_exemptions_to_the_host() {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        let rollout: RolloutConfig = toml::from_str(
            "stage = \"full\"\nfish_exempt_names = [\"韭菜胖头鱼\"]\nfish_exempt_ids = [\"2936381527\"]\n",
        )
        .expect("解析");
        cfg.apply_rollout(&rollout);
        assert_eq!(cfg.fish.exempt_names, vec!["韭菜胖头鱼".to_string()]);
        assert_eq!(cfg.fish.exempt_ids, vec!["2936381527".to_string()]);
    }

    /// `daily_cost_cny` 必须按自然日滚动：账本按天汇总，而进程常常跨零点长跑。
    /// 变异：删掉 `HostCfg::daily_cost` 里的跨天清零 ⇒ 本条红（2026-12-01 线上
    /// 11-30 的 ¥2.23 被带进 12-01，17:30 就撞了 ¥8 日闸）。
    #[test]
    fn daily_cost_resets_when_the_local_day_rolls_over() {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        let before_midnight = shanghai_ms(2026, 12, 1, 23, 0);
        let after_midnight = shanghai_ms(2026, 12, 2, 0, 10);
        cfg.seed_daily_cost(before_midnight, 2.2330);
        cfg.charge_daily_cost(before_midnight, 5.7767);
        assert!((cfg.daily_cost(before_midnight) - 8.0097).abs() < 1e-9);
        assert_eq!(cfg.daily_cost(after_midnight), 0.0);
        cfg.charge_daily_cost(after_midnight, 0.5);
        assert!((cfg.daily_cost(after_midnight) - 0.5).abs() < 1e-9);
    }

    /// 测试/夹具会直接给 `daily_cost_cny` 赋值；这种没有日键的值第一次读到时
    /// 按当天绑定但**不清零**，否则所有「预置超预算」的用例都会静默失效。
    #[test]
    fn an_unbound_daily_cost_is_adopted_without_clearing() {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.daily_cost_cny = 99.0;
        let day = shanghai_ms(2026, 12, 1, 9, 0);
        assert!((cfg.daily_cost(day) - 99.0).abs() < 1e-9);
        // 绑定之后，跨天照常清零。
        assert_eq!(cfg.daily_cost(shanghai_ms(2026, 12, 2, 0, 10)), 0.0);
    }

    fn shanghai_ms(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> f64 {
        use chrono::TimeZone;
        crate::token_guard::DEFAULT_TZ
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("上海时区没有歧义")
            .timestamp_millis() as f64
    }

    fn host(rng: Vec<f64>) -> Host {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.admin = Val::obj()
            .with("qq", "10001")
            .with("displayName", "甲")
            .with("gentle", true);
        cfg.self_user_id = "90000".into();
        Host::new(pack, cfg, Box::new(SeqRng::new(rng)))
    }

    #[test]
    fn loaded_wake_is_not_consumed_after_blocking() {
        let mut h = host(vec![0.5; 16]);
        let now = 1_793_000_000_000.0;
        let key = "private:20002";
        let st = h.conv_mut(key);
        st.set("pendingWakeReason", Val::str("private"));
        st.set("pendingWakeDueAt", Val::Num(now));
        h.cfg.deny_private.push("20002".into());
        assert!(h.pump(now).is_empty());
        assert_eq!(
            h.conversations[key].get("pendingWakeReason").as_str(),
            Some("private")
        );
    }

    /// 宿主链式回合收尾时拿不到驱动槽的唤醒：放回暂存队列，等那个会话的回合
    /// 结束后由 `release_deferred_wakes` 重新排上。
    ///
    /// 变异：把 `requeue_wake` 改成什么都不做 ⇒ 最后两条断言红。
    #[test]
    fn a_requeued_wake_is_released_once_the_busy_turn_ends() {
        let mut host = host(vec![0.5]);
        let now = 1_793_000_000_000.0;
        let pack = host.pack.clone();
        let mut st = crate::social::new_conversation(&pack);
        st.set("agentBusy", Val::Bool(true));
        host.conversations.insert("group:42".into(), st);
        host.requeue_wake("group:42", "atMention");
        host.release_deferred_wakes(now);
        assert_eq!(
            host.conversations["group:42"]
                .get("pendingWakeReason")
                .to_string_or_empty(),
            "",
            "回合还在跑时不放出来"
        );
        host.conversations
            .get_mut("group:42")
            .unwrap()
            .set("agentBusy", Val::Bool(false));
        host.release_deferred_wakes(now);
        let st = &host.conversations["group:42"];
        assert_eq!(
            st.get("pendingWakeReason").to_string_or_empty(),
            "atMention"
        );
        assert!(st.get("pendingWakeDueAt").to_number() >= now);
    }

    fn msg(kind: Kind, uid: i64, name: &str, text: &str) -> InboundMessage {
        InboundMessage {
            kind,
            conversation_id: if kind == Kind::Private { uid } else { 42 },
            user_id: uid,
            self_id: 90000,
            message_id: 0,
            display_name: name.into(),
            plain: text.into(),
            segments: Val::Arr(vec![]),
            is_owner: uid == 10001,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    #[test]
    fn voice_fetch_checks_sender_and_conversation_before_recognition() {
        let mut h = host(vec![]);
        let mut message = msg(Kind::Group, 10002, "乙", "[语音]");
        assert!(h.accepts_voice(&message));
        message.sender_blocked = true;
        assert!(!h.accepts_voice(&message));
        message.sender_blocked = false;
        h.cfg.deny_users.push("10002".into());
        assert!(!h.accepts_voice(&message));
        let report = h.handle_message(&message, &mut InMemoryMemoryCardStore::new(), 1.);
        assert!(matches!(
            report.decision,
            Decision::Drop {
                reason: "senderBlocked"
            }
        ));
        h.cfg.deny_users.clear();
        assert!(!h.accepts_voice(&msg(Kind::Private, 90000, "我", "[语音]")));
        h.cfg.deny_groups.push("42".into());
        assert!(!h.accepts_voice(&message));
        h.cfg.rollout = RolloutStage::Off;
        assert!(!h.accepts_voice(&msg(Kind::Private, 10001, "甲", "[语音]")));
    }

    #[test]
    fn voice_transcripts_keep_sender_permissions_and_conversation_context() {
        let mut h = host(vec![0.9; 16]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = shanghai_ms(2026, 12, 3, 10, 0);
        let key = "private:10001";
        h.handle_message(
            &msg(Kind::Private, 10001, "甲", "刚才说的海边"),
            &mut store,
            now,
        );
        let text = format!("帮我发空间：{}\n还有海鸥", "落日".repeat(120));
        let mut message = msg(Kind::Private, 10001, "甲", &text);
        message.segments = Val::Arr(vec![
            Val::obj().with("type", "record").with("transcribed", true),
        ]);
        h.handle_message(&message, &mut store, now + 1.);
        assert_eq!(
            crate::turn_policy::publication(&h, key),
            Some(crate::blog::QZONE_POST_TOOL)
        );
        let mut st = social::export_conversation(&h.conversations[key]);
        let chat =
            crate::chat_turns::build(&mut st, now + 2., "private", "芸汐", &Default::default());
        assert_eq!(chat.current.len(), 1);
        assert_eq!(
            chat.current[0].content,
            format!(
                "[主人·甲] 刚才说的海边\n[主人·甲] [语音转写] 帮我发空间：{} 还有海鸥",
                "落日".repeat(120)
            )
        );
        st.set("unread", Val::Arr(vec![]));
        let chat =
            crate::chat_turns::build(&mut st, now + 3., "private", "芸汐", &Default::default());
        assert!(
            chat.history[0]
                .content
                .contains("[主人·甲] [语音转写] 帮我发空间")
        );
        assert!(chat.history[0].content.ends_with('…'));

        let mut group = msg(Kind::Group, 10002, "乙", "芸汐，帮我发空间：今天的海");
        group.segments = Val::Arr(vec![
            Val::obj().with("type", "voice").with("transcribed", true),
        ]);
        h.conv_mut("group:42").set("bootstrapSent", Val::Bool(true));
        let report = h.handle_message(&group, &mut store, now);
        assert!(matches!(report.decision, Decision::Wake { reason } if reason == "nameMention"));
        assert_eq!(crate::turn_policy::publication(&h, "group:42"), None);
        let st = h.conversations.get_mut("group:42").unwrap();
        let chat = crate::chat_turns::build(st, now, "nameMention", "芸汐", &Default::default());
        assert_eq!(
            chat.current[0].content,
            "[乙] [语音转写] 芸汐，帮我发空间：今天的海"
        );
    }

    #[test]
    fn unrecognized_audio_and_plain_text_are_not_transcripts() {
        let mut h = host(vec![0.9; 8]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = shanghai_ms(2026, 12, 3, 10, 0);
        let mut message = msg(Kind::Private, 10001, "甲", "[语音]");
        message.segments = Val::Arr(vec![Val::obj().with("type", "record")]);
        h.handle_message(&message, &mut store, now);
        message.plain = "文字".repeat(150);
        message.segments = Val::Arr(vec![
            Val::obj().with("type", "text").with("transcribed", true),
        ]);
        h.handle_message(&message, &mut store, now + 1.);
        let st = h.conversations.get_mut("private:10001").unwrap();
        let chat = crate::chat_turns::build(st, now + 2., "private", "芸汐", &Default::default());
        assert_eq!(
            chat.current[0].content,
            format!("[主人·甲] [语音]\n[主人·甲] {}", "文字".repeat(100))
        );
    }

    fn pending_ask(owner_only: bool, now: f64) -> Val {
        Val::obj()
            .with("question", "今晚吃什么？")
            .with("ownerOnly", owner_only)
            .with("at", now)
            .with("timeoutMs", 300_000.0)
            .with("answer", Val::Null)
            .with("answeredBy", Val::Null)
            .with("answeredAt", 0.0)
    }

    /// 收尾后两分钟内，刚才在对话里的人补一句（「那你发一下」）要能叫醒她；
    /// 同一次收尾只叫一次。线上 784469488 那天就是这句被当成背景消息吞了。
    /// 变异：删掉 `trigger` 里的 `follow_up_wake` 调用 ⇒ 本条红。
    #[test]
    fn a_follow_up_line_wakes_her_once_after_she_closes() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "这图我收下了"),
            &mut store,
            now,
        );
        h.conversations.get_mut("group:42").unwrap().set(
            "closure",
            Val::obj()
                .with("at", now)
                .with("cooldownUntil", now + 1_200_000.0),
        );
        let report = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "那你发一下"),
            &mut store,
            now + 60_000.0,
        );
        assert!(
            matches!(report.decision, Decision::Wake { ref reason } if reason == "followUp"),
            "{:?}",
            report.decision
        );
        let again = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "还在吗"),
            &mut store,
            now + 70_000.0,
        );
        assert!(
            matches!(again.decision, Decision::Ingest),
            "{:?}",
            again.decision
        );
    }

    /// 收尾后的接话只给窗口内、且刚才确实在对话里的人。
    /// 变异：去掉 `follow_up_wake` 里的参与者判断 ⇒ 陌生人那条红。
    #[test]
    fn a_follow_up_only_covers_participants_and_two_minutes() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(&msg(Kind::Group, 10002, "甲", "先这样"), &mut store, now);
        h.conversations.get_mut("group:42").unwrap().set(
            "closure",
            Val::obj()
                .with("at", now)
                .with("cooldownUntil", now + 1_200_000.0),
        );
        // 窗口外（3 分钟）不接。
        let late = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "还在吗"),
            &mut store,
            now + 180_000.0,
        );
        assert!(
            matches!(late.decision, Decision::Ingest),
            "{:?}",
            late.decision
        );

        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(&msg(Kind::Group, 10002, "甲", "先这样"), &mut store, now);
        h.conversations.get_mut("group:42").unwrap().set(
            "closure",
            Val::obj()
                .with("at", now)
                .with("cooldownUntil", now + 1_200_000.0),
        );
        // 没参与刚才那段的人说一句明显在问人的话：仍然不接。
        // 这一句必须过得去内容门槛（`你觉得呢`），否则它会被另一条判据拦下，
        // 本条就测不到「参与者」这一格了。
        let stranger = h.handle_message(
            &msg(Kind::Group, 10003, "乙", "你觉得呢"),
            &mut store,
            now + 60_000.0,
        );
        assert!(
            matches!(stranger.decision, Decision::Ingest),
            "{:?}",
            stranger.decision
        );
    }

    /// 媒体的占位符不是「人打的字」。变异：让 `plain_is_only_media` 恒
    /// `false`，前三条断言红。
    #[test]
    fn media_placeholders_are_not_typed_text() {
        for text in [
            "[图片]",
            "[表情:这样吗]",
            "[图片][表情]",
            "[语音]",
            "[文件 a.pdf]",
        ] {
            assert!(plain_is_only_media(text), "{text}");
        }
        for text in ["[图片] 好看吗", "那你发一下", "在吗", ""] {
            assert!(!plain_is_only_media(text), "{text}");
        }
    }

    /// 收尾后的接话只认真的在跟她说的那一句：自言自语和纯图片都不算。
    /// 变异：删掉 `follow_up_wake` 里 `follow_up_reads_as_addressed` 那道门，
    /// 第一条断言红；删掉 `plain_is_only_media`，第三条断言红。
    #[test]
    fn a_follow_up_needs_a_line_addressed_to_her() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(&msg(Kind::Group, 10002, "甲", "先这样"), &mut store, now);
        h.conversations.get_mut("group:42").unwrap().set(
            "closure",
            Val::obj()
                .with("at", now)
                .with("cooldownUntil", now + 1_200_000.0),
        );
        // 2026-11-12 09:19 群 784469488 的原句：不是对她说的，不接。
        let aside = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "被我发现问题然后改了"),
            &mut store,
            now + 10_000.0,
        );
        assert!(
            matches!(aside.decision, Decision::Ingest),
            "{:?}",
            aside.decision
        );
        // 纯图片（渲染成 `[图片]`）：甩个图不算补了一句话。
        let picture = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "[图片]"),
            &mut store,
            now + 20_000.0,
        );
        assert!(
            matches!(picture.decision, Decision::Ingest),
            "{:?}",
            picture.decision
        );
        // 表情包的摘要是贴纸上的字，可能自带问句（`[表情:这样吗]`）。这类
        // 消息只有媒体、没有人打的话，同样不算接话 —— 这条专门盯住媒体判据：
        // 去掉 `plain_is_only_media` 它就会因为「吗」被当成问句醒过来。
        let sticker = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "[表情:这样吗]"),
            &mut store,
            now + 25_000.0,
        );
        assert!(
            matches!(sticker.decision, Decision::Ingest),
            "{:?}",
            sticker.decision
        );
        // 真接话仍然要能叫醒她（一次收尾只给一次）。
        let follow = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "那你发一下"),
            &mut store,
            now + 30_000.0,
        );
        assert!(
            matches!(follow.decision, Decision::Wake { ref reason } if reason == "followUp"),
            "{:?}",
            follow.decision
        );
    }

    /// 收尾接话不能被 120 秒最小间隔吞掉：它是同一个人在她刚说完之后接的一句，
    /// 等间隔过去再回等于没回。2026-11-21 群 784469488：@ 唤醒后 46 秒，主人
    /// 追问「可信度怎么样」，被间隔拦下、软唤醒又不重试，消息一直留在未读。
    /// 变异：把 `direct_wake` 里的 `is_follow_up_wake` 去掉，这条会红。
    #[test]
    fn a_large_group_follow_up_beats_the_wake_gap() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9]);
        h.cfg.member_count = 200.0;
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        // 10 秒前刚醒过：还差 110 秒才到 120 秒最小间隔。
        conv.set("wakeTimes", Val::Arr(vec![Val::Num(now - 10_000.0)]));
        h.conversations.insert("group:42".into(), conv);
        let _ = h.handle_message(&msg(Kind::Group, 10002, "甲", "先这样"), &mut store, now);
        h.conversations.get_mut("group:42").unwrap().set(
            "closure",
            Val::obj()
                .with("at", now)
                .with("cooldownUntil", now + 1_200_000.0),
        );
        let scheduled = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "那你发一下"),
            &mut store,
            now + 1_000.0,
        );
        assert!(
            matches!(scheduled.decision, Decision::Wake { ref reason } if reason == "followUp"),
            "{:?}",
            scheduled.decision
        );
        // 批量窗口收口时才过限流闸。
        let fired = h.pump(now + 9_000.0);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(
            matches!(fired[0].decision, Decision::Wake { ref reason } if reason == "followUp"),
            "{:?}",
            fired[0].decision
        );
    }

    /// 被限流拦下的软唤醒不再排重试：补上来的只会是一句过期的话。
    /// 硬直呼（被 @）照旧排，它不会过期。
    /// 变异：把 `soft_wake_retry_worth_it` 改成恒 `true`，软唤醒那条断言红。
    #[test]
    fn a_blocked_soft_wake_is_not_retried_later() {
        let now = 1_793_000_000_000.0;

        // 软唤醒：大群里「你能不能…」这种不带 @ 的直呼（directAddress）撞上
        // 120 秒最小间隔。followUp 不走这条路（见上一条）。
        let mut h = host(vec![0.9]);
        h.cfg.member_count = 200.0;
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeConfig", Val::obj());
        conv.set("wakeTimes", Val::Arr(vec![Val::Num(now - 10_000.0)]));
        conv.set("rateRetryDueAt", Val::Num(0.0));
        conv.set("rateRetryReason", Val::str(""));
        h.conversations.insert("group:42".into(), conv);
        let scheduled = h.handle_message(
            &msg(Kind::Group, 10002, "甲", "你能不能上这个控制台"),
            &mut store,
            now,
        );
        assert!(
            matches!(scheduled.decision, Decision::Wake { ref reason } if reason == "directAddress"),
            "{:?}",
            scheduled.decision
        );
        // 批量窗口收口时才过限流闸。
        let fired = h.pump(now + 10_000.0);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(
            matches!(
                fired[0].decision,
                Decision::Blocked {
                    gate: "tokenGuard",
                    ..
                }
            ),
            "{:?}",
            fired[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        assert_eq!(st.get("rateRetryDueAt").to_number(), 0.0);
        assert!(st.get("rateRetryReason").to_string_or_empty().is_empty());
        assert!(h.pump(now + 200_000.0).is_empty());

        // 硬直呼：关掉「直呼跳过间隔」，@ 撞上间隔时仍然排重试。
        let mut h = host(vec![0.9]);
        h.cfg.token_guard.direct_bypass_gap = false;
        let mut store = InMemoryMemoryCardStore::new();
        // 这里要的是默认触发器（含 atMention），所以不要清空 `wakeConfig`。
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("wakeTimes", Val::Arr(vec![Val::Num(now - 10_000.0)]));
        conv.set("rateRetryDueAt", Val::Num(0.0));
        conv.set("rateRetryReason", Val::str(""));
        h.conversations.insert("group:42".into(), conv);
        let mut at = msg(Kind::Group, 10002, "甲", "在吗");
        at.quote_target_is_self = true;
        let scheduled = h.handle_message(&at, &mut store, now);
        assert!(
            matches!(scheduled.decision, Decision::Wake { ref reason } if reason == "atMention"),
            "{:?}",
            scheduled.decision
        );
        let fired = h.pump(now + 10_000.0);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(
            matches!(
                fired[0].decision,
                Decision::Blocked {
                    gate: "tokenGuard",
                    ..
                }
            ),
            "{:?}",
            fired[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        assert!(st.get("rateRetryDueAt").to_number() > now);
        assert_eq!(st.get("rateRetryReason").to_string_or_empty(), "atMention");
    }

    /// 她刚说完的 45 秒内，新的 @ 不直接唤醒，而是排到窗口结束、和后面的
    /// 消息合并回答。2026-11-22 群 641996763 的 21 条就是「每 20 秒 @ 一次、
    /// 每次都立刻醒」堆出来的。
    /// 变异：删掉 `fire` 里的 `directPacing` 段，`pump(now+10s)` 会直接 Wake。
    #[test]
    fn a_hard_direct_wake_waits_out_her_just_sent_line() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("lastAiReplyAt", Val::Num(now - 10_000.0));
        h.conversations.insert("group:42".into(), conv);
        let mut at = msg(Kind::Group, 10002, "甲", "在吗");
        at.quote_target_is_self = true;
        let scheduled = h.handle_message(&at, &mut store, now);
        assert!(
            matches!(scheduled.decision, Decision::Wake { ref reason } if reason == "atMention"),
            "{:?}",
            scheduled.decision
        );
        let blocked = h.pump(now + 10_000.0);
        assert_eq!(blocked.len(), 1, "{blocked:?}");
        assert!(
            matches!(
                blocked[0].decision,
                Decision::Blocked {
                    gate: "directPacing",
                    ..
                }
            ),
            "{:?}",
            blocked[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        let due = st.get("rateRetryDueAt").to_number();
        assert!(due > now + 10_000.0 && due <= now + 50_000.0, "{due}");
        assert_eq!(st.get("rateRetryReason").to_string_or_empty(), "atMention");
        // 45 秒窗口过后重试，这一次真的醒；醒来后记进 directWakeTimes。
        let fired = h.pump(now + 60_000.0);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(
            matches!(fired[0].decision, Decision::Wake { .. }),
            "{:?}",
            fired[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        assert_eq!(st.get("directWakeTimes").as_array().unwrap().len(), 1);
    }

    /// 10 分钟内第 4 次硬直呼不再自动醒；不排几分钟后的重试（补上来的是
    /// 过期的话）。@ 仍然能把消息留在未读，等窗口过去或下一条消息。
    /// 变异：把 `DIRECT_WAKES_PER_WINDOW` 改成 4，或删掉 `directCap` 段。
    #[test]
    fn a_fourth_hard_direct_wake_in_ten_minutes_stops() {
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "directWakeTimes",
            Val::Arr(vec![
                Val::Num(now - 10_000.0),
                Val::Num(now - 40_000.0),
                Val::Num(now - 70_000.0),
            ]),
        );
        h.conversations.insert("group:42".into(), conv);
        let mut at = msg(Kind::Group, 10002, "甲", "在吗");
        at.quote_target_is_self = true;
        let scheduled = h.handle_message(&at, &mut store, now);
        assert!(
            matches!(scheduled.decision, Decision::Wake { ref reason } if reason == "atMention"),
            "{:?}",
            scheduled.decision
        );
        let blocked = h.pump(now + 10_000.0);
        assert_eq!(blocked.len(), 1, "{blocked:?}");
        assert!(
            matches!(
                blocked[0].decision,
                Decision::Blocked {
                    gate: "directCap",
                    ..
                }
            ),
            "{:?}",
            blocked[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        // 最近一轮在 70 秒前，离窗口结束还有 ~8.8 分钟：不排重试。
        let retry_due = st.get("rateRetryDueAt").to_number();
        assert!(!retry_due.is_finite() || retry_due == 0.0, "{retry_due}");
        assert!(st.get("rateRetryReason").to_string_or_empty().is_empty());
        assert!(h.pump(now + 200_000.0).is_empty());
    }

    #[test]
    fn pending_question_consumes_the_next_message_as_answer() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("pendingAsk", pending_ask(false, now));
        h.conversations.insert("group:42".into(), conv);

        let report = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "火锅"),
            &mut store,
            now + 1_000.0,
        );
        assert_eq!(report.decision, Decision::Ingest);
        let ask = h.conversations["group:42"].get("pendingAsk");
        assert_eq!(ask.get("answer").to_string_or_empty(), "火锅");
        assert_eq!(ask.get("answeredBy").to_string_or_empty(), "乙");
        assert!(ask.get("answeredAt").to_number() > 0.0);
    }

    #[test]
    fn owner_only_question_does_not_consume_a_group_member_message() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("pendingAsk", pending_ask(true, now));
        h.conversations.insert("group:42".into(), conv);

        // 群友不消费：消息继续走正常处理。
        let _ = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "火锅"),
            &mut store,
            now + 1_000.0,
        );
        assert!(
            h.conversations["group:42"]
                .get("pendingAsk")
                .get("answeredAt")
                .to_number()
                == 0.0
        );
        // 主人可以回答。
        let report = h.handle_message(
            &msg(Kind::Group, 10001, "甲", "烧烤"),
            &mut store,
            now + 2_000.0,
        );
        assert_eq!(report.decision, Decision::Ingest);
        assert_eq!(
            h.conversations["group:42"]
                .get("pendingAsk")
                .get("answer")
                .to_string_or_empty(),
            "烧烤"
        );
    }

    #[test]
    fn spam_command_shape_matches_surfcore() {
        for text in ["#sl", "＃sl", "#sl 你好", "#SL，再来一次", "#a_b 123"] {
            assert!(is_spam_command(text), "{text}");
        }
        for text in [
            "#B站#",
            "#",
            "#a".repeat(0).as_str(),
            "sl",
            "#这是一个中文标签",
        ] {
            assert!(!is_spam_command(text), "{text}");
        }
        assert!(
            !is_spam_command("#abcdefghijklmnopqrstuvwxyz"),
            "命令词超过 24"
        );
    }

    #[test]
    fn spam_commands_do_not_wake_non_owner() {
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut h = host(vec![0.9, 0.9, 0.9, 0.9]);

        let spam = h.handle_message(&msg(Kind::Group, 10002, "乙", "#sl"), &mut store, now);
        assert_eq!(
            spam.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
        let longer = h.handle_message(&msg(Kind::Group, 10002, "乙", "#sl 来点"), &mut store, now);
        assert_eq!(
            longer.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
        // 普通话题标签不是指令。
        let topic = h.handle_message(&msg(Kind::Group, 10002, "乙", "#B站#"), &mut store, now);
        assert_ne!(
            topic.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
        // 主人发的照常处理。
        let owner = h.handle_message(&msg(Kind::Group, 10001, "甲", "#sl"), &mut store, now);
        assert_ne!(
            owner.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
        // 引用她时照常处理。
        let mut quoted = msg(Kind::Group, 10002, "乙", "#sl");
        quoted.quote_target_is_self = true;
        let quoted = h.handle_message(&quoted, &mut store, now);
        assert_ne!(
            quoted.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
        // 配置关掉后不拦。
        h.cfg.ignore_spam_commands = false;
        let off = h.handle_message(&msg(Kind::Group, 10002, "乙", "#sl"), &mut store, now);
        assert_ne!(
            off.decision,
            Decision::Drop {
                reason: "commandSpam"
            }
        );
    }

    #[test]
    fn large_group_direct_address_wakes_without_at_or_name() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "你能不能上这个控制台"),
            &mut store,
            now,
        );
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "directAddress"),
            "{:?}",
            report.decision
        );
    }

    /// 大群里两个人互相对话时，「你 + 名词」的提问不是叫她。
    /// 2026-11-12 09:01 群 751966140：大肥鱼喵问别人「你锅够大吗」，
    /// 旧判据把它当直呼，她插了一句「鲸鱼做剁椒鱼头…」。
    /// 变异：把 `DIRECT_YOU_RE` 换回旧版宽判据，这条立刻变成 Wake。
    #[test]
    fn large_group_ignores_a_you_question_aimed_at_someone_else() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "你锅够大吗"),
            &mut store,
            now,
        );
        assert!(
            !matches!(&report.decision, Decision::Wake { .. }),
            "{:?}",
            report.decision
        );
    }

    /// @ 是 OneBot 的 at 段，常常不出现在 plain 文本里。只看 plain 的
    /// `directed` 会让鱼群冷却把“@她”也拦掉；补上 at 段后必须放行。
    /// 变异：删掉 `at_self ||`，这条立刻变成 Blocked fishGuard。
    #[test]
    fn an_at_segment_bypasses_the_fish_guard() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "fishGuard",
            Val::obj()
                .with("until", now + 600_000.0)
                .with("at", now - 1_000.0)
                .with("reason", "fish-ratio"),
        );
        h.conversations.insert("group:42".into(), conv);
        let mut message = msg(Kind::Group, 10002, "乙", "看看这个");
        message.segments = Val::Arr(vec![
            Val::obj()
                .with("type", "at")
                .with("data", Val::obj().with("qq", "90000")),
        ]);
        let report = h.handle_message(&message, &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "atMention"),
            "{:?}",
            report.decision
        );
    }

    #[test]
    fn an_exempt_fish_named_sender_can_still_wake_by_direct_address() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        h.cfg.fish.exempt_ids = vec!["10002".into()];
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(
            &msg(Kind::Group, 10002, "咸鱼", "你能不能上这个控制台"),
            &mut store,
            now,
        );
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "directAddress"),
            "{:?}",
            report.decision
        );
    }

    /// 冷群第一句「有什么用」不醒。线程里已经有人说过话之后，没被点名的下一句
    /// 可以走 probability；刚插过话的冷却窗口内必须继续 Ingest。
    /// 变异：去掉 `group_is_warm` 的冷判断，第一句就会 Wake。
    #[test]
    fn a_cold_opener_stays_quiet_and_a_live_thread_may_chime() {
        let mut h = host(vec![0.0, 0.0]);
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let cold = h.handle_message(&msg(Kind::Group, 10002, "乙", "有什么用"), &mut store, now);
        assert_eq!(cold.decision, Decision::Ingest);
        assert!(
            !h.conversations
                .get("group:42")
                .unwrap()
                .get("bootstrapSent")
                .is_true()
        );
        let chimed = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "接着聊"),
            &mut store,
            now + 1_000.0,
        );
        assert!(
            matches!(&chimed.decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            chimed.decision
        );
        assert!(
            !h.conversations
                .get("group:42")
                .unwrap()
                .get("bootstrapSent")
                .is_true()
        );
        let spam = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "还在聊"),
            &mut store,
            now + 2_000.0,
        );
        assert_eq!(spam.decision, Decision::Ingest);
    }

    /// 小时上限用完之后，即便冷却已过、骰子也会中，也不能再插话。
    /// 变异：把 `INTERJECT_PER_HOUR` 改回 4，或去掉 `interject_blocked` 的
    /// 计数，这条会 Wake probability。
    ///
    /// 夹具故意写死「1 条」而不是用 `INTERJECT_PER_HOUR` 造：拿常量当夹具，
    /// 常量一改夹具跟着改，这条用例就永远绿了（2026-11-13 变异验证抓到过）。
    #[test]
    fn hourly_interject_cap_blocks_another_chime() {
        let mut h = host(vec![0.0]);
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "interjectTimes",
            Val::Arr(vec![Val::Num(now - 50.0 * 60.0 * 1000.0)]),
        );
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert_eq!(report.decision, Decision::Ingest);

        let mut h = host(vec![0.0]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "interjectTimes",
            Val::Arr(vec![
                Val::Num(now - 40.0 * 60.0 * 1000.0),
                Val::Num(now - 35.0 * 60.0 * 1000.0),
            ]),
        );
        h.conversations.insert("group:42".into(), conv);
        let capped = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert_eq!(capped.decision, Decision::Ingest);
    }

    /// 大群热线程走同一条 probability。5% 高于 2% 的低频，不醒；0 才醒。
    /// 变异：拿掉 `min(LARGE_GROUP_SOFT_PROBABILITY)`，0.05 那句就会醒。
    #[test]
    fn a_live_large_group_chimes_only_at_the_low_rate() {
        let now = 1_793_000_000_000.0;
        let run = |roll: f64| {
            let mut h = host(vec![roll]);
            h.cfg.member_count = 200.0;
            h.cfg.token_guard.enabled = false;
            let mut conv = social::new_conversation(&h.pack);
            conv.set(
                "recentMessages",
                Val::Arr(vec![
                    Val::obj()
                        .with("time", now - 5_000.0)
                        .with("plain", "刚才那句")
                        .with("isSelf", false),
                ]),
            );
            h.conversations.insert("group:42".into(), conv);
            let mut store = InMemoryMemoryCardStore::new();
            h.handle_message(&msg(Kind::Group, 10002, "乙", "接着聊"), &mut store, now)
                .decision
        };
        assert_eq!(run(0.05), Decision::Ingest);
        assert!(matches!(run(0.0), Decision::Wake { reason } if reason == "probability"));
    }

    #[test]
    fn large_group_keeps_a_low_frequency_soft_wake() {
        let mut h = host(vec![0.0, 0.0]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            report.decision
        );
        // 大群 30 分钟冷却内不再给第二次：变异掉 `interject_blocked` 的间隔，
        // 下一句会再次 Wake probability，这条测试立刻红。
        h.conversations
            .get_mut("group:42")
            .unwrap()
            .set("lastSoftWakeAt", Val::Num(now));
        let again = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "再聊一句"),
            &mut store,
            now + 60_000.0,
        );
        assert_eq!(again.decision, Decision::Ingest);
    }

    #[test]
    fn a_cold_large_group_line_stays_ingest() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "今天天气不错"),
            &mut store,
            now,
        );
        assert_eq!(report.decision, Decision::Ingest);
    }

    /// 线上 01:40:20 的假直呼：长句里出现“说话那一节”，旧 `NUDGE_RE` 把它
    /// 当成了叫她。窄化后必须是 Ingest；变异回 `addressed` 即红。
    #[test]
    fn a_long_line_with_the_word_speaking_is_not_a_direct_address() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let report = h.handle_message(
            &msg(
                Kind::Group,
                3384143494,
                "大肥鱼",
                "那就这么定 等这轮聊完 我把那几条落到卡里说话那一节 改之前先给你看现在不动手",
            ),
            &mut store,
            now,
        );
        assert_eq!(report.decision, Decision::Ingest);
    }

    /// 这条消息在 @ 别人：正文里的「你」是对那个人的，不能当直呼。
    /// 变异：去掉 `!at_other`，这条会 Wake directAddress。
    #[test]
    fn a_message_atting_someone_else_is_not_a_direct_address() {
        let mut h = host(vec![0.99]);
        h.cfg.member_count = 200.0;
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        h.conversations.insert("group:42".into(), conv);
        let mut message = msg(Kind::Group, 10002, "乙", "这些话你同不同意？说真心话");
        message.segments = Val::Arr(vec![
            Val::obj()
                .with("type", "at")
                .with("data", Val::obj().with("qq", "12345")),
        ]);
        let report = h.handle_message(&message, &mut store, now);
        assert_eq!(report.decision, Decision::Ingest);
    }

    fn capped_group(h: &mut Host, now: f64) {
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "wakeTimes",
            Val::Arr(
                (0..20)
                    .map(|i| Val::Num(now - i as f64 * 1_000.0))
                    .collect(),
            ),
        );
        h.conversations.insert("group:42".into(), conv);
    }

    /// 日额度拦下的软唤醒不能再排 10 分钟重试：2026-11-09 线上它把 18:26
    /// 的概率唤醒留到 20:17，等主人一说话就借直呼豁免醒在别人的对话里。
    /// 变异：去掉 `budget.reason != Some("day")`，`rateRetryDueAt` 又被写上，
    /// 第三条断言立刻红。
    #[test]
    fn a_day_capped_soft_wake_is_dropped_instead_of_retried() {
        let mut h = host(vec![0.0, 0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        capped_group(&mut h, now);

        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "随便聊聊"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            report.decision
        );
        let first = h.pump(now + 10_000.0);
        assert_eq!(first.len(), 1);
        assert!(
            matches!(
                &first[0].decision,
                Decision::Blocked {
                    gate: "tokenGuard",
                    ..
                }
            ),
            "{:?}",
            first[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        assert_eq!(
            st.get("rateRetryDueAt").to_number().max(0.0),
            0.0,
            "日额度拦截后不应留下重试"
        );
        assert!(st.get("rateRetryReason").to_string_or_empty().is_empty());
        assert!(h.pump(now + 3_600_000.0).is_empty());
    }

    /// 主人只是在群里说话，不等于在叫她：不能拿「主人在场」放开 20 次/天。
    /// 变异：`direct_day_wake` 退回 `direct_wake`（把 `fish_owner` 算进来），
    /// 这条会 Wake 而不是 Blocked。
    #[test]
    fn owner_presence_does_not_bypass_the_day_cap() {
        let mut h = host(vec![0.0]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        capped_group(&mut h, now);

        let report = h.handle_message(&msg(Kind::Group, 10001, "甲", "这个好喝"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            report.decision
        );
        let first = h.pump(now + 10_000.0);
        assert_eq!(first.len(), 1);
        assert!(
            matches!(&first[0].decision, Decision::Blocked { gate: "tokenGuard", detail } if detail.contains("20")),
            "{:?}",
            first[0].decision
        );
    }

    /// 私聊本身就是对她说的：日额度不能把私聊挡掉（以前是靠 fish_owner
    /// 顺带绕过的，拆开以后要显式保留）。变异：把 "private" 从列表里去掉，
    /// 这条会 Blocked。
    #[test]
    fn a_private_message_still_bypasses_the_day_cap() {
        let mut h = host(vec![]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set(
            "wakeTimes",
            Val::Arr(
                (0..10)
                    .map(|i| Val::Num(now - i as f64 * 1_000.0))
                    .collect(),
            ),
        );
        h.conversations.insert("private:10001".into(), conv);

        let report = h.handle_message(&msg(Kind::Private, 10001, "甲", "在吗"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "private"),
            "{:?}",
            report.decision
        );
        let first = h.pump(now + 10_000.0);
        assert_eq!(first.len(), 1);
        assert!(
            matches!(&first[0].decision, Decision::Wake { reason } if reason == "private"),
            "{:?}",
            first[0].decision
        );
    }

    /// 主人确实在叫她（「你觉得呢」）时，日额度仍然放行。
    /// 变异：去掉 `direct_day_wake` 里对主人未读的直呼判断，这条会 Blocked。
    #[test]
    fn an_owner_addressing_her_still_bypasses_the_day_cap() {
        let mut h = host(vec![0.0]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        capped_group(&mut h, now);
        h.conversations.get_mut("group:42").unwrap().set(
            "unread",
            Val::Arr(vec![
                Val::obj()
                    .with("plain", "你觉得呢")
                    .with("sender", "甲")
                    .with("userId", "10001")
                    .with("isOwner", true)
                    .with("isSelf", false),
            ]),
        );

        let report = h.handle_message(&msg(Kind::Group, 10002, "乙", "哈哈"), &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            report.decision
        );
        let first = h.pump(now + 10_000.0);
        assert_eq!(first.len(), 1);
        assert!(
            matches!(&first[0].decision, Decision::Wake { reason } if reason == "probability"),
            "{:?}",
            first[0].decision
        );
    }

    /// 一次成功唤醒要把挂着的重试清掉：否则 18:33 的一次真实提问也拦不住
    /// 18:26 留下的僵尸。变异：删掉成功块里的 `rateRetryDueAt` 清零，
    /// 第一条断言红。
    #[test]
    fn a_successful_wake_cancels_a_pending_retry() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let mut conv = social::new_conversation(&h.pack);
        conv.set("bootstrapSent", Val::Bool(true));
        conv.set("rateRetryReason", Val::str("probability"));
        conv.set("rateRetryDueAt", Val::Num(now + 600_000.0));
        h.conversations.insert("group:42".into(), conv);

        let mut at = msg(Kind::Group, 10002, "乙", "在吗");
        at.quote_target_is_self = true;
        let report = h.handle_message(&at, &mut store, now);
        assert!(
            matches!(&report.decision, Decision::Wake { reason } if reason == "atMention"),
            "{:?}",
            report.decision
        );
        let first = h.pump(now + 1_000.0);
        assert_eq!(first.len(), 1);
        assert!(
            matches!(&first[0].decision, Decision::Wake { reason } if reason == "atMention"),
            "{:?}",
            first[0].decision
        );
        let st = h.conversations.get("group:42").unwrap();
        assert_eq!(st.get("rateRetryDueAt").to_number(), 0.0);
        assert!(st.get("rateRetryReason").to_string_or_empty().is_empty());
        assert!(h.pump(now + 700_000.0).is_empty());
    }

    #[test]
    fn bootstrap_then_batch_builds_prompt_and_persists_unread() {
        let mut h = host(vec![0.9, 0.9, 0.9]);
        h.memory_prompts
            .insert("group:42".into(), "【记忆卡 · 测试】甲喝过水".into());
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let cold = h.handle_message(&msg(Kind::Group, 10002, "乙", "有什么用"), &mut store, now);
        assert_eq!(cold.decision, Decision::Ingest);
        assert!(
            !h.conversations
                .get("group:42")
                .unwrap()
                .get("bootstrapSent")
                .is_true()
        );
        let first = h.handle_message(
            &msg(Kind::Group, 10002, "乙", "芸汐在吗"),
            &mut store,
            now + 1_000.0,
        );
        assert!(matches!(first.decision, Decision::Wake { ref reason } if reason == "bootstrap"));
        assert!(first.prompt.is_none());
        assert!(first.batch_wait_ms.unwrap() >= 1000.0);
        assert!(h.pump(now + 1_000.0).is_empty(), "window still open");
        let fired = h.pump(now + 9_000.0);
        assert_eq!(fired.len(), 1);
        let prompt = fired[0].prompt.clone().unwrap();
        assert!(prompt.contains("【引导唤醒】"), "{prompt}");
        assert!(prompt.contains("【记忆卡 · 测试】"));
        assert!(prompt.contains("【会话令牌】"));
        let saved = social::export_conversation(h.conversations.get("group:42").unwrap());
        assert!(saved.get("bootstrapSent").is_true());
        assert_eq!(saved.get("recentMessages").as_array().unwrap().len(), 2);
        assert!(!saved.get("agentToken").to_string_or_empty().is_empty());
        // Inbox recorded the group line (noteworthy? "今天好热" may not be). Direct? no.
        // Owner line is always recorded.
        let owner = h.handle_message(
            &msg(Kind::Group, 10001, "甲", "记得喝水"),
            &mut store,
            now + 9000.0,
        );
        assert!(matches!(
            owner.decision,
            Decision::Wake { .. } | Decision::Ingest | Decision::Blocked { .. }
        ));
        assert!(
            store
                .read(crate::store::memory::FILE_INBOX)
                .unwrap_or_default()
                .contains("记得喝水")
        );
    }

    #[test]
    fn reply_check_drops_when_the_group_moves_on_and_fires_when_it_stays_quiet() {
        let mut quiet = host(vec![]);
        quiet.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let _ = quiet.handle_message(&msg(Kind::Group, 10002, "乙", "芸汐在吗"), &mut store, now);
        let _ = quiet.pump(now + 8_000.0);
        quiet
            .conversations
            .get_mut("group:42")
            .unwrap()
            .set("wakeTimes", Val::Arr(vec![]));
        quiet.arm_reply_check("group:42", now + 8_000.0);
        let fired = quiet.pump(now + 8_000.0 + crate::constants::AUTO_REPLY_CHECK_MS);
        assert!(
            fired.iter().any(|report| matches!(
                &report.decision,
                Decision::Wake { reason } if reason == "replyCheck"
            )),
            "{fired:?}"
        );

        let mut moved = host(vec![0.9; 8]);
        moved.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let _ = moved.handle_message(&msg(Kind::Group, 10002, "乙", "芸汐在吗"), &mut store, now);
        let _ = moved.pump(now + 8_000.0);
        moved.arm_reply_check("group:42", now + 8_000.0);
        for step in 1..=3 {
            let report = moved.handle_message(
                &msg(Kind::Group, 10003, "丙", "体测不及格"),
                &mut store,
                now + 8_000.0 + step as f64 * 1_000.0,
            );
            assert_eq!(report.decision, Decision::Ingest);
        }
        assert_eq!(
            moved
                .conversations
                .get("group:42")
                .unwrap()
                .get("replyCheckDueAt")
                .to_number(),
            0.0
        );
        let late = moved.pump(now + 8_000.0 + crate::constants::AUTO_REPLY_CHECK_MS);
        assert!(
            late.iter().all(|report| !matches!(
                &report.decision,
                Decision::Wake { reason } if reason == "replyCheck"
            )),
            "{late:?}"
        );
    }

    #[test]
    fn finite_sleep_wakes_when_the_timer_is_due() {
        let mut h = host(vec![]);
        h.cfg.token_guard.enabled = false;
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let _ = h.handle_message(&msg(Kind::Group, 10002, "乙", "芸汐在吗"), &mut store, now);
        let _ = h.pump(now + 8_000.0);
        let st = h.conversations.get_mut("group:42").unwrap();
        st.set("wakeTimes", Val::Arr(vec![]));
        let mut wake = st.get("wakeConfig").clone();
        wake.set("mode", Val::str("diving"));
        wake.set("infinite", Val::Bool(false));
        wake.set("sleepUntil", Val::str(crate::memory_card::iso(now)));
        st.set("wakeConfig", wake);
        let fired = h.pump(now + 9_000.0);
        assert!(
            fired.iter().any(|report| matches!(
                &report.decision,
                Decision::Wake { reason } if reason == "timeout"
            )),
            "{fired:?}"
        );
    }

    #[test]
    fn blocked_sender_writes_nothing() {
        let mut h = host(vec![]);
        let mut store = InMemoryMemoryCardStore::new();
        let mut m = msg(Kind::Group, 10002, "乙", "你好");
        m.sender_blocked = true;
        let d = h.handle_message(&m, &mut store, 10.0);
        assert_eq!(
            d.decision,
            Decision::Drop {
                reason: "senderBlocked"
            }
        );
        assert!(h.conversations.is_empty());
        assert!(store.read(crate::store::memory::FILE_INBOX).is_none());
    }

    #[test]
    fn image_only_private_message_wakes_and_enters_the_inbox() {
        let mut h = host(vec![0.9]);
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let blank = h.handle_message(&msg(Kind::Private, 10001, "甲", "   "), &mut store, now);
        assert_eq!(
            blank.decision,
            Decision::Drop { reason: "empty" },
            "whitespace is still empty"
        );
        assert!(store.read(crate::store::memory::FILE_INBOX).is_none());
        assert!(h.conversations.is_empty());

        let mut picture = msg(Kind::Private, 10001, "甲", "");
        picture.message_id = 42;
        picture.segments = Val::Arr(vec![
            Val::obj()
                .with("type", "image")
                .with("data", Val::obj().with("file", "pic-1").with("url", "")),
        ]);
        let woke = h.handle_message(&picture, &mut store, now + 1_000.0);
        match &woke.decision {
            Decision::Wake { reason } => assert_eq!(reason, "bootstrap"),
            other => panic!("image-only private should wake, got {other:?}"),
        }
        let inbox = store
            .read(crate::store::memory::FILE_INBOX)
            .unwrap_or_default();
        assert!(
            inbox.contains("[图片]"),
            "image-only private should be ingested into the inbox: {inbox}"
        );
        let unread = h
            .conversations
            .get("private:10001")
            .unwrap()
            .get("unread")
            .as_array()
            .unwrap();
        let last = unread.last().unwrap();
        assert_eq!(last.get("text").as_str(), Some("[图片]"));
        assert_eq!(last.get("messageId").as_str(), Some("42"));
        assert_eq!(
            last.get("media").as_array().unwrap()[0]
                .get("file")
                .as_str(),
            Some("pic-1")
        );

        let _ = h.pump(now + 10_000.0);
        let mut again = msg(Kind::Private, 10001, "甲", "");
        again.message_id = 43;
        again.segments = picture.segments.clone();
        let later = h.handle_message(&again, &mut store, now + 20_000.0);
        match &later.decision {
            Decision::Wake { reason } => assert_eq!(reason, "private"),
            other => panic!("a later image-only private should wake, got {other:?}"),
        }
    }
}
