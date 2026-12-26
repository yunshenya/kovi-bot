// SPDX-License-Identifier: GPL-3.0-only
//! 多人群聊「读空气」分析器（WP-J）：
//! 在 10–50 人高频并发群聊中，以微秒级纯 Rust 算法拆分并行话题线程，并识别：
//! 1. **双人互聊/互喷保护（`dyadic_crosstalk`）**：两个群友你一言我一语聊得起劲且没叫芸汐 → 不乱插嘴；
//! 2. **问题已被群友抢答（`latest_question_already_answered`）**：别人已经把问题答完了 → 绝不复读抢话；
//! 3. **刚说话被冷落（`self_recently_ignored`）**：自己插了一句但大家继续聊别的 → 自然降温闭嘴；
//! 4. **自然接话窗口（`open_invitation_for_self`）**：有人抛出她懂的梗或开放式问题且无人抢答 → 适合短句接茬。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

pub const ATMO_HEAD_IN: usize = 12;
pub const ATMO_HEAD_HIDDEN: usize = 16;
pub const ATMO_HEAD_OUT: usize = 3; // [filler_prob, substantive_answer_prob, question_prob]
pub const ATMO_HEAD_PARAM_COUNT: usize = (ATMO_HEAD_HIDDEN * ATMO_HEAD_IN + ATMO_HEAD_HIDDEN)
    + (ATMO_HEAD_OUT * ATMO_HEAD_HIDDEN + ATMO_HEAD_OUT); // 208 + 51 = 259

/// 259 参数纯 Rust 语言无关神经空气判别头（零硬编码中文水群/解答词表）。
/// 仅从任意语言消息的字符熵、重复率、符号密度、句长与标点结构输出 `[水群概率, 实质解答概率, 提问概率]`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuralAtmosphereHead {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AtmosphereNeuralScores {
    pub filler_prob: f64,
    pub answer_prob: f64,
    pub question_prob: f64,
}

