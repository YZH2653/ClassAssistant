// 真实麦克风采集（cpal，Windows 走 WASAPI）
//
// 建流策略（#3）：
//   a) 设备支持范围含 16000Hz → 直接以 16kHz 建流（整条链路免重采样，同率直通）
//   b) 否则默认配置 + 抗混叠重采样回退（rubato 低通，替换旧线性插值）
// 回调内复用 scratch 缓冲与帧载荷回收池（#4 / C5），队列满丢帧时累计丢帧毫秒随帧带给消费端（#5）。
use std::sync::mpsc as std_mpsc;

use tokio::sync::mpsc::{error::TrySendError, Sender};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SampleRate, StreamConfig};

use super::resample::AntiAliasResampler;
use super::{apply_auto_gain, AudioCapture, AudioError, AudioFrame, CaptureHandle, CaptureOptions};

// 目标采样率（下游 ASR 约定 16kHz 单声道 s16le）
const TARGET_RATE: u32 = 16000;

pub struct CpalCapture;

// 采集句柄：音频线程持有流，本句柄只发停止信号
struct CpalHandle {
    stop_tx: Option<std_mpsc::Sender<()>>,
}

impl CaptureHandle for CpalHandle {
    fn stop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
    }
}

impl AudioCapture for CpalCapture {
    fn name(&self) -> &'static str {
        "cpal"
    }

    fn start(
        &self,
        tx: Sender<AudioFrame>,
        options: &CaptureOptions,
    ) -> Result<Box<dyn CaptureHandle>, AudioError> {
        let options = options.clone();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let (stop_tx, stop_rx) = std_mpsc::channel();
        std::thread::spawn(move || run_capture(tx, stop_rx, ready_tx, options));
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Box::new(CpalHandle {
                stop_tx: Some(stop_tx),
            })),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(AudioError("音频线程异常退出".to_string())),
        }
    }
}

// 专用线程：建流（Stream 不跨线程）→ 通知就绪 → 等停止
fn run_capture(
    tx: Sender<AudioFrame>,
    stop_rx: std_mpsc::Receiver<()>,
    ready_tx: std_mpsc::Sender<Result<(), AudioError>>,
    options: CaptureOptions,
) {
    match build_stream(tx, &options) {
        Ok(stream) => {
            if let Err(err) = stream.play() {
                let _ = ready_tx.send(Err(AudioError(format!("启动麦克风失败：{err}"))));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            let _ = stop_rx.recv();
            let _ = stream.pause();
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
        }
    }
}

// 列出可用输入设备名
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|devices| {
            devices
                .filter_map(|device| device.name().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

// 选输入设备：按名字找，找不到/未指定用系统默认
fn pick_device(name: Option<&str>) -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();
    if let Some(wanted) = name.map(str::trim).filter(|n| !n.is_empty()) {
        if let Ok(devices) = host.input_devices() {
            for device in devices {
                if device.name().map(|n| n == wanted).unwrap_or(false) {
                    return Ok(device);
                }
            }
        }
        return Err(AudioError(format!("找不到输入设备：{wanted}")));
    }
    host.default_input_device()
        .ok_or_else(|| AudioError("找不到麦克风设备，请检查系统声音设置".to_string()))
}

// 建流：优先 16kHz 直采（免重采样），否则默认配置 + 抗混叠重采样
fn build_stream(
    tx: Sender<AudioFrame>,
    options: &CaptureOptions,
) -> Result<cpal::Stream, AudioError> {
    let device = pick_device(options.device_name.as_deref())?;

    // a) 枚举支持配置：存在包含 16000Hz 的范围 → 直接 16kHz 建流
    if let Some((format, config, channels)) = pick_16k_config(&device) {
        let probe = build_with_format(
            &device,
            format,
            &config,
            TARGET_RATE,
            channels,
            tx.clone(),
            options,
        );
        match probe {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                // 个别驱动声明支持却建流失败 → 回退默认配置 + 重采样
                log::warn!("16kHz 直采建流失败，回退默认采样率：{err}");
            }
        }
    }

    // b) 默认配置 + 抗混叠重采样回退
    let supported = device
        .default_input_config()
        .map_err(|e| AudioError(format!("读取麦克风配置失败：{e}")))?;
    let input_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: StreamConfig = supported.config();
    build_with_format(
        &device,
        supported.sample_format(),
        &config,
        input_rate,
        channels,
        tx,
        options,
    )
}

// 找一个包含 16000Hz 的支持范围（返回格式、16k 配置、声道数）
fn pick_16k_config(
    device: &cpal::Device,
) -> Option<(SampleFormat, StreamConfig, usize)> {
    let ranges = device.supported_input_configs().ok()?;
    for range in ranges {
        if range.min_sample_rate().0 <= TARGET_RATE && TARGET_RATE <= range.max_sample_rate().0 {
            let supported = range.with_sample_rate(SampleRate(TARGET_RATE));
            return Some((
                supported.sample_format(),
                supported.config(),
                supported.channels() as usize,
            ));
        }
    }
    None
}

// 按指定配置建流，回调里经 FrameProcessor 转成 16kHz 单声道 s16le
fn build_with_format(
    device: &cpal::Device,
    format: SampleFormat,
    config: &StreamConfig,
    input_rate: u32,
    channels: usize,
    tx: Sender<AudioFrame>,
    options: &CaptureOptions,
) -> Result<cpal::Stream, AudioError> {
    if !matches!(
        format,
        SampleFormat::F32
            | SampleFormat::I16
            | SampleFormat::U16
            | SampleFormat::I32
            | SampleFormat::U32
            | SampleFormat::F64
    ) {
        return Err(AudioError(format!("暂不支持的音频格式：{format:?}")));
    }

    let auto_gain = options.auto_gain;
    // 流错误（#12）：打包后无控制台，eprintln 无人可见，必须进文件日志
    let err_fn = |err: cpal::StreamError| log::error!("音频流错误：{err}");

    let built = match format {
        SampleFormat::F32 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[f32], _| proc.push_f32(data),
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[i16], _| proc.push_i16(data),
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[u16], _| proc.push_u16(data),
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[i32], _| proc.push_i32(data),
                err_fn,
                None,
            )
        }
        SampleFormat::U32 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[u32], _| proc.push_u32(data),
                err_fn,
                None,
            )
        }
        SampleFormat::F64 => {
            let mut proc = FrameProcessor::new(tx, channels, input_rate, auto_gain)?;
            device.build_input_stream(
                config,
                move |data: &[f64], _| proc.push_f64(data),
                err_fn,
                None,
            )
        }
        other => unreachable!("已在前面过滤不支持的格式：{other:?}"),
    };
    built.map_err(|e| AudioError(format!("打开麦克风失败：{e}")))
}

