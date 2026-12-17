// SPDX-License-Identifier: GPL-3.0-only
//! WP-B QQ 事件流与互动节奏只读采集器。
//!
//! 设计红线（见 `docs/yunxi-autonomous-agent-architecture-v2.1-scope.md` §3 WP-B）：
//! - **默认关闭**，开启需显式逐空间许可；
//! - **绝不存储消息正文与原始用户 QQ 号**，只记录冻结的 32 维结构特征、32 位有效掩码与脱敏随机 `event_id`；
//! - **绝不消耗业务随机数**，拥有独立 PRNG 与有界环形队列，不改变任何防抖、抽签或唤醒判定；
//! - 挂在网关 `surf_entry.rs`（`session_slot()` 锁外），锁内增量远低于 0.5 ms。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::Timelike;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use surf::rng::{Rng, SplitMix64};
use surf::runtime::{InboundMessage, Kind};
use yunxi_contracts::identity::{PrincipalRole, SpaceKind};

use crate::yunxi::gateway_identity::{map_qq_principal, map_qq_space};

pub const FEATURE_DIM: usize = 32;
pub const DEFAULT_CAPACITY: usize = 4096;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// 显式逐空间采集许可。默认全关。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CadenceConsent {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_spaces: HashSet<String>,
}

/// 一条脱敏结构样本：32 维特征 + 32 位有效位，不含正文与原始用户 ID。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CadenceSample {
    pub event_id: u64,
    pub space_tag: u64,
    pub is_group: bool,
    pub occurred_at_ms: i64,
    pub features: [f32; FEATURE_DIM],
    pub valid_mask: u32,
}

/// 采集健康与节奏分布报告（WP-B 只输出报告，不做模型训练）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CadenceReport {
    pub recorded: u64,
    pub dropped: u64,
    pub buffered: usize,
    pub drop_rate: f64,
    pub feature_valid_counts: [u64; FEATURE_DIM],
    pub inter_arrival_p50_ms: Option<f64>,
    pub inter_arrival_p95_ms: Option<f64>,
    pub short_burst_ratio: f64,
}

#[derive(Default)]
struct SpaceWindow {
    last_ts_ms: Option<f64>,
    last_speaker_tag: Option<u64>,
    recent_5s: VecDeque<f64>,
    recent_60s: VecDeque<f64>,
    recent_300s: VecDeque<f64>,
    same_speaker_streak: u32,
}

pub(crate) struct CadenceRecorder {
    consent: CadenceConsent,
    capacity: usize,
    salt: u64,
    rng: SplitMix64,
    samples: VecDeque<CadenceSample>,
    spaces: HashMap<u64, SpaceWindow>,
    recorded: u64,
    dropped: u64,
    feature_valid_counts: [u64; FEATURE_DIM],
}