impl NeuralAtmosphereHead {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4154_4d4f_4845_4144;
        let mut next_f64 = || -> f64 {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((s >> 11) as f64) / ((1u64 << 53) as f64)
        };
        let s1 = (2.0 / ATMO_HEAD_IN as f64).sqrt();
        let s2 = (2.0 / ATMO_HEAD_HIDDEN as f64).sqrt();
        Self {
            w1: (0..ATMO_HEAD_HIDDEN * ATMO_HEAD_IN)
                .map(|_| (next_f64() * 2.0 - 1.0) * s1)
                .collect(),
            b1: vec![0.0; ATMO_HEAD_HIDDEN],
            w2: (0..ATMO_HEAD_OUT * ATMO_HEAD_HIDDEN)
                .map(|_| (next_f64() * 2.0 - 1.0) * s2)
                .collect(),
            b2: vec![0.0; ATMO_HEAD_OUT],
        }
    }

    pub fn param_count(&self) -> usize {
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    /// 用纯结构统计样本（无任何业务关键词）预热神经空气判别头。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        // 用结构形态多样但跨语言一致的短序列做结构特征训练：
        // 重复低熵/超短符号串 -> filler；长句高熵多子句无问号 -> substantive answer；带问号 -> question
        let samples: &[(&str, [f64; 3])] = &[
            ("aaaaaaa", [1.0, 0.0, 0.0]),
            ("哈哈哈哈哈哈", [1.0, 0.0, 0.0]),
            ("66666", [1.0, 0.0, 0.0]),
            ("+1", [1.0, 0.0, 0.0]),
            ("ok", [1.0, 0.0, 0.0]),
            ("!!!", [1.0, 0.0, 0.0]),
            ("lol", [1.0, 0.0, 0.0]),
            ("确实+1", [1.0, 0.0, 0.0]),
            ("哈哈", [1.0, 0.0, 0.0]),
            ("嗯嗯", [1.0, 0.0, 0.0]),
            ("哦", [1.0, 0.0, 0.0]),
            ("草", [1.0, 0.0, 0.0]),
            // 非重复、无符号堆积的高信息短句（喜讯/状态表达）不属于低价值水群
            ("好耶！", [0.0, 0.0, 0.0]),
            ("太棒了！", [0.0, 0.0, 0.0]),
            ("yay!", [0.0, 0.0, 0.0]),
            ("awesome!", [0.0, 0.0, 0.0]),
            ("通关了", [0.0, 0.0, 0.0]),
            ("下班了", [0.0, 0.0, 0.0]),
            ("出货了", [0.0, 0.0, 0.0]),
            (
                "这个可以先检查配置文件里的端口映射，再重启服务看下日志输出。",
                [0.0, 1.0, 0.0],
            ),
            (
                "Check the port binding in nginx.conf and reload the daemon directly.",
                [0.0, 1.0, 0.0],
            ),
            (
                "直接把缓存目录清掉，大概能腾出三十个G的磁盘空间。",
                [0.0, 1.0, 0.0],
            ),
            (
                "把版本升到最新之后就能编译通过了，亲测有效。",
                [0.0, 1.0, 0.0],
            ),
            (
                "Try running cargo check with --all-targets, it fixes the mismatch.",
                [0.0, 1.0, 0.0],
            ),
            (
                "这个报错一般是因为依赖版本冲突，锁文件删掉重跑就行。",
                [0.0, 1.0, 0.0],
            ),
            (
                "直接跑 cargo check 或者清理 target 目录就行",
                [0.0, 1.0, 0.0],
            ),
            (
                "run git status and check port 8080 binding",
                [0.0, 1.0, 0.0],
            ),
            ("先看下配置文件里的超时参数改大一点", [0.0, 1.0, 0.0]),
            ("晚上去桂湖老巷子那家牛油锅底挺香的", [0.0, 1.0, 0.0]),
            ("这附近晚上去哪里吃饭比较合适？", [0.0, 0.0, 1.0]),
            (
                "How do I fix this compiler error on Linux?",
                [0.0, 0.0, 1.0],
            ),
            ("有人知道这个端口为什么连不上吗？", [0.0, 0.0, 1.0]),
            ("What time does the meeting start?", [0.0, 0.0, 1.0]),
        ];
        for _ in 0..220 {
            for (txt, tgt) in samples {
                let x = extract_text_structural_features(txt);
                let _ = net.train_step(&x, tgt, 0.25);
            }
        }
        net
    }

    #[allow(clippy::needless_range_loop)]
    fn forward_cache(
        &self,
        x: &[f64; ATMO_HEAD_IN],
    ) -> (
        [f64; ATMO_HEAD_HIDDEN],
        [f64; ATMO_HEAD_HIDDEN],
        [f64; ATMO_HEAD_OUT],
    ) {
        let mut pre1 = [0.0_f64; ATMO_HEAD_HIDDEN];
        let mut h1 = [0.0_f64; ATMO_HEAD_HIDDEN];
        for i in 0..ATMO_HEAD_HIDDEN {
            let mut sum = self.b1[i];
            let row = i * ATMO_HEAD_IN;
            for j in 0..ATMO_HEAD_IN {
                sum += self.w1[row + j] * x[j];
            }
            pre1[i] = sum;
            let s = 1.0 / (1.0 + (-sum).exp());
            h1[i] = sum * s;
        }
        let mut out = [0.0_f64; ATMO_HEAD_OUT];
        for i in 0..ATMO_HEAD_OUT {
            let mut sum = self.b2[i];
            let row = i * ATMO_HEAD_HIDDEN;
            for j in 0..ATMO_HEAD_HIDDEN {
                sum += self.w2[row + j] * h1[j];
            }
            out[i] = 1.0 / (1.0 + (-sum).exp());
        }
        (pre1, h1, out)
    }

    pub fn predict_text(&self, text: &str) -> AtmosphereNeuralScores {
        let x = extract_text_structural_features(text);
        let (_, _, out) = self.forward_cache(&x);
        AtmosphereNeuralScores {
            filler_prob: out[0],
            answer_prob: out[1],
            question_prob: out[2],
        }
    }

    #[allow(clippy::needless_range_loop)]
    pub fn train_step(
        &mut self,
        x: &[f64; ATMO_HEAD_IN],
        target: &[f64; ATMO_HEAD_OUT],
        lr: f64,
    ) -> f64 {
        let (pre1, h1, out) = self.forward_cache(x);
        let mut loss = 0.0;
        let mut dpre2 = [0.0_f64; ATMO_HEAD_OUT];
        for i in 0..ATMO_HEAD_OUT {
            let p = out[i].clamp(1e-7, 1.0 - 1e-7);
            loss += -(target[i] * p.ln() + (1.0 - target[i]) * (1.0 - p).ln());
            dpre2[i] = out[i] - target[i];
        }
        let mut dh1 = [0.0_f64; ATMO_HEAD_HIDDEN];
        for i in 0..ATMO_HEAD_OUT {
            let row = i * ATMO_HEAD_HIDDEN;
            for j in 0..ATMO_HEAD_HIDDEN {
                dh1[j] += dpre2[i] * self.w2[row + j];
                self.w2[row + j] -= lr * (dpre2[i] * h1[j]).clamp(-3.0, 3.0);
            }
            self.b2[i] -= lr * dpre2[i].clamp(-3.0, 3.0);
        }
        for i in 0..ATMO_HEAD_HIDDEN {
            let s = 1.0 / (1.0 + (-pre1[i]).exp());
            let dpre1 = dh1[i] * s * (1.0 + pre1[i] * (1.0 - s));
            let row = i * ATMO_HEAD_IN;
            for j in 0..ATMO_HEAD_IN {
                self.w1[row + j] -= lr * (dpre1 * x[j]).clamp(-3.0, 3.0);
            }
            self.b1[i] -= lr * dpre1.clamp(-3.0, 3.0);
        }
        loss / (ATMO_HEAD_OUT as f64)
    }
}

