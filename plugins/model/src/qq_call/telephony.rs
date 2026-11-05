//! 电话音效：把 TTS 的「录音棚」声音压成「电话线里」的声音。
//!
//! 真电话是 8 kHz 窄带、300–3400 Hz 带通、有底噪、有轻度压缩。把 24 kHz 的
//! 清晰合成音直接灌进 QQ 麦克风，听感是「AI 在念稿」而不是「人在电话那头」。
//! 这条滤镜链做四件事，全部在机器人进程内完成（不引入 sox/ffmpeg 之类的外部
//! 依赖，也不改动语音服务的输出格式）：
//!
//! 1. 抗混叠低通后重采样到 8 kHz；
//! 2. 300 Hz 高通去掉低频隆隆声；
//! 3. 轻压缩（-18 dBFS、3:1），让轻声和大声更接近真人的电话音量；
//! 4. 混入 -50 dBFS 白噪，模拟线路底噪。
//!
//! 滤波器状态跨音频块保持：TTS 是流式下发的，每块单独处理会每块都「重启」
//! 滤波器，产生低频瞬态。

/// 电话输出采样率。QQ 通话本身是窄带，8 kHz 足够，也让 pacat 少一次重采样。
pub(crate) const TELEPHONY_RATE: u32 = 8_000;

/// 带通下限。
const HIGHPASS_HZ: f32 = 300.0;
/// 带通上限（抗混叠低通也用它）。
const LOWPASS_HZ: f32 = 3_400.0;
/// 线路底噪电平。
const NOISE_DBFS: f32 = -50.0;
/// 压缩器阈值。
const COMPRESSOR_THRESHOLD_DBFS: f32 = -18.0;
/// 压缩比。
const COMPRESSOR_RATIO: f32 = 3.0;
/// 压缩器启动时间（秒）。
const COMPRESSOR_ATTACK_SECS: f32 = 0.005;
/// 压缩器释放时间（秒）。
const COMPRESSOR_RELEASE_SECS: f32 = 0.15;

/// 电话音效滤镜。创建时按 TTS 的实际采样率算系数，之后逐块处理。
pub(crate) struct TelephonyFilter {
    input_rate: u32,
    dc: DcBlocker,
    anti_alias: Biquad,
    highpass: Biquad,
    compressor: Compressor,
    noise: XorShift,
    /// 每个输出样本前进多少个输入样本。
    step: f64,
    /// 当前输出点在 `previous..current` 之间的位置。
    position: f64,
    previous: f32,
}

impl TelephonyFilter {
    pub(crate) fn new(input_rate: u32) -> Self {
        let rate = input_rate.max(1) as f32;
        Self {
            input_rate,
            dc: DcBlocker::new(rate),
            anti_alias: Biquad::lowpass(rate, LOWPASS_HZ),
            // 高通作用在重采样之后的 8 kHz 域，系数按输出率算。
            highpass: Biquad::highpass(TELEPHONY_RATE as f32, HIGHPASS_HZ),
            compressor: Compressor::new(
                TELEPHONY_RATE as f32,
                COMPRESSOR_THRESHOLD_DBFS,
                COMPRESSOR_RATIO,
            ),
            noise: XorShift::new(0x9e37_79b9),
            step: f64::from(input_rate.max(1)) / f64::from(TELEPHONY_RATE),
            position: 0.0,
            previous: 0.0,
        }
    }