impl CadenceRecorder {
    pub(crate) fn new(consent: CadenceConsent, capacity: usize, seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed ^ 0x517c_c1b7_2722_0a95);
        let salt = (rng.random() * (u64::MAX as f64)) as u64 ^ seed.rotate_left(17);
        Self {
            consent,
            capacity: capacity.max(1),
            salt,
            rng,
            samples: VecDeque::new(),
            spaces: HashMap::new(),
            recorded: 0,
            dropped: 0,
            feature_valid_counts: [0; FEATURE_DIM],
        }
    }

    pub(crate) fn set_consent(&mut self, consent: CadenceConsent) {
        self.consent = consent;
    }

    fn hash_tag(&self, value: &str) -> u64 {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.to_le_bytes());
        hasher.update(value.as_bytes());
        let digest = hasher.finalize();
        u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8]))
    }

    fn next_event_id(&mut self) -> u64 {
        // 独立 PRNG 产出不透明随机 event_id，绝不碰业务随机数。
        let hi = (self.rng.random() * (u32::MAX as f64)) as u64;
        let lo = (self.rng.random() * (u32::MAX as f64)) as u64;
        (hi << 32) | lo
    }

    /// 采集单条脱敏事件。未许可时立即返回 `None`。
    pub(crate) fn observe(
        &mut self,
        msg: &InboundMessage,
        owner_qq: Option<&str>,
        member_count: Option<f64>,
        now_ms: f64,
    ) -> Option<CadenceSample> {
        let key = msg.key();
        if !self.consent.enabled || !self.consent.allowed_spaces.contains(&key) {
            return None;
        }
        let mc_u32 = member_count
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.round() as u32);
        let (space, _conv) = map_qq_space(&key, mc_u32, 1)?;
        let principal = map_qq_principal(
            &msg.user_id.to_string(),
            "",
            owner_qq.unwrap_or(""),
            &[],
            &msg.self_id.to_string(),
            true,
        );

        let space_tag = self.hash_tag(&space.id.0);
        let speaker_tag = self.hash_tag(&principal.id.0);
        let event_id = self.next_event_id();

        let win = self.spaces.entry(space_tag).or_default();
        let gap_ms = win.last_ts_ms.map(|prev| (now_ms - prev).max(0.0));
        let same_speaker = win.last_speaker_tag == Some(speaker_tag);
        if same_speaker && gap_ms.is_some_and(|g| g <= 30_000.0) {
            win.same_speaker_streak = win.same_speaker_streak.saturating_add(1);
        } else {
            win.same_speaker_streak = 1;
        }
        prune_window(&mut win.recent_5s, now_ms, 5_000.0);
        prune_window(&mut win.recent_60s, now_ms, 60_000.0);
        prune_window(&mut win.recent_300s, now_ms, 300_000.0);
        let c5 = win.recent_5s.len() as f32;
        let c60 = win.recent_60s.len() as f32;
        let c300 = win.recent_300s.len() as f32;
        win.recent_5s.push_back(now_ms);
        win.recent_60s.push_back(now_ms);
        win.recent_300s.push_back(now_ms);
        win.last_ts_ms = Some(now_ms);
        win.last_speaker_tag = Some(speaker_tag);
        let streak = win.same_speaker_streak as f32;

        let mut features = [0.0f32; FEATURE_DIM];
        let mut mask: u32 = 0;
        let mut set = |idx: usize, val: f32| {
            if idx < FEATURE_DIM && val.is_finite() {
                features[idx] = val;
                mask |= 1u32 << idx;
            }
        };

        // 0..3: 空间与角色结构特征（无原始 ID）
        set(0, f32::from(space.kind == SpaceKind::Group));
        set(1, f32::from(principal.role == PrincipalRole::Owner));
        set(2, f32::from(principal.role == PrincipalRole::SelfActor));
        if let Some(mc) = space.member_count {
            set(3, (mc as f32).ln_1p());
        }

        // 4..9: 到达间隔与窗口密度
        if let Some(g) = gap_ms {
            set(4, (g as f32 / 1000.0).ln_1p());
            set(5, f32::from(g <= 2_000.0));
            set(6, f32::from(g <= 5_000.0));
        }
        set(7, c5);
        set(8, c60);
        set(9, c300);

        // 10..12: 发言者连续性
        set(10, f32::from(same_speaker));
        set(11, streak.min(20.0));
        set(12, f32::from(streak >= 2.0));

        // 13..23: 纯结构文本特征（不存任何字符）
        let trimmed = msg.plain.trim();
        let chars = trimmed.chars().count();
        let bytes = trimmed.len();
        let digits = trimmed.chars().filter(char::is_ascii_digit).count();
        let latin = trimmed.chars().filter(char::is_ascii_alphabetic).count();
        let cjk = trimmed
            .chars()
            .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
            .count();
        let has_q = trimmed.contains('?') || trimmed.contains('？');
        let has_excl = trimmed.contains('!') || trimmed.contains('！');
        let has_ellipsis = trimmed.ends_with("...") || trimmed.ends_with('…');
        let ends_punct = trimmed
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '。' | '！' | '？' | '!' | '?' | '~' | '～'));
        let dangling = surf::v2_wait::looks_like_unfinished(trimmed);
        let has_url = trimmed.contains("http://") || trimmed.contains("https://");

        set(13, (chars as f32).ln_1p());
        set(14, (bytes as f32).ln_1p());
        set(15, f32::from(chars <= 6));
        set(16, f32::from(chars >= 30));
        if chars > 0 {
            set(17, cjk as f32 / chars as f32);
            set(18, latin as f32 / chars as f32);
            set(19, digits as f32 / chars as f32);
        }
        set(20, f32::from(has_q));
        set(21, f32::from(has_excl));
        set(22, f32::from(has_ellipsis || dangling));
        set(23, f32::from(ends_punct));

        // 24..28: 媒体、引用、直呼结构位
        let segs = msg.segments.as_array().unwrap_or(&[]);
        let has_image = segs
            .iter()
            .any(|s| matches!(s.get("type").as_str(), Some("image" | "mface")));
        let has_at = segs.iter().any(|s| s.get("type").as_str() == Some("at"));
        let has_reply = segs.iter().any(|s| s.get("type").as_str() == Some("reply"));
        set(24, f32::from(has_image));
        set(25, f32::from(has_at));
        set(26, f32::from(has_reply));
        set(27, f32::from(msg.quote_target_is_self));
        set(28, f32::from(has_url));

        // 29..31: 本地昼夜周期特征（Asia/Shanghai）
        if let Some(dt) = chrono::DateTime::from_timestamp_millis(now_ms as i64) {
            let local = dt.with_timezone(&chrono_tz::Asia::Shanghai);
            let mins = f64::from(local.hour() * 60 + local.minute());
            let angle = 2.0 * std::f64::consts::PI * (mins / 1440.0);
            set(29, angle.sin() as f32);
            set(30, angle.cos() as f32);
            let quiet = !((7.0 * 60.0)..(23.0 * 60.0 + 30.0)).contains(&mins);
            set(31, f32::from(quiet));
        }

        let sample = CadenceSample {
            event_id,
            space_tag,
            is_group: msg.kind == Kind::Group,
            occurred_at_ms: now_ms as i64,
            features,
            valid_mask: mask,
        };

        self.recorded += 1;
        for (i, slot) in self.feature_valid_counts.iter_mut().enumerate() {
            if (mask & (1u32 << i)) != 0 {
                *slot += 1;
            }
        }
        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
            self.dropped += 1;
        }
        self.samples.push_back(sample.clone());
        Some(sample)
    }

    pub(crate) fn report(&self) -> CadenceReport {
        let mut gaps: Vec<f64> = self
            .samples
            .iter()
            .filter(|s| (s.valid_mask & (1 << 4)) != 0)
            .map(|s| (f64::from(s.features[4]).exp() - 1.0) * 1000.0)
            .collect();
        gaps.sort_by(f64::total_cmp);
        let p50 = percentile(&gaps, 0.50);
        let p95 = percentile(&gaps, 0.95);
        let bursts = self
            .samples
            .iter()
            .filter(|s| (s.valid_mask & (1 << 5)) != 0 && s.features[5] > 0.5)
            .count();
        let total_with_gap = gaps.len();
        let short_burst_ratio = if total_with_gap == 0 {
            0.0
        } else {
            bursts as f64 / total_with_gap as f64
        };
        let drop_rate = if self.recorded == 0 {
            0.0
        } else {
            self.dropped as f64 / self.recorded as f64
        };
        CadenceReport {
            recorded: self.recorded,
            dropped: self.dropped,
            buffered: self.samples.len(),
            drop_rate,
            feature_valid_counts: self.feature_valid_counts,
            inter_arrival_p50_ms: p50,
            inter_arrival_p95_ms: p95,
            short_burst_ratio,
        }
    }
}