// f32 → s16 量化（与 to_mono_s16 同一实现，保证直通等价）
fn quantize_s16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

// 多声道 f32 → 单声道 f32（借用缓冲版，热路径用，消除每帧分配）
fn to_mono_f32_into(samples: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 0 {
        return;
    }
    out.extend(
        samples
            .chunks(channels)
            .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32),
    );
}

// 多声道 f32 → 单声道 s16（纯函数，保留原签名给测试用）
pub fn to_mono_s16(samples: &[f32], channels: usize) -> Vec<i16> {
    let mut mono = Vec::new();
    to_mono_f32_into(samples, channels, &mut mono);
    mono.into_iter().map(quantize_s16).collect()
}

// 帧处理器：回调闭包持有，跨回调复用（缓冲复用 + 重采样状态 + 丢帧统计）
struct FrameProcessor {
    tx: Sender<AudioFrame>,
    channels: usize,
    auto_gain: bool,
    // 重采样器（None = 同率直通快路径）
    resampler: Option<AntiAliasResampler>,
    // 时间轴（输出毫秒）
    tick: u64,
    // 累计丢帧毫秒（队列满丢弃的音频时长，随帧带给消费端）
    dropped_total_ms: u64,
    // ---- 可复用 scratch 缓冲（clear+extend，消除实时回调每帧堆分配）----
    floats: Vec<f32>,    // 交错 f32 转换暂存
    mono: Vec<f32>,      // 单声道 f32
    resampled: Vec<f32>, // 重采样输出暂存
    mono_s16: Vec<i16>,  // 量化输出暂存
}

impl FrameProcessor {
    fn new(
        tx: Sender<AudioFrame>,
        channels: usize,
        input_rate: u32,
        auto_gain: bool,
    ) -> Result<Self, AudioError> {
        let resampler = if input_rate == TARGET_RATE {
            None
        } else {
            Some(AntiAliasResampler::new(input_rate, TARGET_RATE)?)
        };
        Ok(Self {
            tx,
            channels,
            auto_gain,
            resampler,
            tick: 0,
            dropped_total_ms: 0,
            floats: Vec::new(),
            mono: Vec::new(),
            resampled: Vec::new(),
            mono_s16: Vec::new(),
        })
    }

