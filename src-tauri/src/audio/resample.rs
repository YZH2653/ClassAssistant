// 重采样：目标 16kHz（下游 ASR 约定）
//
// #3 抗混叠：降采样前必须低通，否则 8kHz 以上高频会折叠回人声频段（辅音 s/sh/f/x/c 变模糊）。
// 新实现用 rubato FftFixedIn（频域低通 + 重采样，Blackman-Harris 窗 sinc 抗混叠滤波），
// 状态跨回调保持；旧线性插值（无抗混叠）保留为对照与测试基线。
use rubato::{FftFixedIn, Resampler};

use super::AudioError;

/// 抗混叠重采样器（状态跨回调保持，勿每帧重建）。
///
/// 输入按 [`AntiAliasResampler::chunk_in`] 帧为一块处理（≈10ms 且为 fs/gcd 的整数倍，
/// 每块输出长度恒定）；不足一块的余量留在暂存区，随后续输入继续处理。
pub struct AntiAliasResampler {
    inner: FftFixedIn<f32>,
    // 每块输入帧数（input_frames_next）
    chunk_in: usize,
    // 输入暂存（凑满一块再交给 rubato）
    stage: Vec<f32>,
    // 一块输出暂存（单声道）
    buf_out: Vec<f32>,
}

impl AntiAliasResampler {
    /// 创建 48k/44.1k/… → 16k（或任意比率）的抗混叠重采样器。
    pub fn new(from_rate: u32, to_rate: u32) -> Result<Self, AudioError> {
        if from_rate == 0 || to_rate == 0 {
            return Err(AudioError("采样率必须大于 0".to_string()));
        }
        let chunk_in = pick_chunk_size(from_rate, to_rate);
        let inner = FftFixedIn::<f32>::new(
            from_rate as usize,
            to_rate as usize,
            chunk_in,
            1,
            1,
        )
        .map_err(|e| AudioError(format!("创建重采样器失败：{e}")))?;
        let buf_out = vec![0.0f32; inner.output_frames_max()];
        Ok(Self {
            inner,
            chunk_in,
            stage: Vec::new(),
            buf_out,
        })
    }

    /// 流式处理：输入任意长度，输出追加到 `out`（透明追加，不清空调用方缓冲）。
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.stage.extend_from_slice(input);
        while self.stage.len() >= self.chunk_in {
            let chunk = &self.stage[..self.chunk_in];
            let mut out_slices = [self.buf_out.as_mut_slice()];
            let produced = match self
                .inner
                .process_into_buffer(&[chunk], &mut out_slices, None)
            {
                Ok((_, n)) => n,
                // 缓冲区尺寸在构造时已按 output_frames_max 预留，不应失败；
                // 失败则丢弃本块，避免实时线程 panic
                Err(_) => {
                    self.stage.drain(..self.chunk_in);
                    continue;
                }
            };
            self.stage.drain(..self.chunk_in);
            out.extend_from_slice(&self.buf_out[..produced]);
        }
    }

    /// 输出流相对输入的固有延迟（输出帧数）；流式场景保持恒定延迟即可，无需裁剪。
    #[allow(dead_code)]
    pub fn output_delay(&self) -> usize {
        self.inner.output_delay()
    }
}