fn prune_window(queue: &mut VecDeque<f64>, now_ms: f64, span_ms: f64) {
    while let Some(&front) = queue.front() {
        if now_ms - front > span_ms {
            queue.pop_front();
        } else {
            break;
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted.get(idx).copied()
}

fn global_recorder() -> &'static Mutex<CadenceRecorder> {
    static REC: OnceLock<Mutex<CadenceRecorder>> = OnceLock::new();
    REC.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        Mutex::new(CadenceRecorder::new(
            CadenceConsent::default(),
            DEFAULT_CAPACITY,
            seed,
        ))
    })
}

/// 网关只读旁路入口（`surf_entry.rs::ingest` 在 `session_slot()` 锁外调用）。
/// 默认关闭时仅一次原子读，零分配、零锁开销。
pub(crate) fn observe_inbound(
    msg: &InboundMessage,
    owner_qq: Option<&str>,
    member_count: Option<f64>,
    now_ms: f64,
) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let mut rec = global_recorder().lock().unwrap_or_else(|e| e.into_inner());
    let _ = rec.observe(msg, owner_qq, member_count, now_ms);
}

pub(crate) fn set_global_consent(consent: CadenceConsent) {
    ENABLED.store(consent.enabled, Ordering::Relaxed);
    let mut rec = global_recorder().lock().unwrap_or_else(|e| e.into_inner());
    rec.set_consent(consent);
}

