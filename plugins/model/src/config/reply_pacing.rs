//! 回复配速：让她"像在打字"，而不是模型一返回就把话甩出去。
//!
//! # 为什么要有它（2026-09-26 用户口径）
//!
//! 「发消息明明很长，但是她一下就回复了，都没有打字的过程」。真机读数（近 7 天
//! 335 个可见回合）坐实了这个观感：
//!
//! | 量 | 值 |
//! |---|---|
//! | 她的思考时间（模型返回耗时） | 中位 **2.36 秒**、p90 6.8 秒 —— 与对方那条消息多长**无关** |
//! | 回复气泡数 | **328 个回合 1 条**、只有 7 个回合 2 条 |
//! | 回复长度 | 中位 22 字 |
//! | 她读到的上下文 | 中位 8158 字 |
//!
//! 读进 8000 字、2 秒后回 22 字：**"读"与"打字"这两段时间在投递链路上根本不存在**。
//! 这是这一节要补的东西。
//!
//! # 这段等待是什么、不是什么
//!
//! 它是**投递节奏**，不是判定：不改变她说什么、不改变她说几条，只在第一条气泡
//! 出去之前补上"读一眼 + 打字"该花的时间。QQ 的机器人协议里没有"正在输入"这种
//! 状态（`kovi` 也没绑这类接口，群聊里 QQ 本身也不显示），所以观感只能靠停顿与
//! 分条来给——分条那半边是提示词与拆句器的事，这里只管停顿。
//!
//! 只对**回复**生效：主动开口那条有自己的 `prepared_grace_ms`；语音 / 歌声 /
//! 只发一张表情的回合也不吃它——那些不是"打字"。
//!
//! # 为什么入站长度要参与
//!
//! 只按"她写了多少字"配速，解不掉"我的消息明明很长"这一半：一句 200 字的消息配上
//! 22 字的回复，按打字算只需要一秒多。所以读的时间按**对方那条消息**的长度算
//! （认不出长度时退化成只算底时 + 打字）。

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ReplyPacingConfig {
    enabled: bool,
    /// 读一眼的**底时**（毫秒）：再短的消息也要有这一下。
    read_ms: u64,
    /// 每 100 个**入站**字再加多少毫秒（读的时间）。
    read_ms_per_100_chars: u64,
    /// 她每写一个字的毫秒数（打字的时间）。
    type_ms_per_char: u64,
    /// 停顿下限（毫秒）。设成 0 也只到 [`Self::min_ms`]——"不等"要用 `enabled = false`。
    min_ms: u64,
    /// 停顿上限（毫秒）。**必须有**：配速是给观感的，不能让她一等等上半分钟。
    max_ms: u64,
    /// **私聊里显示"对方正在输入…"**（QQ 客户端的输入状态）。
    ///
    /// 只在停顿窗口里刷：真机实测（2026-09-26）这个状态是**一次性信号**——
    /// `event_type = 1` 点亮一下、几秒后客户端自己淡掉，所以要按下面的间隔反复刷；
    /// 反过来，**不需要**发"停止"（它自己会灭，也就不可能把她卡在"正在输入"上）。
    ///
    /// 只对私聊有效：NapCat 的实现写死了 `KCHATTYPEC2C`（一对一），群聊没有这个状态。
    input_status: bool,
    /// 刷新的间隔（毫秒）。太小会被客户端丢掉（实测 2 秒一刷会一闪一闪），
    /// 太大则接不上（指示灯先灭了）。3 秒是实测下来既不闪也接得住的档位。
    input_status_refresh_ms: u64,
    /// 气泡**之间**的投递延迟：每写一个字再加多少毫秒（像打字）。
    ///
    /// 只对私聊生效：群聊气泡之间的间隔仍由 `message_actions::follow_up_delay`
    /// 按心情算，群聊行为不变。第一条气泡之前的"读 + 打字"停顿仍走上面的
    /// `read_ms` / `type_ms_per_char`，这一项只管第二条与第一条之间、以及之后
    /// 每两条之间。
    bubble_type_ms_per_char: u64,
    /// 气泡间延迟下限（毫秒）。两条之间再快也要停这一下。
    bubble_min_ms: u64,
    /// 气泡间延迟上限（毫秒）。再慢也不能拖到像掉线。
    bubble_max_ms: u64,
}