pub fn shared_atmosphere_head() -> &'static NeuralAtmosphereHead {
    static HEAD: OnceLock<NeuralAtmosphereHead> = OnceLock::new();
    HEAD.get_or_init(|| NeuralAtmosphereHead::bootstrapped(2026_1220))
}

/// 提取语言无关的 12 维信息论/结构特征（零词表依赖，中/英/日/数字/符号通用）。
pub fn extract_text_structural_features(text: &str) -> [f64; ATMO_HEAD_IN] {
    let chars: Vec<char> = text.trim().chars().collect();
    let n = chars.len();
    if n == 0 {
        return [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0];
    }
    let nf = n as f64;
    let mut freq: HashMap<char, usize> = HashMap::new();
    let mut sym_or_digit = 0usize;
    let mut ascii_alnum = 0usize;
    let mut cjk = 0usize;
    let mut has_q = false;
    let mut has_ex = false;
    let mut has_clause = false;
    let mut max_run = 1usize;
    let mut cur_run = 1usize;

    for (i, &c) in chars.iter().enumerate() {
        *freq.entry(c).or_insert(0) += 1;
        if i > 0 && chars[i - 1] == c {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 1;
        }
        if c == '?' || c == '？' {
            has_q = true;
        }
        if c == '!' || c == '！' || c == '~' {
            has_ex = true;
        }
        if matches!(c, '，' | '。' | '、' | '：' | '；' | ',' | '.' | ':' | ';') {
            has_clause = true;
        }
        if c.is_ascii_digit() || c.is_ascii_punctuation() || matches!(c, '+' | '-' | '=') {
            sym_or_digit += 1;
        }
        if c.is_ascii_alphanumeric() {
            ascii_alnum += 1;
        }
        if ('\u{4e00}'..='\u{9fff}').contains(&c) {
            cjk += 1;
        }
    }

    let unique_ratio = (freq.len() as f64) / nf;
    let entropy = freq
        .values()
        .map(|&cnt| {
            let p = (cnt as f64) / nf;
            -p * p.ln()
        })
        .sum::<f64>();
    let norm_entropy = if n > 1 {
        (entropy / nf.ln()).clamp(0.0, 1.0)
    } else {
        0.0
    };

    [
        (nf / 24.0).clamp(0.0, 1.0),
        unique_ratio,
        norm_entropy,
        (sym_or_digit as f64) / nf,
        if has_q { 1.0 } else { 0.0 },
        if has_ex { 1.0 } else { 0.0 },
        if has_clause { 1.0 } else { 0.0 },
        (ascii_alnum as f64) / nf,
        (cjk as f64) / nf,
        (max_run as f64) / nf,
        if n <= 5 { 1.0 } else { 0.0 },
        if n >= 12 { 1.0 } else { 0.0 },
    ]
}

const THREAD_WINDOW_MS: i64 = 90_000;
const SAME_SPEAKER_BURST_MS: i64 = 18_000;
const DYADIC_WINDOW_MS: i64 = 60_000;

/// 群聊中的单条观测消息（平台无关：Web 房 / Discord / 飞书 / 钉钉 / MC 统一格式）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrowdMessage {
    pub seq: u64,
    pub speaker_id: String,
    pub speaker_name: String,
    pub text: String,
    pub mentioned_self: bool,
    pub quoted_self: bool,
    pub is_self: bool,
    pub at_ms: i64,
}

/// 从混杂群聊中自动拆分出的单条活跃话题线程。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveThread {
    pub thread_id: usize,
    pub participants: Vec<String>,
    pub participant_names: Vec<String>,
    pub message_seqs: Vec<u64>,
    pub latest_text: String,
    pub has_open_question: bool,
    pub answered_by_peer: bool,
    pub involves_self: bool,
    pub last_at_ms: i64,
    pub turn_alternations: usize,
}

/// Speak-or-Stay-Silent (arXiv:2603.11409) 四分类空气指向：
/// 重点把「被第三人称提及但没在叫她」从直呼中剥离，根治群聊误触发。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CrowdAddressClass {
    /// 明确直呼 / 引用 / 向自己发问
    DirectToSelf,
    /// 被第三人称提及（如“我刚问过芸汐”“她说…”），并非在叫她接话
    ThirdPartyMention,
    /// 面向全群的开放话题或未回答问题
    #[default]
    OpenFloor,
    /// 双人互聊 / 已被抢答 / 旁人私下交流
    PeerPrivateFlow,
}

/// Inner Thoughts (CHI 2025, arXiv:2501.00383) 带时间衰减的待发想法动机评估。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InnerThoughtCandidate {
    pub topic_tag: String,
    pub relevance: f64,
    pub info_gap: f64,
    pub expected_impact: f64,
    pub urgency: f64,
    pub created_at_ms: i64,
    pub half_life_ms: i64,
}