    fn push_f32(&mut self, interleaved: &[f32]) {
        self.floats.clear();
        self.floats.extend_from_slice(interleaved);
        self.finish();
    }

    fn push_i16(&mut self, interleaved: &[i16]) {
        self.floats.clear();
        self.floats
            .extend(interleaved.iter().map(|&s| s as f32 / i16::MAX as f32));
        self.finish();
    }

    fn push_u16(&mut self, interleaved: &[u16]) {
        self.floats.clear();
        self.floats
            .extend(interleaved.iter().map(|&s| (s as f32 - 32768.0) / 32768.0));
        self.finish();
    }

    fn push_i32(&mut self, interleaved: &[i32]) {
        self.floats.clear();
        self.floats
            .extend(interleaved.iter().map(|&s| s as f32 / i32::MAX as f32));
        self.finish();
    }

    fn push_u32(&mut self, interleaved: &[u32]) {
        self.floats.clear();
        self.floats.extend(
            interleaved
                .iter()
                .map(|&s| (s as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32),
        );
        self.finish();
    }

    fn push_f64(&mut self, interleaved: &[f64]) {
        self.floats.clear();
        self.floats.extend(interleaved.iter().map(|&s| s as f32));
        self.finish();
    }

    // 声道合并 → 抗混叠重采样（同率直通跳过）→ 量化/增益 → 打包送帧
    fn finish(&mut self) {
        to_mono_f32_into(&self.floats, self.channels, &mut self.mono);
        self.mono_s16.clear();
        if let Some(resampler) = &mut self.resampler {
            self.resampled.clear();
            resampler.process(&self.mono, &mut self.resampled);
            self.mono_s16
                .extend(self.resampled.iter().map(|&v| quantize_s16(v)));
        } else {
            self.mono_s16.extend(self.mono.iter().map(|&v| quantize_s16(v)));
        }
        if self.mono_s16.is_empty() {
            return;
        }
        if self.auto_gain {
            apply_auto_gain(&mut self.mono_s16);
        }

        // 打包 s16le：载荷缓冲从回收池取用（池空才 malloc），帧被消费端 drop 后归还复用（#4 / C5）
        let mut pcm = super::take_payload();
        pcm.clear();
        pcm.reserve(self.mono_s16.len() * 2);
        for sample in &self.mono_s16 {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }

        let duration_ms = self.mono_s16.len() as u64 * 1000 / TARGET_RATE as u64;
        let frame = AudioFrame {
            pcm_s16le: pcm,
            sample_rate: TARGET_RATE,
            channels: 1,
            captured_at_ms: self.tick,
            dropped_total_ms: self.dropped_total_ms,
        };
        self.tick += duration_ms;
        // 实时回调绝不能阻塞：try_send 非阻塞，满/关都丢帧；帧 drop 时载荷缓冲自动归还回收池
        match self.tx.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(frame) | TrySendError::Closed(frame)) => {
                // 队列满丢帧：累计丢帧时长（后续帧携带该累计值）；drop(frame) 归还载荷缓冲
                self.dropped_total_ms += duration_ms;
                drop(frame);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_is_averaged_to_mono() {
        let samples = [0.5f32, -0.5, 1.0, 1.0];
        let mono = to_mono_s16(&samples, 2);
        assert_eq!(mono.len(), 2);
        assert_eq!(mono[0], 0);
        assert_eq!(mono[1], i16::MAX);
    }

    #[test]
    fn mono_conversion_handles_zero_channels() {
        assert!(to_mono_s16(&[0.1], 0).is_empty());
    }

    #[test]
    fn mono_into_matches_pure_version() {
        let samples: Vec<f32> = (0..100).map(|i| i as f32 / 50.0 - 1.0).collect();
        let mut mono = Vec::new();
        to_mono_f32_into(&samples, 2, &mut mono);
        let pure = to_mono_s16(&samples, 2);
        assert_eq!(mono.len(), pure.len());
        for (m, p) in mono.iter().zip(&pure) {
            assert_eq!(quantize_s16(*m), *p);
        }
    }

    // 同率直通：16kHz 输入逐样本等价于 to_mono_s16（#3a 免重采样链路）
    #[test]
    fn same_rate_frames_pass_through_unchanged() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut proc = FrameProcessor::new(tx, 1, TARGET_RATE, false).unwrap();
        let samples: Vec<f32> = (0..160).map(|i| (i as f32 / 80.0 - 1.0) * 0.5).collect();
        proc.push_f32(&samples);

        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.sample_rate, TARGET_RATE);
        assert_eq!(frame.channels, 1);
        assert_eq!(frame.captured_at_ms, 0);
        assert_eq!(frame.dropped_total_ms, 0);
        let expect = to_mono_s16(&samples, 1);
        let got: Vec<i16> = frame
            .pcm_s16le
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, expect);
    }

    // 时间轴随输出毫秒推进
    #[test]
    fn frame_tick_advances_with_output_ms() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut proc = FrameProcessor::new(tx, 1, TARGET_RATE, false).unwrap();
        for _ in 0..3 {
            proc.push_f32(&vec![0.1f32; 160]); // 10ms@16k
        }
        let ticks: Vec<u64> = (0..3)
            .map(|_| rx.try_recv().unwrap().captured_at_ms)
            .collect();
        assert_eq!(ticks, vec![0, 10, 20]);
    }

    // 队列满丢帧：累计丢帧毫秒随后续帧带给消费端（#5）
    #[test]
    fn dropped_frames_accumulate_ms_on_later_frames() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut proc = FrameProcessor::new(tx, 1, TARGET_RATE, false).unwrap();
        proc.push_f32(&vec![0.2f32; 160]); // 入队成功
        proc.push_f32(&vec![0.2f32; 160]); // 队列满 → 丢 10ms
        proc.push_f32(&vec![0.2f32; 160]); // 队列满 → 再丢 10ms

        let first = rx.try_recv().unwrap();
        assert_eq!(first.dropped_total_ms, 0, "首帧尚未发生丢帧");

        proc.push_f32(&vec![0.2f32; 160]); // 取走一帧后入队成功，携带累计 20ms
        let second = rx.try_recv().unwrap();
        assert_eq!(second.dropped_total_ms, 20);
    }

    // 48kHz 回调经重采样产出 16kHz 帧（长度比 + 抗混叠链路冒烟）
    #[test]
    fn resampled_frames_are_16k_mono() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let mut proc = FrameProcessor::new(tx, 1, 48000, false).unwrap();
        let samples: Vec<f32> = (0..4800)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();
        for chunk in samples.chunks(480) {
            proc.push_f32(chunk);
        }
        let mut total = 0usize;
        for _ in 0..10 {
            let frame = rx.try_recv().unwrap();
            assert_eq!(frame.sample_rate, TARGET_RATE);
            total += frame.pcm_s16le.len() / 2;
        }
        assert_eq!(total, 1600, "4800@48k 应重采样为 1600@16k");
    }

    // 帧载荷回收（#4 / C5）：帧 drop 归还缓冲后，下一帧复用同一块内存（重试抵让并行测试的偶然竞争）
    #[test]
    fn payload_buffer_is_recycled_after_frame_drop() {
        let mut recycled = false;
        for _ in 0..8 {
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut proc = FrameProcessor::new(tx, 1, TARGET_RATE, false).unwrap();
            proc.push_f32(&vec![0.2f32; 160]);
            let frame = rx.try_recv().unwrap();
            let ptr = frame.pcm_s16le.as_ptr();
            drop(frame); // 消费端归还载荷缓冲
            proc.push_f32(&vec![0.2f32; 160]);
            let again = rx.try_recv().unwrap();
            if again.pcm_s16le.as_ptr() == ptr {
                recycled = true;
                break;
            }
        }
        assert!(recycled, "drop 后的载荷缓冲应回收复用，不应每帧重新分配");
    }

    // try_send 失败丢帧时载荷缓冲同样归还回收池，后续帧继续复用
    #[test]
    fn dropped_frame_payload_returns_to_pool() {
        let mut recycled = false;
        for _ in 0..8 {
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let mut proc = FrameProcessor::new(tx, 1, TARGET_RATE, false).unwrap();
            proc.push_f32(&vec![0.2f32; 160]); // 入队成功
            proc.push_f32(&vec![0.2f32; 160]); // 队列满 → 丢帧，载荷归还回收池
            let first = rx.try_recv().unwrap();
            let ptr = first.pcm_s16le.as_ptr();
            drop(first); // 归还第一帧载荷
            proc.push_f32(&vec![0.2f32; 160]); // 复用回收池里的载荷
            let third = rx.try_recv().unwrap();
            if third.pcm_s16le.as_ptr() == ptr {
                recycled = true;
                break;
            }
        }
        assert!(recycled, "丢帧/消费归还后的载荷缓冲应被后续帧复用");
    }
}