impl ReplyPacingConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn read_ms(&self) -> u64 {
        self.read_ms
    }

    pub fn read_ms_per_100_chars(&self) -> u64 {
        self.read_ms_per_100_chars
    }

    pub fn type_ms_per_char(&self) -> u64 {
        self.type_ms_per_char
    }

    pub fn min_ms(&self) -> u64 {
        self.min_ms
    }

    pub fn max_ms(&self) -> u64 {
        self.max_ms
    }

    pub fn input_status(&self) -> bool {
        self.input_status
    }

    pub fn input_status_refresh_ms(&self) -> u64 {
        self.input_status_refresh_ms
    }

    /// 气泡之间每写一个字的毫秒数（私聊生效）。
    pub fn bubble_type_ms_per_char(&self) -> u64 {
        self.bubble_type_ms_per_char
    }

    /// 气泡间延迟下限（毫秒）。
    pub fn bubble_min_ms(&self) -> u64 {
        self.bubble_min_ms
    }

    /// 气泡间延迟上限（毫秒）。
    pub fn bubble_max_ms(&self) -> u64 {
        self.bubble_max_ms
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.min_ms == 0 {
            return Err(anyhow::anyhow!("reply_pacing.min_ms 必须大于 0"));
        }
        if self.min_ms > self.max_ms {
            return Err(anyhow::anyhow!(
                "reply_pacing 必须满足 min_ms <= max_ms（当前 {} > {}）",
                self.min_ms,
                self.max_ms
            ));
        }
        // 上限刻意收到 30 秒：配速是观感，不是罚站。真要更慢，那是"她不想回"
        // 该由判定表达的事，不该藏在投递节奏里。
        if self.max_ms > 30_000 {
            return Err(anyhow::anyhow!(
                "reply_pacing.max_ms 不得超过 30000（当前 {}）",
                self.max_ms
            ));
        }
        // 刷新的间隔要在"接得住"与"别太密"之间：下面是实测边界（0.5~10 秒）。
        if self.input_status && !(500..=10_000).contains(&self.input_status_refresh_ms) {
            return Err(anyhow::anyhow!(
                "reply_pacing.input_status_refresh_ms 必须在 500~10000 之间（当前 {}）",
                self.input_status_refresh_ms
            ));
        }
        if self.read_ms > self.max_ms || self.type_ms_per_char > 1_000 {
            return Err(anyhow::anyhow!(
                "reply_pacing 的读底时不得超过 max_ms、单字耗时不得超过 1000ms"
            ));
        }
        // 气泡间延迟：下限必须为正、不超过上限、不超过 30 秒（与第一条停顿同一口径）。
        if self.bubble_min_ms == 0 {
            return Err(anyhow::anyhow!("reply_pacing.bubble_min_ms 必须大于 0"));
        }
        if self.bubble_min_ms > self.bubble_max_ms {
            return Err(anyhow::anyhow!(
                "reply_pacing 必须满足 bubble_min_ms <= bubble_max_ms（当前 {} > {}）",
                self.bubble_min_ms,
                self.bubble_max_ms
            ));
        }
        if self.bubble_max_ms > 30_000 {
            return Err(anyhow::anyhow!(
                "reply_pacing.bubble_max_ms 不得超过 30000（当前 {}）",
                self.bubble_max_ms
            ));
        }
        if self.bubble_type_ms_per_char > 1_000 {
            return Err(anyhow::anyhow!(
                "reply_pacing.bubble_type_ms_per_char 不得超过 1000ms"
            ));
        }
        Ok(())
    }
}

impl Default for ReplyPacingConfig {
    /// 标定依据（真人参照 + 真机现状）：她现在中位 2.36 秒回一句话。
    ///
    /// | 场景 | 这次等待 | 加上模型耗时后的总延迟 |
    /// |---|---|---|
    /// | 10 字消息 → 22 字回复 | 0.5 + 0.04 + 0.99 ≈ **1.5 秒** | ≈ 3.9 秒 |
    /// | 200 字消息 → 22 字回复 | 0.5 + 0.8 + 0.99 ≈ **2.3 秒** | ≈ 4.7 秒 |
    /// | 500 字消息 → 40 字回复 | 0.5 + 2.0 + 1.8 ≈ **4.3 秒** | ≈ 6.7 秒 |
    ///
    /// 比真人快得多（真人读 500 字再打 40 字要十几秒），但比"零延迟"像人；
    /// 觉得还不够慢就调 `type_ms_per_char` 与 `read_ms_per_100_chars`。
    fn default() -> Self {
        Self {
            enabled: true,
            read_ms: 500,
            read_ms_per_100_chars: 400,
            type_ms_per_char: 45,
            min_ms: 900,
            max_ms: 6_000,
            input_status: true,
            input_status_refresh_ms: 3_000,
            // 气泡间延迟标定：私聊里第二条比第一条晚"打这一条字"的时间，
            // 再加一点抖动。35ms/字 ≈ 一条 20 字的气泡多等 0.7 秒；上下限
            // 收在 [500, 4000]，既不像秒发，也不会拖到像掉线。
            bubble_type_ms_per_char: 35,
            bubble_min_ms: 500,
            bubble_max_ms: 4_000,
        }
    }
}