// 每块输入帧数：≈10ms 且为 fs/gcd 的整数倍 → 每块输出长度恒定（无空转回调）
fn pick_chunk_size(from_rate: u32, to_rate: u32) -> usize {
    let unit = (from_rate / gcd(from_rate, to_rate)) as usize;
    let want = (from_rate / 100).max(1) as usize; // ≈10ms
    ((want + unit - 1) / unit).max(1) * unit
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// 旧线性插值重采样（无抗混叠滤波，仅作测试对照；热路径已由
/// [`AntiAliasResampler`] 与同率直通取代）。
pub fn resample_linear(input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = (input.len() as u64 * to_rate as u64 / from_rate as u64).max(1) as usize;
    let step = from_rate as f64 / to_rate as f64;
    let mut out = Vec::with_capacity(out_len);
    for index in 0..out_len {
        let pos = index as f64 * step;
        let low = pos.floor() as usize;
        let frac = pos - low as f64;
        let first = input.get(low).copied().unwrap_or(0) as f64;
        let second = input.get(low + 1).copied().unwrap_or(first as i16) as f64;
        out.push((first + (second - first) * frac).round() as i16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_keeps_length_ratio() {
        let input: Vec<i16> = (0..480).map(|i| (i % 100) as i16).collect();
        let out = resample_linear(&input, 48000, 16000);
        assert_eq!(out.len(), 160);
    }

    #[test]
    fn resample_is_identity_for_same_rate() {
        let input = vec![1i16, 2, 3];
        assert_eq!(resample_linear(&input, 16000, 16000), input);
    }

    #[test]
    fn new_resampler_keeps_length_ratio_48k() {
        // 50 块 × 480 样本 = 24000 样本（0.5s@48k）→ 8000 样本（0.5s@16k）
        let input: Vec<f32> = (0..24000)
            .map(|i| (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();
        let mut resampler = AntiAliasResampler::new(48000, 16000).unwrap();
        let mut out = Vec::new();
        resampler.process(&input, &mut out);
        assert_eq!(out.len(), input.len() / 3);
    }

    #[test]
    fn new_resampler_keeps_length_ratio_44k1() {
        // 100 块 × 441 样本 = 44100 样本（1s@44.1k）→ 16000 样本（1s@16k）
        let input: Vec<f32> = (0..44100)
            .map(|i| (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 44100.0).sin() * 0.5)
            .collect();
        let mut resampler = AntiAliasResampler::new(44100, 16000).unwrap();
        let mut out = Vec::new();
        resampler.process(&input, &mut out);
        assert_eq!(out.len(), 16000);
    }

    #[test]
    fn new_resampler_buffers_partial_chunks() {
        let mut resampler = AntiAliasResampler::new(48000, 16000).unwrap();
        let mut out = Vec::new();
        // 500 = 480 + 20：只出第一块
        resampler.process(&vec![0.1f32; 500], &mut out);
        assert_eq!(out.len(), 160);
        // 再喂 460 → 暂存区凑满第二块
        resampler.process(&vec![0.1f32; 460], &mut out);
        assert_eq!(out.len(), 320);
    }

    // ---- 抗混叠验证（#3）----
    //
    // 采样理论：48k→16k 降采样时 8kHz 以上频率折叠回输出频谱。
    // 13kHz 单音折叠到 3kHz（人声带内），9kHz 单音折叠到 7kHz。
    // 线性插值无低通 → 折叠原样进入输出；rubato 低通 → 折叠被压制。

    // 构造 48kHz 采样的单音（f32 与 i16 两版，幅度 0.8）
    fn tone_48k(freq: f32, len: usize) -> (Vec<f32>, Vec<i16>) {
        let f32s: Vec<f32> = (0..len)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / 48000.0).sin() * 0.8)
            .collect();
        let i16s: Vec<i16> = f32s
            .iter()
            .map(|&v| (v * i16::MAX as f32) as i16)
            .collect();
        (f32s, i16s)
    }

    fn resample_new(input: &[f32]) -> Vec<f32> {
        let mut resampler = AntiAliasResampler::new(48000, 16000).unwrap();
        let mut out = Vec::new();
        resampler.process(input, &mut out);
        out
    }

    fn resample_old(input: &[i16]) -> Vec<f32> {
        resample_linear(input, 48000, 16000)
            .iter()
            .map(|&s| s as f32 / i16::MAX as f32)
            .collect()
    }

    // Hann 窗 Goertzel：估计单频幅度（窗抑制非整周期泄漏）
    fn goertzel_amp(samples: &[f32], rate: u32, freq: f32) -> f32 {
        let n = samples.len();
        if n == 0 {
            return 0.0;
        }
        let omega = 2.0 * std::f32::consts::PI * freq / rate as f32;
        let coeff = 2.0 * omega.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for (i, &x) in samples.iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos();
            let s0 = x * w + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
        // Hann 相干增益 0.5 → 幅度 = 2|X| / (N·0.5) = 4|X| / N
        4.0 * power.sqrt() / n as f32
    }

    // 频带能量（100Hz 栅格上各单频幅度平方和）
    fn band_power(samples: &[f32], rate: u32, lo_hz: f32, hi_hz: f32) -> f32 {
        let mut acc = 0.0f32;
        let mut f = lo_hz;
        while f <= hi_hz {
            let amp = goertzel_amp(samples, rate, f);
            acc += amp * amp;
            f += 100.0;
        }
        acc
    }

    #[test]
    fn alias_folded_into_voice_band_is_suppressed() {
        // 13kHz 单音（高于奈奎斯特折叠点）折叠进人声带 3kHz：
        // 新实现在人声带（0-4kHz）内的能量必须显著低于线性重采样
        let (input, input_i16) = tone_48k(13000.0, 24000);
        let old_out = resample_old(&input_i16);
        let new_out = resample_new(&input);

        let old_voice = band_power(&old_out, 16000, 0.0, 4000.0);
        let new_voice = band_power(&new_out, 16000, 0.0, 4000.0);
        // 线性版本混叠满幅进入人声带（幅度 ≈0.8 的 3kHz 单音）
        assert!(
            old_voice > 0.2,
            "线性重采样应把 13kHz 折叠进人声带，实际能量 {old_voice}"
        );
        // 新实现压制 ≥20 倍（实际约 60dB 以上）
        assert!(
            new_voice < old_voice * 0.05,
            "抗混叠失败：人声带能量 new={new_voice} old={old_voice}"
        );
    }

    #[test]
    fn nine_khz_tone_no_longer_folds_back() {
        // 审查文档指定的 9kHz 单音：48k→16k 时折叠到 7kHz（带外），
        // 断言该混叠被压制，且带内（0-4kHz）不残留折叠能量
        let (input, input_i16) = tone_48k(9000.0, 24000);
        let old_out = resample_old(&input_i16);
        let new_out = resample_new(&input);

        let old_alias = goertzel_amp(&old_out, 16000, 7000.0);
        let new_alias = goertzel_amp(&new_out, 16000, 7000.0);
        assert!(
            old_alias > 0.4,
            "线性重采样应产生 7kHz 折叠音，实际幅度 {old_alias}"
        );
        assert!(
            new_alias < old_alias * 0.05,
            "9kHz 折叠未被压制：new={new_alias} old={old_alias}"
        );
        // 人声带内无折叠残留（显著低于线性版本的混叠总能量）
        let new_voice = band_power(&new_out, 16000, 0.0, 4000.0);
        assert!(
            new_voice < old_alias * old_alias * 0.01,
            "人声带残留折叠能量：{new_voice}"
        );
    }

    #[test]
    fn voice_band_tone_passes_through() {
        // 1kHz 单音在人声带内：新实现必须原样通过（不是一刀切静音）
        let (input, input_i16) = tone_48k(1000.0, 24000);
        let old_out = resample_old(&input_i16);
        let new_out = resample_new(&input);

        let old_amp = goertzel_amp(&old_out, 16000, 1000.0);
        let new_amp = goertzel_amp(&new_out, 16000, 1000.0);
        assert!(old_amp > 0.4, "基线幅度异常：{old_amp}");
        assert!(
            (new_amp - old_amp).abs() < old_amp * 0.1,
            "人声带信号失真：new={new_amp} old={old_amp}"
        );
    }
}