impl InnerThoughtCandidate {
    /// 计算时刻 `now_ms` 下的动态动机分；若已被群友抢答或已过期立即清零，替代固定防抖。
    pub fn motivation_at(&self, now_ms: i64, answered_by_peer: bool) -> f64 {
        if answered_by_peer {
            return 0.0;
        }
        let elapsed = (now_ms - self.created_at_ms).max(0) as f64;
        let hl = self.half_life_ms.max(2_000) as f64;
        let decay = (-elapsed * std::f64::consts::LN_2 / hl).exp();
        let base = 0.35 * self.relevance.clamp(0.0, 1.0)
            + 0.25 * self.info_gap.clamp(0.0, 1.0)
            + 0.20 * self.expected_impact.clamp(0.0, 1.0)
            + 0.20 * self.urgency.clamp(0.0, 1.0);
        (base * decay).clamp(0.0, 1.0)
    }
}

/// 多人群聊空气快照：同时供 Layer 1（社交特征 + INTACT-JEPA）与 Layer 2（极简情境卡）使用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrowdAtmosphere {
    pub active_thread_count: usize,
    pub unique_speakers_recent: usize,
    pub messages_per_minute: f64,
    pub dyadic_crosstalk: bool,
    pub latest_question_already_answered: bool,
    pub self_recently_ignored: bool,
    pub open_invitation_for_self: bool,
    /// Speak-or-Stay-Silent 4 类空气指向标签（识别第三人称提及）
    #[serde(default)]
    pub address_class: CrowdAddressClass,
    /// Time-to-Talk (arXiv:2506.05309): 自己近期在群里的发言份额
    #[serde(default)]
    pub self_speaking_share: f64,
    /// 发言份额超过公平阈值 `1.15 / (活跃人数 + 1)` 时自动节流降温
    #[serde(default)]
    pub speaking_share_throttled: bool,
    pub latest_thread_id: Option<usize>,
    pub focus_thread_summary: String,
    pub threads: Vec<ActiveThread>,
}

impl Default for CrowdAtmosphere {
    fn default() -> Self {
        Self {
            active_thread_count: 0,
            unique_speakers_recent: 0,
            messages_per_minute: 0.0,
            dyadic_crosstalk: false,
            latest_question_already_answered: false,
            self_recently_ignored: false,
            open_invitation_for_self: false,
            address_class: CrowdAddressClass::OpenFloor,
            self_speaking_share: 0.0,
            speaking_share_throttled: false,
            latest_thread_id: None,
            focus_thread_summary: "当前群内安静".into(),
            threads: Vec::new(),
        }
    }
}

struct ThreadWork {
    participants: Vec<String>,
    participant_names: Vec<String>,
    messages: Vec<CrowdMessage>,
    grams: HashSet<String>,
    /// 线程多语言语义质心（来自 `potion-multilingual-128M` 16 维投影），支持字面零重叠的跨词/中英混聊线程归属。
    centroid_16: [f32; 16],
    has_question: bool,
    question_asker: Option<String>,
    answered_by_peer: bool,
    involves_self: bool,
    last_at_ms: i64,
    turn_alternations: usize,
}

/// 纯函数多人群空气分析器（亚毫秒级，零外部模型依赖）。
pub struct SocialCrowdAnalyzer;