impl ReplyPacingConfig {
    /// **仅供测试**：短到不拖慢用例、但仍然走完整判据的一份配速。
    ///
    /// 存在的理由：字段是私有的，而"等待是真的等"这条判据（`model::reply_pacing`
    /// 里的 `the_pause_is_actually_awaited`）必须能在几十毫秒内跑完——用默认值
    /// 就意味着每条用例睡两秒。
    #[cfg(test)]
    pub(crate) fn testing_short_pause() -> Self {
        Self {
            enabled: true,
            read_ms: 20,
            read_ms_per_100_chars: 0,
            type_ms_per_char: 1,
            min_ms: 30,
            max_ms: 60,
            input_status: false,
            input_status_refresh_ms: 3_000,
            bubble_type_ms_per_char: 1,
            bubble_min_ms: 5,
            bubble_max_ms: 40,
        }
    }

    /// **仅供测试**：开着输入状态、且刷新快到用例几毫秒就能数出次数。
    #[cfg(test)]
    pub(crate) fn testing_typing_refresh() -> Self {
        Self {
            input_status: true,
            input_status_refresh_ms: 20,
            ..Self::testing_short_pause()
        }
    }

    /// **仅供测试**：关掉这一节的配置（"关掉 = 真的不等"要在判据那一侧被钉住）。
    #[cfg(test)]
    pub(crate) fn testing_disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReplyPacingConfig;

    #[test]
    fn defaults_are_a_pause_not_a_penalty() {
        let config = ReplyPacingConfig::default();
        assert!(config.enabled());
        assert!(config.validate().is_ok());
        assert!(
            (900..=6_000).contains(&config.min_ms()),
            "默认下限要够短，别把快对话也拖住"
        );
        assert_eq!(config.max_ms(), 6_000, "上限就是上限，改了要一起改标定表");
        // 气泡间延迟默认值钉死：改了要一起改标定说明。
        assert_eq!(config.bubble_type_ms_per_char(), 35);
        assert_eq!(config.bubble_min_ms(), 500);
        assert_eq!(config.bubble_max_ms(), 4_000);
    }

    #[test]
    fn an_out_of_range_inter_bubble_pacing_is_rejected() {
        let zero = ReplyPacingConfig {
            bubble_min_ms: 0,
            ..ReplyPacingConfig::default()
        };
        assert!(zero.validate().is_err(), "气泡间下限 0 必须拒收");

        let inverted = ReplyPacingConfig {
            bubble_min_ms: 5_000,
            bubble_max_ms: 1_000,
            ..ReplyPacingConfig::default()
        };
        assert!(inverted.validate().is_err(), "气泡间 min > max 必须拒收");

        let absurd = ReplyPacingConfig {
            bubble_max_ms: 60_000,
            ..ReplyPacingConfig::default()
        };
        assert!(absurd.validate().is_err(), "气泡间超过 30 秒必须拒收");
    }

    #[test]
    fn a_slow_pacing_out_of_range_is_rejected() {
        let inverted = ReplyPacingConfig {
            min_ms: 5_000,
            max_ms: 1_000,
            ..ReplyPacingConfig::default()
        };
        assert!(inverted.validate().is_err(), "min > max 必须拒收");

        let absurd = ReplyPacingConfig {
            max_ms: 60_000,
            ..ReplyPacingConfig::default()
        };
        assert!(absurd.validate().is_err(), "超过 30 秒的上限必须拒收");

        let zero = ReplyPacingConfig {
            min_ms: 0,
            ..ReplyPacingConfig::default()
        };
        assert!(zero.validate().is_err(), "下限 0 会让这一节失去意义");
    }

    /// 输入状态的刷新间隔要在实测出来的窗口里：太密会被客户端丢掉（会一闪一闪），
    /// 太疏接不上（指示灯先灭了）。
    #[test]
    fn an_out_of_range_input_status_refresh_is_rejected() {
        let too_dense = ReplyPacingConfig {
            input_status_refresh_ms: 100,
            ..ReplyPacingConfig::default()
        };
        assert!(too_dense.validate().is_err(), "100ms 一刷会被客户端丢掉");
        let too_sparse = ReplyPacingConfig {
            input_status_refresh_ms: 30_000,
            ..ReplyPacingConfig::default()
        };
        assert!(too_sparse.validate().is_err(), "30 秒一刷接不上");
        // 关掉输入状态时那个数字就没有意义，不该因为一个用不到的键拒绝启动。
        let off_with_absurd_refresh = ReplyPacingConfig {
            input_status: false,
            input_status_refresh_ms: 30_000,
            ..ReplyPacingConfig::default()
        };
        assert!(off_with_absurd_refresh.validate().is_ok());
    }
}