pub(crate) fn global_report() -> CadenceReport {
    let rec = global_recorder().lock().unwrap_or_else(|e| e.into_inner());
    rec.report()
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf::js::Val;
    use surf::persona::RolePack;
    use surf::runtime::SurfRuntime;

    fn sample_group_msg(group: i64, user: i64, text: &str, id: i64) -> InboundMessage {
        InboundMessage {
            kind: Kind::Group,
            conversation_id: group,
            user_id: user,
            self_id: 99999,
            message_id: id,
            display_name: "群友甲".into(),
            plain: text.into(),
            segments: Val::Arr(Vec::new()),
            is_owner: false,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    /// 附件 9.3 节第一条反例：开启只读影子采集绝不能多消耗一次业务随机数，
    /// 且采集记录中不得包含任何原文或原始用户 QQ 号。
    #[test]
    fn shadow_recorder_never_consumes_business_rng_or_stores_plaintext() {
        let mut rt_off = SurfRuntime::new(&RolePack::yunxi(), Box::new(SplitMix64::new(20261218)));
        let mut rt_on = SurfRuntime::new(&RolePack::yunxi(), Box::new(SplitMix64::new(20261218)));

        let mut consent = CadenceConsent {
            enabled: true,
            allowed_spaces: HashSet::new(),
        };
        consent.allowed_spaces.insert("group:777888".into());
        let mut recorder = CadenceRecorder::new(consent, 128, 99);

        let secret_text = "这是一句绝密聊天原文_不可落盘";
        for i in 0..20 {
            let ts = 1_700_000_000_000.0 + (i as f64) * 1_500.0;
            let msg = sample_group_msg(777888, 88881234 + (i % 3), secret_text, i + 1);
            let d_off = rt_off.on_message(&msg, ts);
            let sample = recorder.observe(&msg, Some("10001"), Some(50.0), ts);
            let d_on = rt_on.on_message(&msg, ts);
            assert_eq!(d_off, d_on, "开启采集不得改变任何业务判定");

            let sample = sample.expect("已许可群应产出样本");
            let json = serde_json::to_string(&sample).unwrap();
            assert!(!json.contains(secret_text), "样本绝不能包含原文");
            assert!(!json.contains("88881234"), "样本绝不能包含原始用户 ID");
            assert!(!json.contains("777888"), "样本绝不能包含原始群号");
        }

        let report = recorder.report();
        assert_eq!(report.recorded, 20);
        assert_eq!(report.dropped, 0);
        assert!(report.inter_arrival_p50_ms.is_some());
        assert!(report.short_burst_ratio > 0.8);
    }

    #[test]
    fn default_off_and_bounded_ring_tracks_drops() {
        let mut off = CadenceRecorder::new(CadenceConsent::default(), 4, 7);
        let msg = sample_group_msg(123456, 55555, "hello?", 1);
        assert!(off.observe(&msg, None, None, 1_700_000_000_000.0).is_none());

        let mut consent = CadenceConsent {
            enabled: true,
            allowed_spaces: HashSet::from(["group:123456".into()]),
        };
        let mut bounded = CadenceRecorder::new(consent.clone(), 4, 7);
        for i in 0..10 {
            let _ = bounded.observe(
                &msg,
                None,
                Some(20.0),
                1_700_000_000_000.0 + i as f64 * 1000.0,
            );
        }
        let report = bounded.report();
        assert_eq!(report.recorded, 10);
        assert_eq!(report.buffered, 4);
        assert_eq!(report.dropped, 6);
        assert!((report.drop_rate - 0.6).abs() < 1e-9);

        // 未许可的另一个群仍被拒绝
        let other = sample_group_msg(999000, 55555, "other", 2);
        assert!(
            bounded
                .observe(&other, None, None, 1_700_000_020_000.0)
                .is_none()
        );

        // 全局开关同步测试
        consent.enabled = false;
        set_global_consent(consent);
        assert!(!ENABLED.load(Ordering::Relaxed));
    }

    #[test]
    fn sub_half_millisecond_overhead_budget() {
        let consent = CadenceConsent {
            enabled: true,
            allowed_spaces: HashSet::from(["group:424242".into()]),
        };
        let mut rec = CadenceRecorder::new(consent, DEFAULT_CAPACITY, 123);
        let msg = sample_group_msg(424242, 66666, "等一下我跟你说个事", 1);
        let mut samples_us = Vec::with_capacity(200);
        for i in 0..200 {
            let start = std::time::Instant::now();
            let _ = rec.observe(
                &msg,
                Some("10001"),
                Some(80.0),
                1_700_000_000_000.0 + i as f64 * 800.0,
            );
            samples_us.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        samples_us.sort_by(f64::total_cmp);
        let p99_ms = samples_us[(samples_us.len() * 99) / 100];
        assert!(p99_ms < 0.5, "采集单次开销 P99 超过 0.5 ms: {p99_ms:.4} ms");
    }
}