impl SocialCrowdAnalyzer {
    pub fn analyze(
        messages: &[CrowdMessage],
        now_ms: i64,
        affinity_cues: &[String],
    ) -> CrowdAtmosphere {
        let recent: Vec<&CrowdMessage> = messages
            .iter()
            .filter(|m| now_ms.saturating_sub(m.at_ms) <= THREAD_WINDOW_MS)
            .collect();
        if recent.is_empty() {
            return CrowdAtmosphere::default();
        }

        let unique_speakers: BTreeSet<&str> = recent
            .iter()
            .filter(|m| !m.is_self)
            .map(|m| m.speaker_id.as_str())
            .collect();

        let span_ms = (now_ms - recent.first().map_or(now_ms, |m| m.at_ms)).max(15_000) as f64;
        let messages_per_minute = (recent.len() as f64) * 60_000.0 / span_ms;

        let mut threads: Vec<ThreadWork> = Vec::new();
        let mut latest_thread_idx: Option<usize> = None;

        for &msg in &recent {
            let msg_grams = extract_topic_grams(&msg.text);
            let msg_sem = super::hopfield_memory::text_to_semantic_16(&msg.text);
            let target_idx = find_best_thread(&threads, msg, &msg_grams, &msg_sem);

            let idx = if let Some(i) = target_idx {
                let th = &mut threads[i];
                if let Some(prev) = th.messages.last()
                    && prev.speaker_id != msg.speaker_id
                {
                    th.turn_alternations += 1;
                }
                if !th.participants.contains(&msg.speaker_id) {
                    th.participants.push(msg.speaker_id.clone());
                    th.participant_names.push(msg.speaker_name.clone());
                }
                if msg.is_self || msg.mentioned_self || msg.quoted_self {
                    th.involves_self = true;
                }
                // 更新提问 / 群友抢答状态
                if is_question_text(&msg.text) {
                    th.has_question = true;
                    th.question_asker = Some(msg.speaker_id.clone());
                    th.answered_by_peer = false;
                } else if th.has_question
                    && !msg.is_self
                    && th.question_asker.as_deref() != Some(msg.speaker_id.as_str())
                    && looks_like_peer_answer(&msg.text)
                {
                    th.answered_by_peer = true;
                }
                th.grams.extend(msg_grams);
                // 增量平滑更新线程语义质心
                let n = (th.messages.len() + 1) as f32;
                let w_old = (n - 1.0) / n;
                let w_new = 1.0 / n;
                for (c, &m) in th.centroid_16.iter_mut().zip(&msg_sem) {
                    *c = w_old * *c + w_new * m;
                }
                th.last_at_ms = msg.at_ms;
                th.messages.push(msg.clone());
                i
            } else {
                let is_q = is_question_text(&msg.text);
                threads.push(ThreadWork {
                    participants: vec![msg.speaker_id.clone()],
                    participant_names: vec![msg.speaker_name.clone()],
                    messages: vec![msg.clone()],
                    grams: msg_grams,
                    centroid_16: msg_sem,
                    has_question: is_q,
                    question_asker: is_q.then(|| msg.speaker_id.clone()),
                    answered_by_peer: false,
                    involves_self: msg.is_self || msg.mentioned_self || msg.quoted_self,
                    last_at_ms: msg.at_ms,
                    turn_alternations: 0,
                });
                threads.len() - 1
            };
            latest_thread_idx = Some(idx);
        }

        // 检查最近一次发言是否为双人互聊/互喷（仅 2 个非芸汐成员，近期连续交替 ≥ 3 次且全程未提芸汐）
        let dyadic_crosstalk = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            let recent_in_th = th
                .messages
                .iter()
                .filter(|m| now_ms.saturating_sub(m.at_ms) <= DYADIC_WINDOW_MS)
                .count();
            !th.involves_self
                && th.participants.len() == 2
                && th.turn_alternations >= 3
                && recent_in_th >= 4
        });

        // 检查最新活跃问题是否已经被群友回答完毕
        let latest_question_already_answered = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            th.has_question && th.answered_by_peer
        });

        // 检查芸汐最近一次发言后是否被群友无视/冷落（连续 >= 2 条其他人的消息都未接她的线程或未提她）
        let self_recently_ignored = detect_self_recently_ignored(&recent, &threads);

        // Time-to-Talk (arXiv:2506.05309): 统计近期发言份额，超过 1.15 / (活跃人数+1) 自动节流防刷屏
        let self_msg_count = recent.iter().filter(|m| m.is_self).count();
        let self_speaking_share = if recent.is_empty() {
            0.0
        } else {
            self_msg_count as f64 / recent.len() as f64
        };
        let fair_share = 1.15 / ((unique_speakers.len() + 1) as f64);
        let speaking_share_throttled =
            unique_speakers.len() >= 3 && self_msg_count >= 2 && self_speaking_share > fair_share;

        // Speak-or-Stay-Silent (arXiv:2603.11409) 四分类：识别「第三人称提及」vs「真正直呼」
        let address_class = if let Some(last) = recent.last() {
            if last.is_self {
                CrowdAddressClass::PeerPrivateFlow
            } else if last.quoted_self {
                CrowdAddressClass::DirectToSelf
            } else if last.mentioned_self {
                if is_third_party_mention_text(&last.text, &["芸汐"]) {
                    CrowdAddressClass::ThirdPartyMention
                } else {
                    CrowdAddressClass::DirectToSelf
                }
            } else if dyadic_crosstalk || latest_question_already_answered {
                CrowdAddressClass::PeerPrivateFlow
            } else {
                CrowdAddressClass::OpenFloor
            }
        } else {
            CrowdAddressClass::OpenFloor
        };

        // 检查是否出现“自然接话窗口”：非双人互聊、没被冷落、非第三人称提及、未超发言份额
        let open_invitation_for_self = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            let Some(last) = th.messages.last() else {
                return false;
            };
            if last.is_self
                || dyadic_crosstalk
                || latest_question_already_answered
                || self_recently_ignored
                || speaking_share_throttled
                || address_class == CrowdAddressClass::ThirdPartyMention
            {
                return false;
            }
            let lower = last.text.to_lowercase();
            let cue_hit = affinity_cues
                .iter()
                .any(|c| !c.is_empty() && lower.contains(&c.to_lowercase()));
            let open_unanswered_q =
                th.has_question && !th.answered_by_peer && th.messages.len() <= 2;
            cue_hit || open_unanswered_q || address_class == CrowdAddressClass::DirectToSelf
        });

        let active_threads: Vec<ActiveThread> = threads
            .iter()
            .enumerate()
            .map(|(i, th)| ActiveThread {
                thread_id: i + 1,
                participants: th.participants.clone(),
                participant_names: th.participant_names.clone(),
                message_seqs: th.messages.iter().map(|m| m.seq).collect(),
                latest_text: th
                    .messages
                    .last()
                    .map(|m| m.text.clone())
                    .unwrap_or_default(),
                has_open_question: th.has_question && !th.answered_by_peer,
                answered_by_peer: th.answered_by_peer,
                involves_self: th.involves_self,
                last_at_ms: th.last_at_ms,
                turn_alternations: th.turn_alternations,
            })
            .collect();

        let focus_thread_summary = build_summary(
            &active_threads,
            latest_thread_idx,
            messages_per_minute,
            dyadic_crosstalk,
            latest_question_already_answered,
            self_recently_ignored,
        );

        CrowdAtmosphere {
            active_thread_count: active_threads.len(),
            unique_speakers_recent: unique_speakers.len(),
            messages_per_minute,
            dyadic_crosstalk,
            latest_question_already_answered,
            self_recently_ignored,
            open_invitation_for_self,
            address_class,
            self_speaking_share,
            speaking_share_throttled,
            latest_thread_id: latest_thread_idx.map(|i| i + 1),
            focus_thread_summary,
            threads: active_threads,
        }
    }
}