    /// 输入一段单声道 S16LE PCM，输出 8 kHz 的电话音效 PCM。
    ///
    /// 输入采样率必须与构造时一致；块大小任意，状态跨块保持。
    pub(crate) fn process(&mut self, pcm: &[u8]) -> Vec<u8> {
        if pcm.len() < 2 {
            return Vec::new();
        }
        let mut stage = Vec::with_capacity(pcm.len() / 2);
        for chunk in pcm.chunks_exact(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32_768.0;
            stage.push(self.anti_alias.process(self.dc.process(sample)));
        }

        let mut resampled = Vec::with_capacity(self.output_capacity(stage.len()));
        self.resample(&stage, &mut resampled);

        let noise_amplitude = 10.0_f32.powf(NOISE_DBFS / 20.0);
        let mut out = Vec::with_capacity(resampled.len() * 2);
        for sample in resampled {
            let sample = self.highpass.process(sample);
            let sample = self.compressor.process(sample);
            // 底噪放在压缩之后：它模拟的是线路噪声，不该被压缩器按语音电平放大。
            let sample = (sample + self.noise.next() * noise_amplitude).tanh();
            let value = (sample.clamp(-1.0, 1.0) * 32_767.0) as i16;
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    /// 一段输入最多能产出多少个输出样本；多给 2 个余量，避免边界处少一帧。
    fn output_capacity(&self, input_samples: usize) -> usize {
        if self.input_rate <= TELEPHONY_RATE {
            return input_samples + 2;
        }
        ((input_samples as f64) / self.step).ceil() as usize + 2
    }

    /// 线性插值重采样。输入已经过低通，线性插值在 8 kHz 目标下足够。
    fn resample(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.input_rate == TELEPHONY_RATE {
            out.extend_from_slice(input);
            return;
        }
        for &current in input {
            while self.position < 1.0 {
                let t = self.position as f32;
                out.push(self.previous + (current - self.previous) * t);
                self.position += self.step;
            }
            self.position -= 1.0;
            self.previous = current;
        }
    }
}

/// 一阶 DC 阻断，兼作低频隆隆声的第一道过滤。
struct DcBlocker {
    x1: f32,
    y1: f32,
    coefficient: f32,
}

impl DcBlocker {
    fn new(sample_rate: f32) -> Self {
        // 截止约 20 Hz。
        let coefficient = (-2.0 * std::f32::consts::PI * 20.0 / sample_rate).exp();
        Self {
            x1: 0.0,
            y1: 0.0,
            coefficient,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = x - self.x1 + self.coefficient * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

/// 二阶直接 I 型 biquad。
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn lowpass(sample_rate: f32, cutoff: f32) -> Self {
        let (b0, b1, b2, a1, a2) = biquad_coefficients(sample_rate, cutoff, true);
        Self::new(b0, b1, b2, a1, a2)
    }

    fn highpass(sample_rate: f32, cutoff: f32) -> Self {
        let (b0, b1, b2, a1, a2) = biquad_coefficients(sample_rate, cutoff, false);
        Self::new(b0, b1, b2, a1, a2)
    }

    fn new(b0: f32, b1: f32, b2: f32, a1: f32, a2: f32) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// RBJ cookbook 的二分频段系数（Q = 1/√2），返回归一化后的 (b0,b1,b2,a1,a2)。
fn biquad_coefficients(sample_rate: f32, cutoff: f32, lowpass: bool) -> (f32, f32, f32, f32, f32) {
    let cutoff = cutoff.clamp(20.0, sample_rate * 0.45);
    let w0 = 2.0 * std::f32::consts::PI * cutoff / sample_rate;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / std::f32::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = if lowpass {
        ((1.0 - cos_w0) / 2.0, 1.0 - cos_w0, (1.0 - cos_w0) / 2.0)
    } else {
        ((1.0 + cos_w0) / 2.0, -(1.0 + cos_w0), (1.0 + cos_w0) / 2.0)
    };
    (
        b0 / a0,
        b1 / a0,
        b2 / a0,
        -2.0 * cos_w0 / a0,
        (1.0 - alpha) / a0,
    )
}

/// 逐样本前馈压缩器，带启动/释放平滑。
struct Compressor {
    threshold_db: f32,
    ratio: f32,
    attack: f32,
    release: f32,
    envelope: f32,
}

impl Compressor {
    fn new(sample_rate: f32, threshold_db: f32, ratio: f32) -> Self {
        Self {
            threshold_db,
            ratio,
            attack: 1.0 - (-1.0 / (sample_rate * COMPRESSOR_ATTACK_SECS)).exp(),
            release: 1.0 - (-1.0 / (sample_rate * COMPRESSOR_RELEASE_SECS)).exp(),
            envelope: 0.0,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let level = x.abs();
        let coefficient = if level > self.envelope {
            self.attack
        } else {
            self.release
        };
        self.envelope += (level - self.envelope) * coefficient;

        let envelope_db = 20.0 * self.envelope.max(1e-6).log10();
        if envelope_db <= self.threshold_db {
            return x;
        }
        let reduction_db = (self.threshold_db - envelope_db) * (1.0 - 1.0 / self.ratio);
        x * 10.0_f32.powf(reduction_db / 20.0)
    }
}

/// 确定性白噪。只用在这里给线路加底噪，不需要密码学质量。
struct XorShift(u32);

impl XorShift {
    fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::{TELEPHONY_RATE, TelephonyFilter};

    fn silence(samples: usize) -> Vec<u8> {
        vec![0_u8; samples * 2]
    }

    fn tone(samples: usize, frequency: f32, sample_rate: u32, amplitude: f32) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(samples * 2);
        for index in 0..samples {
            let phase = 2.0 * std::f32::consts::PI * frequency * index as f32 / sample_rate as f32;
            let value = (phase.sin() * amplitude * 32_767.0) as i16;
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        pcm
    }

    fn peak(pcm: &[u8]) -> i16 {
        pcm.chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .map(i16::checked_abs)
            .map(|value| value.unwrap_or(i16::MAX))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn resamples_to_telephony_rate() {
        for input_rate in [16_000, 24_000, 48_000] {
            let mut filter = TelephonyFilter::new(input_rate);
            // 1 秒输入。
            let out = filter.process(&silence(input_rate as usize));
            let expected = TELEPHONY_RATE as usize * 2;
            assert!(
                (out.len() as isize - expected as isize).abs() <= 4,
                "{input_rate} Hz 输入 1 秒应输出约 {expected} 字节，实际 {}",
                out.len()
            );
        }
    }

    #[test]
    fn eight_k_input_passes_through() {
        let mut filter = TelephonyFilter::new(TELEPHONY_RATE);
        let input = silence(800);
        assert_eq!(filter.process(&input).len(), input.len());
    }

    #[test]
    fn silence_keeps_a_noise_floor() {
        let mut filter = TelephonyFilter::new(24_000);
        // 先跑一段把滤波器带入稳态。
        let _ = filter.process(&silence(24_000));
        let out = filter.process(&silence(24_000));
        let peak = peak(&out);
        assert!(peak > 0, "静音输入也应有线路底噪");
        assert!(peak < 2_000, "底噪不该盖过语音，实际峰值 {peak}");
    }

    #[test]
    fn dc_offset_is_blocked() {
        let mut filter = TelephonyFilter::new(24_000);
        let mut dc = Vec::new();
        for _ in 0..24_000 {
            dc.extend_from_slice(&(16_000_i16).to_le_bytes());
        }
        // 前 1 秒让 DC 阻断与高通稳定，再看后 1 秒。
        let _ = filter.process(&dc);
        let out = filter.process(&dc);
        let tail = &out[out.len() / 2..];
        assert!(peak(tail) < 1_500, "直流分量应被阻断，实际 {}", peak(tail));
    }

    #[test]
    fn full_scale_tone_never_clips() {
        let mut filter = TelephonyFilter::new(24_000);
        let input = tone(24_000, 440.0, 24_000, 1.0);
        let out = filter.process(&input);
        // 压缩 + tanh 之后，满幅正弦不会被原样放大；`i16` 已经保证不越界，
        // 这里要盯的是「峰值没有被推到满刻度的边缘」。
        assert!(peak(&out) < 32_767);
    }

    #[test]
    fn block_boundaries_do_not_restart_the_filters() {
        let mut whole = TelephonyFilter::new(24_000);
        let input = tone(4_800, 500.0, 24_000, 0.5);
        let expected = whole.process(&input);

        let mut chunked = TelephonyFilter::new(24_000);
        let mut actual = Vec::new();
        for chunk in input.chunks(480) {
            actual.extend_from_slice(&chunked.process(chunk));
        }
        assert_eq!(actual, expected, "分块处理应与整块处理逐样本一致");
    }

    #[test]
    fn bandpass_keeps_the_voice_band_and_cuts_highs() {
        let in_band = {
            let mut filter = TelephonyFilter::new(24_000);
            filter.process(&tone(4_800, 1_000.0, 24_000, 0.5))
        };
        let out_of_band = {
            let mut filter = TelephonyFilter::new(24_000);
            filter.process(&tone(4_800, 5_000.0, 24_000, 0.5))
        };
        assert!(peak(&in_band) > 8_000, "1 kHz 在通带内应基本保留");
        assert!(
            peak(&out_of_band) < peak(&in_band) / 2,
            "5 kHz 应被抗混叠低通压掉：{} vs {}",
            peak(&out_of_band),
            peak(&in_band)
        );
    }
}
