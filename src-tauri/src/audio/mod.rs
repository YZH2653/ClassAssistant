// 音频采集抽象
pub mod cpal_capture;
pub mod resample;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;

// 音频错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioError(pub String);

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// 音频帧（16kHz / 单声道 / s16le）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    pub pcm_s16le: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub captured_at_ms: u64,
    // 采集侧累计丢帧毫秒（队列满丢弃的音频时长，随帧带给消费端做丢帧告警）
    pub dropped_total_ms: u64,
}

// ---- 帧载荷回收池（#4 / C5）----
// 「打包字节流」的 Vec 随帧转移给消费端，若不回收则音频回调每帧都要重新 malloc。
// 消费端 drop 帧时由 Drop 把载荷缓冲归还池中，采集回调取出复用——常态路径零堆分配。
// 取/还均用 try_lock：锁被占用时退回系统分配/回收，实时音频线程绝不阻塞。
const PAYLOAD_POOL_CAP: usize = 32;

fn payload_pool() -> &'static std::sync::Mutex<Vec<Vec<u8>>> {
    static POOL: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());
    &POOL
}

// 取一块载荷缓冲（池空则新分配）
pub(crate) fn take_payload() -> Vec<u8> {
    payload_pool()
        .try_lock()
        .ok()
        .and_then(|mut pool| pool.pop())
        .unwrap_or_default()
}

// 归还载荷缓冲：空缓冲（无堆分配）直接放行；池满则交给系统回收
fn return_payload(mut buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    buf.clear();
    if let Ok(mut pool) = payload_pool().try_lock() {
        if pool.len() < PAYLOAD_POOL_CAP {
            pool.push(buf);
        }
    }
}

impl Drop for AudioFrame {
    fn drop(&mut self) {
        return_payload(std::mem::take(&mut self.pcm_s16le));
    }
}

// 采集句柄
pub trait CaptureHandle: Send {
    fn stop(&mut self);
}

// 采集选项
#[derive(Debug, Clone, Default)]
pub struct CaptureOptions {
    // 输入设备名（None = 系统默认）
    pub device_name: Option<String>,
    // 音量过低时自动增益
    pub auto_gain: bool,
}

// 音频采集器
// 帧通道为 tokio 有界通道（#11 事件驱动）：采集线程只允许 try_send 非阻塞投递，
// 严禁 blocking_send/block_on——实时音频线程绝不能阻塞
pub trait AudioCapture: Send + Sync {
    fn name(&self) -> &'static str;
    fn start(
        &self,
        tx: mpsc::Sender<AudioFrame>,
        options: &CaptureOptions,
    ) -> Result<Box<dyn CaptureHandle>, AudioError>;
}

// 计算 s16le 音频的峰值（0.0 ~ 1.0）
pub fn peak_of_pcm(pcm: &[u8]) -> f32 {
    let mut peak: i32 = 0;
    for chunk in pcm.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]).unsigned_abs() as i32;
        if sample > peak {
            peak = sample;
        }
    }
    peak as f32 / i16::MAX as f32
}

// 峰值过低时提升增益（只升不降，最多 10 倍）
pub fn apply_auto_gain(samples: &mut [i16]) {
    let peak = samples
        .iter()
        .map(|s| s.unsigned_abs() as u32)
        .max()
        .unwrap_or(0) as f32
        / i16::MAX as f32;
    if peak < 0.1 {
        let gain = (0.3 / peak.max(1e-4)).clamp(1.0, 10.0);
        for sample in samples.iter_mut() {
            *sample = ((*sample as f32 * gain).clamp(-32767.0, 32767.0)) as i16;
        }
    }
}

// （原始音频落盘功能已按需求移除）

// Mock 采集器（正弦波）
pub struct MockAudioCapture {
    pub frame_interval_ms: u64,
}

impl Default for MockAudioCapture {
    fn default() -> Self {
        Self {
            frame_interval_ms: 20,
        }
    }
}

struct MockCaptureHandle {
    stop: Arc<AtomicBool>,
}

impl CaptureHandle for MockCaptureHandle {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl AudioCapture for MockAudioCapture {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn start(
        &self,
        tx: mpsc::Sender<AudioFrame>,
        _options: &CaptureOptions,
    ) -> Result<Box<dyn CaptureHandle>, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let interval = self.frame_interval_ms.max(1);
        std::thread::spawn(move || {
            let samples_per_frame = 16000 * interval / 1000;
            let mut phase = 0.0f32;
            let mut tick = 0u64;
            while !stop_flag.load(Ordering::SeqCst) {
                let mut pcm = Vec::with_capacity(samples_per_frame as usize * 2);
                for _ in 0..samples_per_frame {
                    let value = (phase.sin() * 3000.0) as i16;
                    pcm.extend_from_slice(&value.to_le_bytes());
                    phase += 2.0 * std::f32::consts::PI * 440.0 / 16000.0;
                }
                let frame = AudioFrame {
                    pcm_s16le: pcm,
                    sample_rate: 16000,
                    channels: 1,
                    captured_at_ms: tick * interval,
                    dropped_total_ms: 0,
                };
                tick += 1;
                // 与 cpal 回调同纪律：try_send 非阻塞，队列满丢帧、通道关退出
                match tx.try_send(frame) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
                std::thread::sleep(std::time::Duration::from_millis(interval));
            }
        });
        Ok(Box::new(MockCaptureHandle { stop }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn mock_capture_produces_frames() {
        let capture = MockAudioCapture {
            frame_interval_ms: 5,
        };
        let (tx, mut rx) = mpsc::channel(8);
        let mut handle = capture.start(tx, &CaptureOptions::default()).unwrap();
        // tokio 通道没有 recv_timeout：按截止时间轮询 try_recv
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let frame = loop {
            match rx.try_recv() {
                Ok(frame) => break frame,
                Err(e) if std::time::Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("2 秒内未收到音频帧：{e:?}"),
            }
        };
        assert_eq!(frame.sample_rate, 16000);
        assert_eq!(frame.channels, 1);
        assert!(!frame.pcm_s16le.is_empty());
        handle.stop();
    }

    #[test]
    fn peak_is_computed_from_pcm() {
        let mut pcm = Vec::new();
        pcm.extend_from_slice(&1000i16.to_le_bytes());
        pcm.extend_from_slice(&i16::MAX.to_le_bytes());
        assert!((peak_of_pcm(&pcm) - 1.0).abs() < 0.001);
    }

    #[test]
    fn auto_gain_boosts_quiet_audio_only() {
        let mut quiet = vec![100i16, -100, 200, -200];
        apply_auto_gain(&mut quiet);
        assert!(quiet.iter().any(|s| s.unsigned_abs() > 1000));

        let mut loud = vec![20000i16, -20000];
        apply_auto_gain(&mut loud);
        assert_eq!(loud[0], 20000);
    }
}