/// 由 769 参数 `NeuralAddressIntentNet`（角色名槽位化 `<SELF>` + 50 万词表语义向量 + 位置/标点特征）
/// 判定包含角色名的消息是否属于“第三人称转述/顺带提及”，彻底取代 14 个写死转述词表。
pub fn is_third_party_mention_text(text: &str, name_aliases: &[&str]) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    super::social_perception_net::shared_social_cortex()
        .read()
        .is_ok_and(|c| c.predict_third_party_mention_prob(t, name_aliases) >= 0.55)
}

fn find_best_thread(
    threads: &[ThreadWork],
    msg: &CrowdMessage,
    msg_grams: &HashSet<String>,
    msg_sem: &[f32; 16],
) -> Option<usize> {
    // 1. 同一发言人 18 秒内连发碎句且不带跨线程 @ 指向 → 归入其最近一条线程
    if let Some((idx, _)) = threads.iter().enumerate().rev().find(|(_, th)| {
        th.messages.last().is_some_and(|m| {
            m.speaker_id == msg.speaker_id
                && msg.at_ms.saturating_sub(m.at_ms) <= SAME_SPEAKER_BURST_MS
        })
    }) {
        return Some(idx);
    }

    let mut active_indices: Vec<usize> = Vec::new();
    let mut cand_keys: Vec<[f64; super::attention_core::ATTN_D_MODEL]> = Vec::new();

    let is_peer_ans =
        !msg.is_self && looks_like_peer_answer(&msg.text) && !is_question_text(&msg.text);
    let is_ack = !msg.is_self && is_friendly_ack(&msg.text);

    for (idx, th) in threads.iter().enumerate() {
        let dt = msg.at_ms.saturating_sub(th.last_at_ms);
        if dt > THREAD_WINDOW_MS {
            continue;
        }
        let mut key = [0.0_f64; super::attention_core::ATTN_D_MODEL];
        let time_decay = (1.0 - (dt as f64 / (THREAD_WINDOW_MS as f64 * 2.0))).clamp(0.55, 1.0);
        for (dst, &src) in key.iter_mut().zip(&th.centroid_16).take(12) {
            *dst = f64::from(src) * time_decay;
        }
        // dim 12: 问答闭环槽（历史有开放提问 + 非提问者回答 + 25 秒内）
        let qa_match = th.has_question
            && !th.answered_by_peer
            && is_peer_ans
            && th.question_asker.as_deref() != Some(msg.speaker_id.as_str())
            && dt <= 25_000;
        key[12] = if qa_match { 1.0 } else { 0.0 };

        // dim 13: 显式点名线程成员 或 互聊老成员延续
        let named_member = th
            .participant_names
            .iter()
            .any(|name| name.chars().count() >= 2 && msg.text.contains(name.as_str()));
        let same_dyadic_member =
            th.participants.contains(&msg.speaker_id) && dt <= DYADIC_WINDOW_MS;
        key[13] = if named_member {
            1.2
        } else if same_dyadic_member {
            0.95
        } else {
            0.0
        };

        // dim 14: 涉及芸汐的线程对齐
        key[14] = if th.involves_self { 1.0 } else { 0.0 };

        // dim 15: 话题语义相似度 + 词面重叠 + 短时友好接茬亲和力
        let mut lex_affinity = 0.0;
        if !msg_grams.is_empty() && !th.grams.is_empty() {
            let overlap = msg_grams.intersection(&th.grams).count() as f64;
            if overlap > 0.0 {
                let jaccard = overlap / (msg_grams.len().min(th.grams.len()) as f64);
                lex_affinity = (0.75 * jaccard + 0.25 * overlap.min(3.0)).clamp(0.0, 1.15);
            }
        }
        let sem_sim = super::social_perception_net::cosine_sim_16(msg_sem, &th.centroid_16);
        let sem_affinity = if sem_sim >= 0.35 {
            ((sem_sim - 0.28) * 1.35).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ack_affinity = if dt <= 10_000
            && is_ack
            && th
                .messages
                .last()
                .is_some_and(|m| m.speaker_id != msg.speaker_id)
        {
            0.48
        } else {
            0.0
        };
        key[15] = (lex_affinity + sem_affinity + ack_affinity).clamp(0.0, 1.35) * time_decay;

        active_indices.push(idx);
        cand_keys.push(key);
    }

    if cand_keys.is_empty() {
        return None;
    }

    // 附加 `∅` 新开线程空槽：若新消息与现有所有线程在语义/人物/问答上都弱相关，交叉注意力将把峰值分配给空槽
    let null_slot_idx = cand_keys.len();
    let mut null_key = [0.0_f64; super::attention_core::ATTN_D_MODEL];
    null_key[15] = 0.42;
    cand_keys.push(null_key);

    let mut query = [0.0_f64; super::attention_core::ATTN_D_MODEL];
    for d in 0..12 {
        query[d] = f64::from(msg_sem[d]);
    }
    query[12] = if is_peer_ans { 1.0 } else { 0.0 };
    query[13] = 1.0;
    query[14] = if msg.mentioned_self || msg.quoted_self {
        1.0
    } else {
        0.0
    };
    query[15] = 1.0;

    // 由第 18 个纯 Rust 神经网络 `CrowdCrossAttentionRouter`（§3.2.3 4头多头交叉注意力）输出动态回复指向矩阵
    let out = super::attention_core::shared_crowd_cross_attention()
        .read()
        .map(|router| router.route(&query, &cand_keys))
        .ok()?;
    let best = out.best_idx?;
    if best == null_slot_idx {
        None
    } else {
        active_indices.get(best).copied()
    }
}

fn detect_self_recently_ignored(recent: &[&CrowdMessage], threads: &[ThreadWork]) -> bool {
    let Some(self_pos) = recent.iter().rposition(|m| m.is_self) else {
        return false;
    };
    let after = &recent[self_pos + 1..];
    if after.len() < 2 {
        return false;
    }
    let self_seq = recent[self_pos].seq;
    let self_thread_seqs: HashSet<u64> = threads
        .iter()
        .find(|th| th.messages.iter().any(|m| m.seq == self_seq))
        .map(|th| th.messages.iter().map(|m| m.seq).collect())
        .unwrap_or_default();

    let any_engaged = after.iter().any(|m| {
        m.mentioned_self
            || m.quoted_self
            || self_thread_seqs.contains(&m.seq)
            || is_friendly_ack(&m.text)
    });
    !any_engaged
}

/// 由 804 参数 `NeuralSocialSignalNet` 判定群友是否在友好接茬（取代写死中文接话词表）。
fn is_friendly_ack(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    super::social_perception_net::shared_social_cortex()
        .read()
        .is_ok_and(|c| c.predict_social_signals(t).friendly_ack >= 0.50)
}

/// 由 259 参数语言无关神经空气判别头判断是否为低信息水群短句（不再依赖写死中文水群词表）。
pub fn is_low_value_filler_text(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let scores = shared_atmosphere_head().predict_text(t);
    scores.filler_prob >= 0.62 && scores.question_prob < 0.45 && scores.answer_prob < 0.45
}

pub fn is_question_text(text: &str) -> bool {
    let t = text.trim();
    if t.contains('?') || t.contains('？') {
        return true;
    }
    shared_atmosphere_head().predict_text(t).question_prob >= 0.65
}

/// 由 259 参数神经空气判别头判断群友消息是否像“实质性解答”（零硬编码中文回答/非回答词表）。
pub fn looks_like_peer_answer(text: &str) -> bool {
    let t = text.trim();
    let chars = t.chars().count();
    if chars < 6 || is_question_text(t) {
        return false;
    }
    let scores = shared_atmosphere_head().predict_text(t);
    scores.answer_prob >= 0.55 && scores.filler_prob < 0.45
}

/// 提取中文双字滑动窗 + 英文单词作为轻量话题指纹（零分词器依赖）。
fn extract_topic_grams(text: &str) -> HashSet<String> {
    let mut grams = HashSet::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ascii_run = String::new();

    let flush_cjk = |run: &mut Vec<char>, out: &mut HashSet<String>| {
        if run.len() >= 2 {
            for w in run.windows(2) {
                let s: String = w.iter().collect();
                if !is_cjk_stop_gram(&s) {
                    out.insert(s);
                }
            }
        }
        run.clear();
    };
    let flush_ascii = |run: &mut String, out: &mut HashSet<String>| {
        if run.len() >= 2 {
            out.insert(run.to_lowercase());
        }
        run.clear();
    };

    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_run, &mut grams);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_run, &mut grams);
            ascii_run.push(ch);
        } else {
            flush_cjk(&mut cjk_run, &mut grams);
            flush_ascii(&mut ascii_run, &mut grams);
        }
    }
    flush_cjk(&mut cjk_run, &mut grams);
    flush_ascii(&mut ascii_run, &mut grams);
    grams
}

fn is_cjk_stop_gram(s: &str) -> bool {
    matches!(
        s,
        "哈哈"
            | "这个"
            | "那个"
            | "一下"
            | "一个"
            | "什么"
            | "怎么"
            | "可以"
            | "不是"
            | "就是"
            | "真的"
            | "感觉"
            | "觉得"
            | "现在"
            | "今天"
            | "大家"
            | "我们"
            | "你们"
            | "他们"
            | "没有"
            | "已经"
            | "还是"
            | "所以"
            | "因为"
            | "但是"
            | "如果"
    )
}

fn build_summary(
    threads: &[ActiveThread],
    latest_idx: Option<usize>,
    mpm: f64,
    dyadic: bool,
    answered: bool,
    ignored: bool,
) -> String {
    let mut parts = vec![format!(
        "近90秒{}条并发话题（流速{:.1}条/分）",
        threads.len(),
        mpm
    )];
    if dyadic {
        parts.push("双人热聊互喷中（建议闭嘴）".into());
    }
    if answered {
        parts.push("最新问题已被群友抢答（勿复读）".into());
    }
    if ignored {
        parts.push("刚发言无人接茬（主动降温）".into());
    }
    if let Some(i) = latest_idx
        && let Some(th) = threads.get(i)
    {
        let names = th.participant_names.join("/");
        let snippet: String = th.latest_text.chars().take(24).collect();
        parts.push(format!("主焦点#{}[{names}]:「{snippet}」", th.thread_id));
    }
    parts.join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(seq: u64, who: &str, text: &str, at_ms: i64) -> CrowdMessage {
        CrowdMessage {
            seq,
            speaker_id: format!("u:{who}"),
            speaker_name: who.into(),
            text: text.into(),
            mentioned_self: text.contains("@芸汐") || text.contains("芸汐"),
            quoted_self: false,
            is_self: who == "芸汐",
            at_ms,
        }
    }

    #[test]
    fn splits_interleaved_topics_and_detects_peer_already_answered() {
        let t = 1_000_000;
        let stream = vec![
            msg(1, "小李", "中午外卖点烤肉拌饭还是螺蛳粉？", t),
            msg(
                2,
                "小王",
                "请问 Rust 里 cargo deny 报错怎么排查？",
                t + 2_000,
            ),
            msg(3, "阿强", "烤肉拌饭吧，螺蛳粉办公室味道太大了", t + 4_000),
            msg(
                4,
                "老陈",
                "直接跑 cargo deny check bans 看具体哪条依赖冲突就行",
                t + 6_000,
            ),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 8_000, &["rust".into()]);
        assert!(
            atmo.active_thread_count >= 2,
            "expected >=2 concurrent threads, got {}",
            atmo.active_thread_count
        );
        assert!(
            atmo.latest_question_already_answered,
            "老陈已经回答了小王的问题，应标记为已被抢答: {}",
            atmo.focus_thread_summary
        );
        assert!(!atmo.open_invitation_for_self);
    }

    #[test]
    fn detects_dyadic_crosstalk_and_suppresses_interruption() {
        let t = 2_000_000;
        let stream = vec![
            msg(1, "阿强", "你昨晚排位连跪五把是不是又选亚索了", t),
            msg(2, "小李", "滚蛋，昨晚打野全在逛街我亚索尽力了", t + 4_000),
            msg(3, "阿强", "我看了战绩你亚索 0-8 还好意思怪打野", t + 8_000),
            msg(4, "小李", "那把对面三人越塔抓我亚索我能咋办", t + 12_000),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 14_000, &["游戏".into()]);
        assert!(atmo.dyadic_crosstalk, "{}", atmo.focus_thread_summary);
        assert!(!atmo.open_invitation_for_self);
    }

    #[test]
    fn detects_self_recently_ignored_for_cool_down() {
        let t = 3_000_000;
        let stream = vec![
            msg(1, "芸汐", "我刚刚看晚霞超好看诶", t),
            msg(2, "小王", "明早后端发版记得先把数据库备份好", t + 5_000),
            msg(3, "老陈", "明白，数据库备份脚本我今晚就跑一遍", t + 10_000),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 12_000, &[]);
        assert!(atmo.self_recently_ignored, "{}", atmo.focus_thread_summary);
    }
}
