// 会话编排 actor：采集 → ASR → 落盘 → 总结
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};

use crate::audio::{AudioCapture, AudioFrame, CaptureHandle, CaptureOptions};
use crate::asr::{AsrConfig, AsrEvent, AsrProvider};
use crate::domain::events::{
    AppErrorEvent, AsrPartialEvent, AsrSegmentEvent, AudioLevelEvent, SessionStateEvent,
    SummaryProgressEvent, SummaryReadyEvent, UiEvent,
};
use crate::domain::session::{SessionDetail, SessionMeta, SessionSnapshot, SessionStatus};
use crate::domain::summary::{SummaryRequest, SummaryResult};
use crate::domain::transcript::Segment;
use crate::error::{redact_secrets, AppError, ErrorScope};
use crate::session::state::{SessionEvent, SessionStateMachine};
use crate::storage::{SessionPaths, SessionStore, StoreError};
use crate::summarizer::{SummaryError, SummarizerProvider};

// Provider 集合
pub struct Providers {
    pub capture: Arc<dyn AudioCapture>,
    pub asr: Arc<dyn AsrProvider>,
    pub summarizer: Arc<dyn SummarizerProvider>,
}

// 可热更新的 Provider 集合（设置页保存后替换）
pub type SharedProviders = Arc<std::sync::RwLock<Arc<Providers>>>;

// actor 命令
pub enum ManagerCmd {
    Start {
        title: Option<String>,
        options: CaptureOptions,
        resp: oneshot::Sender<Result<SessionDetail, AppError>>,
    },
    End {
        resp: oneshot::Sender<Result<SessionSnapshot, AppError>>,
    },
    Get {
        resp: oneshot::Sender<Option<SessionDetail>>,
    },
    Reset {
        resp: oneshot::Sender<Result<(), AppError>>,
    },
    Asr {
        session_id: String,
        event: AsrEvent,
    },
    // ASR 管线结束（此前事件已全部入队），触发定稿统计
    AsrDone {
        session_id: String,
    },
    // 下课后收尾兜底定时器（C2/T2）：gen 与当前等待代数不符的过期定时器忽略
    FinalizeTimeout {
        session_id: String,
        gen: u64,
    },
    Level {
        session_id: String,
        level: f32,
    },
    // 采集侧累计丢帧越过告警阈值（丢帧可见 #5）
    AudioDropped {
        session_id: String,
    },
    SummaryDone(Result<SummaryResult, SummaryError>),
}

// 会话编排句柄
pub struct SessionManager {
    tx: mpsc::Sender<ManagerCmd>,
}

impl SessionManager {
    // 创建句柄与 actor 循环（由调用方 spawn）
    pub fn create(
        providers: SharedProviders,
        store: Arc<dyn SessionStore>,
        sink: mpsc::UnboundedSender<UiEvent>,
    ) -> (Self, impl Future<Output = ()>) {
        let (tx, rx) = mpsc::channel(64);
        let actor = Actor {
            cmd_tx: tx.clone(),
            providers,
            store,
            sink,
            machine: SessionStateMachine::new(),
            ctx: None,
            segments: Vec::new(),
            summary: None,
        };
        (Self { tx }, actor.run(rx))
    }

    pub async fn start(
        &self,
        title: Option<String>,
        options: CaptureOptions,
    ) -> Result<SessionDetail, AppError> {
        let (resp, rx) = oneshot::channel();
        self.tx
            .send(ManagerCmd::Start {
                title,
                options,
                resp,
            })
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }

    pub async fn end(&self) -> Result<SessionSnapshot, AppError> {
        let (resp, rx) = oneshot::channel();
        self.tx
            .send(ManagerCmd::End { resp })
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }

    pub async fn get(&self) -> Option<SessionDetail> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(ManagerCmd::Get { resp }).await.ok()?;
        rx.await.ok()?
    }

    pub async fn reset(&self) -> Result<(), AppError> {
        let (resp, rx) = oneshot::channel();
        self.tx
            .send(ManagerCmd::Reset { resp })
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }
}

fn stopped() -> AppError {
    AppError::new(ErrorScope::Session, "会话服务已停止")
}

// 下课后收尾兜底窗口（C2/T2）：覆盖 MiMo 尾段一次完整 HTTP 转写（常见 4~8 秒）
// 与 FunASR 收尾链路预算；识别活动会顺延窗口，仅「持续静默」超窗才兜底定稿
const FINALIZE_FALLBACK: std::time::Duration = std::time::Duration::from_secs(8);

fn store_err(e: StoreError) -> AppError {
    AppError::new(ErrorScope::Storage, e.0)
}

// 单个会话的运行时上下文
struct SessionCtx {
    meta: SessionMeta,
    paths: SessionPaths,
    capture: Option<Box<dyn CaptureHandle>>,
    started: Instant,
    // ASR 管线是否已完全收尾（尾段事件已入队处理完）
    asr_done: bool,
    // 是否已定稿（统计/落盘/发起总结只做一次）
    finalized: bool,
    // 收尾兜底定时器代数（C2/T2）：识别活动会顺延窗口，旧代定时器一律忽略
    fallback_gen: u64,
}

struct Actor {
    cmd_tx: mpsc::Sender<ManagerCmd>,
    providers: SharedProviders,
    store: Arc<dyn SessionStore>,
    sink: mpsc::UnboundedSender<UiEvent>,
    machine: SessionStateMachine,
    ctx: Option<SessionCtx>,
    segments: Vec<Segment>,
    summary: Option<String>,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::Receiver<ManagerCmd>) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                ManagerCmd::Start {
                    title,
                    options,
                    resp,
                } => {
                    let _ = resp.send(self.handle_start(title, options).await);
                }
                ManagerCmd::End { resp } => {
                    let _ = resp.send(self.handle_end().await);
                }
                ManagerCmd::Get { resp } => {
                    let _ = resp.send(self.detail());
                }
                ManagerCmd::Reset { resp } => {
                    let _ = resp.send(self.handle_reset());
                }
                ManagerCmd::Asr { session_id, event } => self.handle_asr(session_id, event),
                ManagerCmd::AsrDone { session_id } => self.handle_asr_done(session_id),
                ManagerCmd::FinalizeTimeout { session_id, gen } => {
                    self.handle_finalize_timeout(session_id, gen)
                }
                ManagerCmd::Level { session_id, level } => self.handle_level(session_id, level),
                ManagerCmd::AudioDropped { session_id } => {
                    // 丢帧告警只属于对应会话（C1/T1）：旧会话滞后的告警不打扰新会话
                    let is_current = self
                        .ctx
                        .as_ref()
                        .map(|c| c.meta.id == session_id)
                        .unwrap_or(false);
                    if is_current {
                        self.emit_error(ErrorScope::Audio, "音频积压，可能丢失内容".to_string());
                    }
                }
                ManagerCmd::SummaryDone(result) => self.handle_summary(result),
            }
        }
    }

    fn emit(&self, event: UiEvent) {
        let _ = self.sink.send(event);
    }

    // 取当前 Provider 快照
    fn current_providers(&self) -> Result<Arc<Providers>, AppError> {
        self.providers
            .read()
            .map(|guard| guard.clone())
            .map_err(|e| AppError::new(ErrorScope::Session, e.to_string()))
    }

    fn emit_state(&self, status: SessionStatus, message: Option<String>) {
        let session_id = self.ctx.as_ref().map(|c| c.meta.id.clone());
        self.emit(UiEvent::State(SessionStateEvent {
            status,
            session_id,
            message,
        }));
    }

    async fn handle_start(
        &mut self,
        title: Option<String>,
        options: CaptureOptions,
    ) -> Result<SessionDetail, AppError> {
        self.machine.handle(SessionEvent::Start)?;
        let providers = self.current_providers()?;

        let now = chrono::Local::now();
        let id = format!(
            "{}_{:06x}",
            now.format("%Y-%m-%d_%H%M%S"),
            now.timestamp_subsec_nanos() & 0xff_ffff
        );
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("{} 课堂", now.format("%Y-%m-%d %H:%M")));
        let meta = SessionMeta {
            schema_version: 1,
            id: id.clone(),
            title,
            started_at: Some(now.to_rfc3339()),
            ended_at: None,
            duration_ms: 0,
            status: SessionStatus::Recording,
            asr_provider: providers.asr.name().to_string(),
            summarizer_provider: providers.summarizer.name().to_string(),
            sample_rate: 16000,
            channels: 1,
            segment_count: 0,
            word_count: 0,
            summary_generated_at: None,
            error: None,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            device: whoami(),
        };

        let paths = self.store.create(&meta).map_err(store_err)?;
        self.store
            .write_transcript_header(&id, &transcript_header(&meta))
            .map_err(store_err)?;

        self.segments.clear();
        self.summary = None;

        // 帧通道：tokio 有界通道（#11 事件驱动），采集线程 try_send 非阻塞投递，
        // 不再经 std 通道 + 中转线程搬运
        let (frame_tx, frame_rx) = mpsc::channel(256);
        let capture = match providers.capture.start(frame_tx, &options) {
            Ok(capture) => capture,
            Err(e) => {
                // 音频失败·采集启动失败（#12）：进文件日志供排查（脱敏后记，密钥绝不入日志）
                log::error!("音频采集启动失败：{}", redact_secrets(&e.0));
                return Err(AppError::new(ErrorScope::Audio, e.0));
            }
        };

        let asr = providers.asr.clone();
        let cmd_tx = self.cmd_tx.clone();
        let pipeline_sid = id.clone();
        tokio::spawn(async move {
            run_pipeline(asr, frame_rx, cmd_tx, pipeline_sid).await;
        });

        self.ctx = Some(SessionCtx {
            meta,
            paths,
            capture: Some(capture),
            started: Instant::now(),
            asr_done: false,
            finalized: false,
            fallback_gen: 0,
        });
        self.emit_state(SessionStatus::Recording, None);
        Ok(self.detail().expect("刚创建的会话必然存在"))
    }

    async fn handle_end(&mut self) -> Result<SessionSnapshot, AppError> {
        self.machine.handle(SessionEvent::End)?;

        // 先取走需要的字段，结束对 self.ctx 的借用
        let asr_done = {
            let Some(ctx) = self.ctx.as_mut() else {
                return Err(AppError::new(ErrorScope::Session, "没有进行中的会话"));
            };
            if let Some(mut handle) = ctx.capture.take() {
                handle.stop();
            }
            let now = chrono::Local::now();
            ctx.meta.status = SessionStatus::Summarizing;
            ctx.meta.ended_at = Some(now.to_rfc3339());
            ctx.meta.duration_ms = ctx.started.elapsed().as_millis() as u64;
            ctx.asr_done
        };

        self.emit_state(SessionStatus::Summarizing, None);

        if asr_done {
            // ASR 管线已提前收尾（连接中断等），立即定稿
            self.finalize_session();
        } else {
            // 等 ASR 尾段事件入队处理完再定稿（AsrDone FIFO 保证尾段先于定稿被处理）。
            // 尾段时延预算（C2/T2）：MiMo 的尾段是 finish() 之后一次完整 HTTP 转写
            //（教室 Wi-Fi 常见 4~8 秒，流式 Partial 期间仍在产生活动）；FunASR 收尾链路
            // chunk/END_FRAME 发送 + drain 合计也在这量级。8 秒兜底覆盖静默窗口，
            // 且识别活动会顺延窗口（见 rearm_finalize_fallback）；worker 彻底挂死时
            // 8 秒无任何活动即兜底出总结（#8）
            // 等待期间推「等待定稿」阶段，让等待可解释（#8）
            let Some(ctx) = self.ctx.as_ref() else {
                return Ok(self.snapshot());
            };
            let session_id = ctx.meta.id.clone();
            self.emit(UiEvent::SummaryProgress(SummaryProgressEvent {
                session_id: session_id.clone(),
                stage: "finalizing".to_string(),
                percent: Some(0),
            }));
            self.arm_finalize_fallback();
        }

        Ok(self.snapshot())
    }

    // 收尾兜底定时器（C2/T2）：8 秒无识别活动才触发定稿；
    // 每次识别活动重置窗口（gen 递增使旧定时器失效），尾段慢到也不被抢先定稿
    fn arm_finalize_fallback(&mut self) {
        let Some(ctx) = self.ctx.as_mut() else {
            return;
        };
        ctx.fallback_gen += 1;
        let gen = ctx.fallback_gen;
        let session_id = ctx.meta.id.clone();
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(FINALIZE_FALLBACK).await;
            let _ = cmd_tx
                .send(ManagerCmd::FinalizeTimeout { session_id, gen })
                .await;
        });
    }

    // 识别活动证明管线仍在收尾，顺延兜底窗口（仅下课后等待定稿期间）
    fn rearm_finalize_fallback(&mut self) {
        let Some(ctx) = self.ctx.as_ref() else {
            return;
        };
        if ctx.meta.status != SessionStatus::Summarizing || ctx.asr_done || ctx.finalized {
            return;
        }
        self.arm_finalize_fallback();
    }

    // 兜底定时器到点（C2/T2）：会话不符/代数过期的定时器一律忽略
    fn handle_finalize_timeout(&mut self, session_id: String, gen: u64) {
        {
            let Some(ctx) = self.ctx.as_mut() else {
                return;
            };
            if ctx.meta.id != session_id || ctx.fallback_gen != gen {
                return;
            }
            ctx.asr_done = true;
        }
        self.finalize_session();
    }

    // ASR 管线收尾完成（尾段事件已全部入队，FIFO 保证先于本命令处理）
    fn handle_asr_done(&mut self, session_id: String) {
        {
            let Some(ctx) = self.ctx.as_mut() else {
                return;
            };
            if ctx.meta.id != session_id {
                return; // 旧会话的兜底定时器，忽略
            }
            ctx.asr_done = true;
        }
        self.finalize_session();
    }

    // 定稿：统计 → 落盘 → 发起总结（幂等，只做一次；仅在已下课后执行）
    fn finalize_session(&mut self) {
        let segment_count = self.segments.len() as u32;
        let word_count = self
            .segments
            .iter()
            .map(|seg| seg.text.chars().count() as u32)
            .sum();

        let (id, title, started_at, duration_ms) = {
            let Some(ctx) = self.ctx.as_mut() else {
                return;
            };
            if ctx.finalized || ctx.meta.status != SessionStatus::Summarizing {
                return;
            }
            ctx.finalized = true;
            ctx.meta.segment_count = segment_count;
            ctx.meta.word_count = word_count;
            (
                ctx.meta.id.clone(),
                ctx.meta.title.clone(),
                ctx.meta.started_at.clone().unwrap_or_default(),
                ctx.meta.duration_ms,
            )
        };

        if let Err(e) = self.store.flush(&id) {
            self.emit_error(ErrorScope::Storage, e.0);
        }
        if let Some(ctx) = self.ctx.as_ref() {
            if let Err(e) = self.store.write_meta(&ctx.meta) {
                self.emit_error(ErrorScope::Storage, e.0);
            }
        }

        self.emit(UiEvent::SummaryProgress(SummaryProgressEvent {
            session_id: id.clone(),
            stage: "collecting".to_string(),
            percent: Some(10),
        }));

        let request = SummaryRequest {
            session_id: id.clone(),
            title,
            started_at,
            duration_ms,
            transcript_markdown: self.transcript_markdown(),
        };
        self.emit(UiEvent::SummaryProgress(SummaryProgressEvent {
            session_id: id,
            stage: "generating".to_string(),
            percent: Some(50),
        }));
        let Ok(providers) = self.current_providers() else {
            self.emit_error(ErrorScope::Summary, "内部错误：无法获取总结服务".to_string());
            return;
        };
        let summarizer = providers.summarizer.clone();
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let result = summarizer.summarize(request).await;
            let _ = cmd_tx.send(ManagerCmd::SummaryDone(result)).await;
        });
    }

    fn handle_reset(&mut self) -> Result<(), AppError> {
        self.machine.handle(SessionEvent::Reset)?;
        self.ctx = None;
        self.segments.clear();
        self.summary = None;
        self.emit_state(SessionStatus::Idle, None);
        Ok(())
    }

    fn handle_asr(&mut self, session_id: String, event: AsrEvent) {
        // 会话归属校验（C1/T1）：事件一律带 pipeline 启动时的会话 id，
        // 旧会话滞后的 Segment/Ended/… 一概丢弃，绝不能污染新会话的收尾标记与转写
        {
            let Some(ctx) = self.ctx.as_ref() else {
                return;
            };
            if ctx.meta.id != session_id {
                return;
            }
        }
        match event {
            AsrEvent::Partial { text, start_ms } => {
                self.emit(UiEvent::Partial(AsrPartialEvent {
                    session_id,
                    text,
                    start_ms,
                }));
            }
            AsrEvent::Segment {
                text,
                start_ms,
                end_ms,
            } => {
                if self.machine.handle(SessionEvent::Segment).is_err() {
                    return;
                }
                let seg = Segment {
                    text: text.clone(),
                    start_ms,
                    end_ms,
                };
                self.segments.push(seg.clone());
                if let Err(e) = self.store.append_segments(&session_id, &[seg]) {
                    self.emit_error(ErrorScope::Storage, e.0);
                }
                self.emit(UiEvent::Segment(AsrSegmentEvent {
                    session_id,
                    text,
                    start_ms,
                    end_ms,
                }));
            }
            AsrEvent::Error { message } => {
                // 识别中断（#12）：进文件日志供排查（脱敏后记，密钥绝不入日志）
                log::error!("识别中断：{}", redact_secrets(&message));
                self.emit_error(ErrorScope::Asr, message);
            }
            AsrEvent::Ended => {
                // 双保险（#7）：置「识别已收尾」标记并触发幂等定稿；AsrDone 兜底保留不动
                if let Some(ctx) = self.ctx.as_mut() {
                    ctx.asr_done = true;
                }
                self.finalize_session();
            }
        }
        // 识别活动证明管线还活着：顺延收尾兜底窗口（C2/T2）
        self.rearm_finalize_fallback();
    }

    fn handle_level(&mut self, session_id: String, level: f32) {
        // 电平事件同样带会话归属（C1/T1）：旧会话的滞留事件不冒充新会话
        let is_current = self
            .ctx
            .as_ref()
            .map(|c| c.meta.id == session_id)
            .unwrap_or(false);
        if !is_current {
            return;
        }
        self.emit(UiEvent::Level(AudioLevelEvent {
            session_id,
            level,
        }));
    }

    fn handle_summary(&mut self, result: Result<SummaryResult, SummaryError>) {
        match result {
            Ok(res) => {
                // 先过状态机（#6），成功后才把 meta 改成 Completed；
                // 拒绝则 meta 置 Error 落盘并推送，绝不留下「meta 已完成但 summary.md 没写」
                let Some(ctx) = self.ctx.as_ref() else {
                    return;
                };
                let id = ctx.meta.id.clone();
                if let Err(e) = self.machine.handle(SessionEvent::SummarizeOk) {
                    // 状态机拒绝：尽力把状态机也推到 Error，保证磁盘/界面/状态机三者一致
                    let _ = self.machine.handle(SessionEvent::Fail);
                    self.fail_meta(ErrorScope::Summary, &e.message);
                    return;
                }
                // 先写 summary.md：写盘失败则整体按失败收尾，绝不留下
                // 「meta 已完成但 summary.md 没写」（#6 / C3）
                if let Err(e) = self.store.write_summary(&id, &res.markdown) {
                    // 状态机已接受 SummarizeOk（Completed 不可回退，状态机模块保持不动），
                    // 尽力补 Fail 后以 meta/UI 的 Error 为准，不得推送完成
                    let _ = self.machine.handle(SessionEvent::Fail);
                    self.fail_meta(ErrorScope::Storage, &e.0);
                    return;
                }
                // 留存最近一次总结（复位误触后仍可复制）；失败只提示，不影响主流程
                if let Err(e) = self.store.write_last_summary(&res.markdown) {
                    self.emit_error(ErrorScope::Storage, e.0);
                }
                let meta = {
                    let Some(ctx) = self.ctx.as_mut() else {
                        return;
                    };
                    ctx.meta.status = SessionStatus::Completed;
                    ctx.meta.summary_generated_at = Some(res.generated_at.clone());
                    ctx.meta.clone()
                };
                if let Err(e) = self.store.write_meta(&meta) {
                    // meta 落盘失败同样不得推送完成（UI Completed、磁盘停 Summarizing 是同类不一致，C3）
                    let _ = self.machine.handle(SessionEvent::Fail);
                    self.fail_meta(ErrorScope::Storage, &e.0);
                    return;
                }
                self.summary = Some(res.markdown.clone());
                self.emit(UiEvent::SummaryReady(SummaryReadyEvent {
                    session_id: id,
                    summary_markdown: res.markdown,
                    meta,
                }));
                self.emit_state(SessionStatus::Completed, None);
            }
            Err(err) => {
                // 总结失败（#12）：进文件日志供排查（脱敏后记，密钥绝不入日志）
                log::error!("总结失败：{}", redact_secrets(&err.0));
                // 同理先过状态机 Fail，再改 meta（#6）
                if let Err(e) = self.machine.handle(SessionEvent::Fail) {
                    self.fail_meta(
                        ErrorScope::Summary,
                        &format!("{}（状态机拒绝 Fail：{}）", err.0, e.message),
                    );
                    return;
                }
                self.fail_meta(ErrorScope::Summary, &err.0);
            }
        }
    }

    // 总结失败/状态机拒绝时的统一收尾（#6）：meta 置 Error 落盘，磁盘/界面/状态机一致
    fn fail_meta(&mut self, scope: ErrorScope, reason: &str) {
        // meta.error 会长期留存在 meta.json（用户打包排障会带走）：
        // 第三方错误原文可能回显密钥，必须脱敏后落盘（S1 / 安全红线）
        let reason = redact_secrets(reason);
        if let Some(ctx) = self.ctx.as_mut() {
            ctx.meta.status = SessionStatus::Error;
            ctx.meta.error = Some(reason.clone());
        }
        if let Some(ctx) = self.ctx.as_ref() {
            let meta = ctx.meta.clone();
            if let Err(e) = self.store.write_meta(&meta) {
                self.emit_error(ErrorScope::Storage, e.0);
            }
            self.emit_state(SessionStatus::Error, None);
        }
        self.emit_error(scope, reason);
    }

    fn emit_error(&self, scope: ErrorScope, message: String) {
        // 错误信息脱敏（S1 / 安全红线）：第三方错误原文（含 HTTP 响应体）不原样推给界面
        self.emit(UiEvent::Error(AppErrorEvent {
            scope: format!("{scope:?}").to_lowercase(),
            message: redact_secrets(&message),
            recoverable: true,
        }));
    }

    fn transcript_markdown(&self) -> String {
        self.segments
            .iter()
            .map(|s| format!("[{}] {}", fmt_ts(s.start_ms), s.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn snapshot(&self) -> SessionSnapshot {
        let ctx = self.ctx.as_ref().expect("会话上下文");
        SessionSnapshot {
            meta: ctx.meta.clone(),
            data_dir: Some(ctx.paths.dir.display().to_string()),
            summary_markdown: self.summary.clone(),
        }
    }

    fn detail(&self) -> Option<SessionDetail> {
        self.ctx.as_ref().map(|_| SessionDetail {
            snapshot: self.snapshot(),
            segments: self.segments.clone(),
        })
    }
}

// 丢帧告警阈值（#5）：累计丢帧自上次告警再增 >= 1000ms 时触发一次
struct DropAlert {
    last_alerted_ms: u64,
}

impl DropAlert {
    fn new() -> Self {
        Self {
            last_alerted_ms: 0,
        }
    }

    // 单调递增的累计丢帧毫秒；跨过阈值返回 true 并推进基线
    fn should_alert(&mut self, dropped_total_ms: u64) -> bool {
        if dropped_total_ms.saturating_sub(self.last_alerted_ms) >= 1000 {
            self.last_alerted_ms = dropped_total_ms;
            true
        } else {
            false
        }
    }
}

// 采集 → ASR → 事件回传（单任务事件驱动：新帧与识别事件谁先到处理谁，#11）
async fn run_pipeline(
    asr: Arc<dyn AsrProvider>,
    mut frames: mpsc::Receiver<AudioFrame>,
    cmd_tx: mpsc::Sender<ManagerCmd>,
    session_id: String,
) {
    let config = AsrConfig {
        sample_rate: 16000,
        channels: 1,
        language: "zh-CN".to_string(),
    };
    let mut stream = match asr.start(config).await {
        Ok(stream) => stream,
        Err(e) => {
            // 识别中断·流启动失败（#12）：在源头记日志（handle_asr 那条可能因 ctx 未就绪被丢）
            log::error!("识别流启动失败：{}", redact_secrets(&e.0));
            let _ = cmd_tx
                .send(ManagerCmd::Asr {
                    session_id: session_id.clone(),
                    event: AsrEvent::Error { message: e.0 },
                })
                .await;
            let _ = cmd_tx.send(ManagerCmd::AsrDone { session_id }).await;
            return;
        }
    };

    let mut max_peak = 0.0f32;
    let mut last_level = std::time::Instant::now();
    let mut drop_alert = DropAlert::new();

    let mut finished = false;
    // 推流失败后不再送音频，但继续把事件送完，避免吞掉错误提示
    let mut push_failed = false;
    // 事件驱动（#11）：同时等「新音频帧」与「识别事件」，谁先到处理谁，不再定时轮询
    loop {
        tokio::select! {
            biased;
            // 新帧到达 → 推流 + 峰值统计；None = 帧通道关闭 → finish() 收尾后只等事件
            frame = frames.recv(), if !finished => {
                match frame {
                    Some(frame) if !push_failed => {
                        // 丢帧可见（#5）：累计丢帧每再增 1 秒告警一次
                        if drop_alert.should_alert(frame.dropped_total_ms) {
                            let _ = cmd_tx.try_send(ManagerCmd::AudioDropped {
                                session_id: session_id.clone(),
                            });
                        }
                        let peak = crate::audio::peak_of_pcm(&frame.pcm_s16le);
                        if peak > max_peak {
                            max_peak = peak;
                        }
                        if last_level.elapsed().as_millis() >= 200 {
                            last_level = std::time::Instant::now();
                            let _ = cmd_tx.try_send(ManagerCmd::Level {
                                session_id: session_id.clone(),
                                level: peak,
                            });
                        }
                        if stream.push_audio(frame).await.is_err() {
                            // 识别中断·推流失败（#12）：不再送音频，但继续把事件送完
                            log::error!("识别流推流失败，音频不再送入识别");
                            push_failed = true;
                        }
                    }
                    // 推流失败后不再送音频：丢弃帧只为感知通道关闭
                    Some(_) => {}
                    // 帧通道关闭：才 finish()，此后只把识别事件送完
                    None => {
                        finished = true;
                        let _ = stream.finish().await;
                    }
                }
            }
            // 识别事件转发；Ended = 正常收尾退出，None = 流异常结束退出
            event = stream.next_event() => {
                match event {
                    Some(event) => {
                        let ended = matches!(event, AsrEvent::Ended);
                        let _ = cmd_tx
                            .send(ManagerCmd::Asr {
                                session_id: session_id.clone(),
                                event,
                            })
                            .await;
                        if ended {
                            break;
                        }
                    }
                    None => {
                        // 识别中断·流异常结束（#12）：事件源关闭却没等到 Ended
                        log::error!("识别流异常结束（未收到 Ended 信号）");
                        break;
                    }
                }
            }
        }
    }

    if max_peak < 0.01 {
        let _ = cmd_tx
            .send(ManagerCmd::Asr {
                session_id: session_id.clone(),
                event: AsrEvent::Error {
                    message: "未检测到麦克风声音，请检查录音设备与系统音量".to_string(),
                },
            })
            .await;
    }
    // 通知会话管理器：ASR 事件已全部入队（FIFO 保证尾段先被处理），可以定稿
    let _ = cmd_tx.send(ManagerCmd::AsrDone { session_id }).await;
}

// 毫秒转 HH:MM:SS
fn fmt_ts(ms: u64) -> String {
    let total = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

// 标题清洗（#9）：换行、# 与控制字符替换为空格，连续空白折叠、首尾裁剪，空则「未命名课程」
fn sanitize_title(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if c == '#' || c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "未命名课程".to_string()
    } else {
        collapsed
    }
}

// 转写文件头
fn transcript_header(meta: &SessionMeta) -> String {
    format!(
        "# 课堂转写：{}\n\n- 开始时间：{}\n- 识别引擎：{}\n\n## 转写正文",
        sanitize_title(&meta.title),
        meta.started_at.clone().unwrap_or_default(),
        meta.asr_provider
    )
}

fn whoami() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::{AsrError, AsrStream, MockAsrProvider};
    use crate::audio::MockAudioCapture;
    use crate::storage::fs_store::FsSessionStore;
    use crate::summarizer::MockSummarizer;
    use std::time::Duration;

    fn fast_providers() -> SharedProviders {
        Arc::new(std::sync::RwLock::new(Arc::new(Providers {
            capture: Arc::new(MockAudioCapture::default()),
            asr: Arc::new(MockAsrProvider::fast()),
            summarizer: Arc::new(MockSummarizer::fast()),
        })))
    }

    // 模拟 FunASR：末段定稿在 finish() 之后才到达（收尾窗口）
    struct LateTailProvider;

    struct LateTailStream {
        rx: mpsc::Receiver<AsrEvent>,
        finish_tx: Option<oneshot::Sender<()>>,
    }

    #[async_trait::async_trait]
    impl AsrStream for LateTailStream {
        async fn push_audio(&mut self, _frame: AudioFrame) -> Result<(), AsrError> {
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), AsrError> {
            if let Some(tx) = self.finish_tx.take() {
                let _ = tx.send(());
            }
            Ok(())
        }

        async fn next_event(&mut self) -> Option<AsrEvent> {
            self.rx.recv().await
        }
    }

    #[async_trait::async_trait]
    impl AsrProvider for LateTailProvider {
        fn name(&self) -> &'static str {
            "late-tail-mock"
        }

        async fn start(&self, _cfg: AsrConfig) -> Result<Box<dyn AsrStream>, AsrError> {
            let (tx, rx) = mpsc::channel(16);
            let (fin_tx, fin_rx) = oneshot::channel();
            tokio::spawn(async move {
                let _ = tx
                    .send(AsrEvent::Segment {
                        text: "第一句。".to_string(),
                        start_ms: 0,
                        end_ms: 100,
                    })
                    .await;
                // 等 finish()（下课）后才吐末段，复现收尾定稿时序
                let _ = fin_rx.await;
                let _ = tx
                    .send(AsrEvent::Segment {
                        text: "末句定稿。".to_string(),
                        start_ms: 100,
                        end_ms: 200,
                    })
                    .await;
                let _ = tx.send(AsrEvent::Ended).await;
            });
            Ok(Box::new(LateTailStream {
                rx,
                finish_tx: Some(fin_tx),
            }))
        }
    }

    // 手动控制事件的 ASR Provider（测试专用）：外部经 Sender 推事件，模拟尾段迟到
    struct ManualProvider {
        rx: std::sync::Mutex<Option<mpsc::Receiver<AsrEvent>>>,
    }

    struct ManualStream {
        rx: mpsc::Receiver<AsrEvent>,
    }

    #[async_trait::async_trait]
    impl AsrStream for ManualStream {
        async fn push_audio(&mut self, _frame: AudioFrame) -> Result<(), AsrError> {
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), AsrError> {
            Ok(())
        }

        async fn next_event(&mut self) -> Option<AsrEvent> {
            self.rx.recv().await
        }
    }

    #[async_trait::async_trait]
    impl AsrProvider for ManualProvider {
        fn name(&self) -> &'static str {
            "manual-mock"
        }

        async fn start(&self, _cfg: AsrConfig) -> Result<Box<dyn AsrStream>, AsrError> {
            let rx = self
                .rx
                .lock()
                .unwrap()
                .take()
                .expect("ManualProvider 只支持一次 start");
            Ok(Box::new(ManualStream { rx }))
        }
    }

    fn manual_provider() -> (Arc<ManualProvider>, mpsc::Sender<AsrEvent>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Arc::new(ManualProvider {
                rx: std::sync::Mutex::new(Some(rx)),
            }),
            tx,
        )
    }

    // 静默采集（虚拟时间测试用）：不产帧，stop 即关帧通道
    struct SilentCapture;

    struct SilentHandle(Option<std::sync::mpsc::Sender<()>>);

    impl CaptureHandle for SilentHandle {
        fn stop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    impl AudioCapture for SilentCapture {
        fn name(&self) -> &'static str {
            "silent"
        }

        fn start(
            &self,
            tx: mpsc::Sender<AudioFrame>,
            _options: &CaptureOptions,
        ) -> Result<Box<dyn CaptureHandle>, crate::audio::AudioError> {
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _tx = tx; // 线程退出即关闭帧通道
                let _ = stop_rx.recv();
            });
            Ok(Box::new(SilentHandle(Some(stop_tx))))
        }
    }

    fn manual_providers() -> (SharedProviders, mpsc::Sender<AsrEvent>) {
        let (asr, asr_tx) = manual_provider();
        let providers = Arc::new(std::sync::RwLock::new(Arc::new(Providers {
            capture: Arc::new(SilentCapture),
            asr,
            summarizer: Arc::new(MockSummarizer::fast()),
        })));
        (providers, asr_tx)
    }

    #[tokio::test]
    async fn mock_pipeline_writes_session_files() {
        let root = std::env::temp_dir().join(format!("ca_manager_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (sink, mut events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(fast_providers(), Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        let detail = manager
            .start(Some("测试课".into()), CaptureOptions::default())
            .await
            .unwrap();
        assert_eq!(detail.snapshot.meta.status, SessionStatus::Recording);
        assert!(detail.snapshot.data_dir.is_some());

        // 等待定稿转写段落产生（Windows 计时器粒度较粗，按轮询等待）
        let mut got_segments = false;
        for _ in 0..100 {
            if let Some(detail) = manager.get().await {
                if detail.segments.len() >= 2 {
                    got_segments = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(got_segments, "转写段落未产生");

        let snapshot = manager.end().await.unwrap();
        assert_eq!(snapshot.meta.status, SessionStatus::Summarizing);

        let mut completed = false;
        for _ in 0..200 {
            if let Some(detail) = manager.get().await {
                if detail.snapshot.meta.status == SessionStatus::Completed {
                    completed = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(completed, "总结未完成");

        let dir = std::path::PathBuf::from(
            manager
                .get()
                .await
                .unwrap()
                .snapshot
                .data_dir
                .unwrap()
                .to_string(),
        );
        assert!(dir.join("meta.json").exists());
        assert!(dir.join("transcript.md").exists());
        assert!(dir.join("summary.md").exists());
        let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(summary.contains("## 知识点"));
        let transcript = std::fs::read_to_string(dir.join("transcript.md")).unwrap();
        assert!(transcript.contains("## 转写正文"));
        let meta: SessionMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.status, SessionStatus::Completed);
        assert!(meta.segment_count > 0, "segment_count 未统计");
        assert!(meta.word_count > 0, "word_count 未统计");

        let mut saw_ready = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, UiEvent::SummaryReady(_)) {
                saw_ready = true;
            }
        }
        assert!(saw_ready);

        manager.reset().await.unwrap();
        assert!(manager.get().await.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn tail_segment_after_end_still_reaches_summary_and_disk() {
        let root = std::env::temp_dir().join(format!("ca_tail_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let providers: SharedProviders = Arc::new(std::sync::RwLock::new(Arc::new(Providers {
            capture: Arc::new(MockAudioCapture::default()),
            asr: Arc::new(LateTailProvider),
            summarizer: Arc::new(MockSummarizer::fast()),
        })));
        let (sink, mut events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(providers, Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        manager
            .start(Some("尾段测试".into()), CaptureOptions::default())
            .await
            .unwrap();

        // 等首段到达
        let mut got_first = false;
        for _ in 0..100 {
            if let Some(detail) = manager.get().await {
                if !detail.segments.is_empty() {
                    got_first = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(got_first, "首段未产生");

        // 下课：末段「末句定稿。」在 finish() 后才产生
        let snapshot = manager.end().await.unwrap();
        assert_eq!(snapshot.meta.status, SessionStatus::Summarizing);

        let mut completed = false;
        for _ in 0..200 {
            if let Some(detail) = manager.get().await {
                if detail.snapshot.meta.status == SessionStatus::Completed {
                    completed = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(completed, "总结未完成");

        let dir = std::path::PathBuf::from(
            manager
                .get()
                .await
                .unwrap()
                .snapshot
                .data_dir
                .unwrap()
                .to_string(),
        );
        // 末段计入 meta 统计
        let meta: SessionMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.segment_count, 2, "末段未计入 segment_count");
        assert_eq!(meta.word_count, 9, "末段未计入 word_count");
        // 末段落盘 transcript.md
        let transcript = std::fs::read_to_string(dir.join("transcript.md")).unwrap();
        assert!(transcript.contains("末句定稿。"), "末段未落盘 transcript.md");
        // 末段进总结请求（Mock 总结会引用末行）
        let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(summary.contains("末句定稿。"), "末段未进总结请求");

        let mut saw_ready = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, UiEvent::SummaryReady(_)) {
                saw_ready = true;
            }
        }
        assert!(saw_ready);

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- 状态更新顺序（#6）----

    #[tokio::test]
    async fn summary_rejected_by_machine_marks_meta_error_without_summary_file() {
        let root = std::env::temp_dir().join(format!("ca_reject_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (sink, mut events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(fast_providers(), Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        manager
            .start(Some("拒绝路径".into()), CaptureOptions::default())
            .await
            .unwrap();

        // 未下课就注入总结成功结果：状态机仍在 Recording，SummarizeOk 必被拒绝（#6）
        manager
            .tx
            .send(ManagerCmd::SummaryDone(Ok(SummaryResult {
                markdown: "## 知识点\n- 不该落盘".to_string(),
                model: "mock".to_string(),
                generated_at: chrono::Local::now().to_rfc3339(),
            })))
            .await
            .unwrap();

        let mut dir: Option<String> = None;
        let mut got_error_status = false;
        for _ in 0..200 {
            if let Some(detail) = manager.get().await {
                if detail.snapshot.meta.status == SessionStatus::Error {
                    got_error_status = true;
                    dir = detail.snapshot.data_dir.clone();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(got_error_status, "状态机拒绝后 meta 未置 Error");

        let dir = std::path::PathBuf::from(dir.unwrap());
        let meta: SessionMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.status, SessionStatus::Error, "磁盘 meta 应落为 Error");
        assert!(
            meta.error.as_deref().is_some_and(|e| !e.is_empty()),
            "meta.error 应记原因"
        );
        assert!(
            !dir.join("summary.md").exists(),
            "状态机拒绝不应产生 summary.md"
        );

        let mut saw_state_error = false;
        let mut saw_app_error = false;
        while let Ok(event) = events.try_recv() {
            match event {
                UiEvent::State(ev) if ev.status == SessionStatus::Error => saw_state_error = true,
                UiEvent::Error(_) => saw_app_error = true,
                _ => {}
            }
        }
        assert!(saw_state_error, "应推送界面状态 Error");
        assert!(saw_app_error, "应推送错误提示");
    }

    // ---- 标题转义（#9）----

    fn meta_with_title(title: &str) -> SessionMeta {
        SessionMeta {
            schema_version: 1,
            id: "title-test".to_string(),
            title: title.to_string(),
            started_at: Some("2026-12-19T08:00:00+08:00".to_string()),
            ended_at: None,
            duration_ms: 0,
            status: SessionStatus::Recording,
            asr_provider: "mock".to_string(),
            summarizer_provider: "mock".to_string(),
            sample_rate: 16000,
            channels: 1,
            segment_count: 0,
            word_count: 0,
            summary_generated_at: None,
            error: None,
            app_version: "test".to_string(),
            device: "test".to_string(),
        }
    }

    #[test]
    fn malicious_title_becomes_single_line_without_hash() {
        let header = transcript_header(&meta_with_title("恶意\n标题 #二级\r\n### 更坏"));
        let title_line = header.lines().next().unwrap();
        assert!(title_line.starts_with("# 课堂转写："));
        let title_part = &title_line["# 课堂转写：".len()..];
        assert!(!title_part.contains('#'), "标题不应含 #：{title_part}");
        assert_eq!(title_part, "恶意 标题 二级 更坏", "换行/井号应折叠为空格");
        // 标题不破坏 Markdown 结构：固定 6 行（标题/空/开始时间/引擎/空/正文标题）
        assert_eq!(header.lines().count(), 6, "标题应为单行：{header}");
    }

    #[test]
    fn blank_title_falls_back_to_default_name() {
        let header = transcript_header(&meta_with_title(" \n\t # "));
        let title_line = header.lines().next().unwrap();
        assert!(
            title_line.ends_with("未命名课程"),
            "空标题应回退「未命名课程」：{title_line}"
        );
    }

    // ---- 丢帧阈值逻辑（#5）----

    #[test]
    fn drop_alert_fires_only_on_thousand_ms_crossing() {
        let mut alert = DropAlert::new();
        assert!(!alert.should_alert(0));
        assert!(!alert.should_alert(500));
        assert!(!alert.should_alert(999));
        assert!(alert.should_alert(1000), "首次跨过 1000ms 应告警");
        assert!(!alert.should_alert(1500));
        assert!(!alert.should_alert(1999));
        assert!(alert.should_alert(2100), "再增 1000ms 应再次告警");
        assert!(!alert.should_alert(3099));
        assert!(alert.should_alert(3100));
    }

    #[test]
    fn drop_alert_single_jump_alerts_once() {
        let mut alert = DropAlert::new();
        assert!(alert.should_alert(2500), "单帧跳增只告警一次");
        assert!(!alert.should_alert(2600));
    }

    // 造一串带累计丢帧的音频帧喂给泵循环，统计收到的告警命令数
    async fn run_pump_with_dropped(dropped_values: &[u64]) -> usize {
        let (frame_tx, frame_rx) = mpsc::channel(64);
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        for &dropped in dropped_values {
            frame_tx
                .send(AudioFrame {
                    pcm_s16le: vec![0xff, 0x7f], // 响亮样本，避开「未检测到声音」提示
                    sample_rate: 16000,
                    channels: 1,
                    captured_at_ms: 0,
                    dropped_total_ms: dropped,
                })
                .await
                .unwrap();
        }
        drop(frame_tx);
        // 并发收集命令（ASR 事件量会占满通道，需边跑边取，避免泵阻塞）
        let collector = tokio::spawn(async move {
            let mut cmd_rx = cmd_rx;
            let mut alerts = 0;
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, ManagerCmd::AudioDropped { .. }) {
                    alerts += 1;
                }
            }
            alerts
        });
        let asr: Arc<dyn AsrProvider> = Arc::new(MockAsrProvider::fast());
        run_pipeline(asr, frame_rx, cmd_tx, "drop-test".to_string()).await;
        collector.await.unwrap()
    }

    #[tokio::test]
    async fn backlog_frames_emit_single_audio_error() {
        let alerts = run_pump_with_dropped(&[0, 600, 1200]).await;
        assert_eq!(alerts, 1, "累计丢帧越过 1000ms 应告警一次");
    }

    #[tokio::test]
    async fn backlog_frames_emit_error_per_threshold_crossing() {
        let alerts = run_pump_with_dropped(&[0, 900, 1100, 2100]).await;
        assert_eq!(alerts, 2, "两次跨过 1000ms 增量应各告警一次");
    }

    // ---- 会话归属校验（C1/T1）----

    async fn wait_segments(manager: &SessionManager, want: usize) {
        for _ in 0..200 {
            if let Some(detail) = manager.get().await {
                if detail.segments.len() >= want {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("转写段落未达到 {want} 段");
    }

    async fn wait_status(manager: &SessionManager, want: SessionStatus) -> SessionMeta {
        for _ in 0..400 {
            if let Some(detail) = manager.get().await {
                if detail.snapshot.meta.status == want {
                    return detail.snapshot.meta;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("会话状态未达到 {want:?}");
    }

    fn seg(text: &str) -> AsrEvent {
        AsrEvent::Segment {
            text: text.to_string(),
            start_ms: 0,
            end_ms: 100,
        }
    }

    #[tokio::test]
    async fn stale_session_events_cannot_pollute_new_session() {
        let root = std::env::temp_dir().join(format!("ca_stale_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (providers, asr_tx) = manual_providers();
        let (sink, _events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(providers, Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        manager
            .start(Some("会话B".into()), CaptureOptions::default())
            .await
            .unwrap();

        // 上一会话 A 的迟到事件（会话归属不符）：Ended/Segment 必须整条丢弃，
        // 不得置 B 的 asr_done、不得混入 B 的转写（C1/T1）
        manager
            .tx
            .send(ManagerCmd::Asr {
                session_id: "stale-A".to_string(),
                event: AsrEvent::Ended,
            })
            .await
            .unwrap();
        manager
            .tx
            .send(ManagerCmd::Asr {
                session_id: "stale-A".to_string(),
                event: seg("陈旧句子。"),
            })
            .await
            .unwrap();

        asr_tx.send(seg("第一句。")).await.unwrap();
        wait_segments(&manager, 1).await;
        manager.end().await.unwrap();

        // 下课后再次注入迟到 Ended（T1：B 已 Summarizing，不得抢跑定稿）
        manager
            .tx
            .send(ManagerCmd::Asr {
                session_id: "stale-A".to_string(),
                event: AsrEvent::Ended,
            })
            .await
            .unwrap();

        // B 自己的尾段 + 收尾（FIFO：尾段先于 AsrDone 处理）
        asr_tx.send(seg("末句定稿。")).await.unwrap();
        asr_tx.send(AsrEvent::Ended).await.unwrap();

        let meta = wait_status(&manager, SessionStatus::Completed).await;
        assert_eq!(meta.segment_count, 2, "尾段应计入统计，陈旧段不得计入");
        let dir = std::path::PathBuf::from(
            manager
                .get()
                .await
                .unwrap()
                .snapshot
                .data_dir
                .unwrap()
                .to_string(),
        );
        let transcript = std::fs::read_to_string(dir.join("transcript.md")).unwrap();
        assert!(transcript.contains("末句定稿。"));
        assert!(!transcript.contains("陈旧句子"), "陈旧段不得混入 transcript：{transcript}");
        let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(summary.contains("末句定稿。"));
        assert!(!summary.contains("陈旧句子"), "陈旧段不得混入 summary：{summary}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stale_finalize_timeout_and_asr_done_are_ignored() {
        let root = std::env::temp_dir().join(format!("ca_timeout_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (providers, asr_tx) = manual_providers();
        let (sink, _events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(providers, Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        let detail = manager
            .start(Some("过期定时器".into()), CaptureOptions::default())
            .await
            .unwrap();
        let sid = detail.snapshot.meta.id.clone();
        asr_tx.send(seg("第一句。")).await.unwrap();
        wait_segments(&manager, 1).await;
        manager.end().await.unwrap();

        // 过期代数的兜底定时器（顺延前的旧定时器）不得触发定稿（C2/T2）
        manager
            .tx
            .send(ManagerCmd::FinalizeTimeout {
                session_id: sid.clone(),
                gen: 0,
            })
            .await
            .unwrap();
        // 旧会话的 AsrDone 同样忽略（既有过滤保持）
        manager
            .tx
            .send(ManagerCmd::AsrDone {
                session_id: "stale-A".to_string(),
            })
            .await
            .unwrap();

        // 尾段照常到达并计入
        asr_tx.send(seg("末句定稿。")).await.unwrap();
        asr_tx.send(AsrEvent::Ended).await.unwrap();

        let meta = wait_status(&manager, SessionStatus::Completed).await;
        assert_eq!(meta.segment_count, 2, "过期定时器不得截断尾段");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- 收尾兜底窗口（C2/T2）----

    #[tokio::test]
    async fn slow_tail_within_budget_reaches_summary() {
        // 虚拟时间：尾段 5 秒后才到（MiMo 尾段一次完整 HTTP 转写常见 4~8 秒），
        // 旧 4s 兜底会截断、8s 预算内必须完整进总结（C2/T2）
        tokio::time::pause();
        let root = std::env::temp_dir().join(format!("ca_slow_tail_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (providers, asr_tx) = manual_providers();
        let (sink, _events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(providers, Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        manager
            .start(Some("慢尾段".into()), CaptureOptions::default())
            .await
            .unwrap();
        asr_tx.send(seg("第一句。")).await.unwrap();
        wait_segments(&manager, 1).await;
        manager.end().await.unwrap();

        tokio::time::sleep(Duration::from_secs(5)).await;
        asr_tx.send(seg("末句定稿。")).await.unwrap();
        asr_tx.send(AsrEvent::Ended).await.unwrap();

        let meta = wait_status(&manager, SessionStatus::Completed).await;
        assert_eq!(meta.segment_count, 2, "5 秒尾段仍须计入（8s 预算内不得截断）");
        let dir = std::path::PathBuf::from(
            manager
                .get()
                .await
                .unwrap()
                .snapshot
                .data_dir
                .unwrap()
                .to_string(),
        );
        let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(summary.contains("末句定稿。"), "5 秒尾段必须进总结");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn finalize_fallback_rearms_on_asr_activity() {
        // 虚拟时间：静默 7 秒后一条 Partial 证明管线仍在收尾 → 兜底窗口顺延；
        // 总静默 11 秒（> 原 8 秒窗）后尾段仍须完整定稿（C2/T2）
        tokio::time::pause();
        let root = std::env::temp_dir().join(format!("ca_rearm_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (providers, asr_tx) = manual_providers();
        let (sink, _events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(providers, Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        manager
            .start(Some("顺延窗口".into()), CaptureOptions::default())
            .await
            .unwrap();
        asr_tx.send(seg("第一句。")).await.unwrap();
        wait_segments(&manager, 1).await;
        manager.end().await.unwrap();

        tokio::time::sleep(Duration::from_secs(7)).await;
        asr_tx
            .send(AsrEvent::Partial {
                text: "还在讲".to_string(),
                start_ms: 900,
            })
            .await
            .unwrap();
        // 越过原 8 秒窗（t=8 时旧定时器到点，须因代数过期被忽略）
        tokio::time::sleep(Duration::from_secs(4)).await;

        asr_tx.send(seg("末句定稿。")).await.unwrap();
        asr_tx.send(AsrEvent::Ended).await.unwrap();

        let meta = wait_status(&manager, SessionStatus::Completed).await;
        assert_eq!(meta.segment_count, 2, "识别活动应顺延兜底窗口，尾段不得被截断");
        let dir = std::path::PathBuf::from(
            manager
                .get()
                .await
                .unwrap()
                .snapshot
                .data_dir
                .unwrap()
                .to_string(),
        );
        let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(summary.contains("末句定稿。"), "顺延后尾段必须进总结");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- 写盘失败不得报完成（C3）----

    #[tokio::test]
    async fn summary_write_failure_marks_error_without_completed() {
        let root = std::env::temp_dir().join(format!("ca_write_fail_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (sink, mut events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(fast_providers(), Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        let detail = manager
            .start(Some("写盘失败".into()), CaptureOptions::default())
            .await
            .unwrap();
        let dir = std::path::PathBuf::from(detail.snapshot.data_dir.unwrap().to_string());
        // summary.md 位置放同名目录 → write_summary 必失败（磁盘满/权限异常的等价情形）
        std::fs::create_dir_all(dir.join("summary.md")).unwrap();

        manager.end().await.unwrap();

        let meta = wait_status(&manager, SessionStatus::Error).await;
        assert!(
            meta.error.as_deref().is_some_and(|e| !e.is_empty()),
            "写盘失败应记入 meta.error"
        );
        let disk_meta: SessionMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(
            disk_meta.status,
            SessionStatus::Error,
            "meta 不得落为 Completed"
        );
        assert!(
            !dir.join("summary.md").is_file(),
            "summary.md 未写成文件（此处为占位目录）"
        );

        let mut saw_ready = false;
        let mut saw_completed = false;
        let mut saw_error = false;
        while let Ok(event) = events.try_recv() {
            match event {
                UiEvent::SummaryReady(_) => saw_ready = true,
                UiEvent::State(ev) if ev.status == SessionStatus::Completed => saw_completed = true,
                UiEvent::Error(_) => saw_error = true,
                _ => {}
            }
        }
        assert!(!saw_ready, "写盘失败不得推送 SummaryReady");
        assert!(!saw_completed, "写盘失败不得推送 Completed");
        assert!(saw_error, "写盘失败应推送错误提示");
    }

    // ---- 错误信息脱敏（S1）----

    #[tokio::test]
    async fn secret_in_error_is_redacted_on_ui_and_meta() {
        let root = std::env::temp_dir().join(format!("ca_redact_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (sink, mut events) = mpsc::unbounded_channel();
        let (manager, actor) =
            SessionManager::create(fast_providers(), Arc::new(FsSessionStore::new(&root)), sink);
        tokio::spawn(actor);

        let detail = manager
            .start(Some("密钥脱敏".into()), CaptureOptions::default())
            .await
            .unwrap();
        let dir = std::path::PathBuf::from(detail.snapshot.data_dir.unwrap().to_string());

        // 模拟第三方错误回显密钥（OpenAI 兼容接口常见）
        manager
            .tx
            .send(ManagerCmd::SummaryDone(Err(SummaryError(
                "接口返回 401：Incorrect API key provided: sk-secret123XYZ".to_string(),
            ))))
            .await
            .unwrap();

        let meta = wait_status(&manager, SessionStatus::Error).await;
        let err = meta.error.as_deref().unwrap_or_default();
        assert!(err.contains("[已脱敏]"), "meta.error 应脱敏：{err}");
        assert!(!err.contains("sk-secret123XYZ"), "meta.error 不得含明文密钥：{err}");
        let disk_meta: SessionMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        let disk_err = disk_meta.error.as_deref().unwrap_or_default();
        assert!(
            !disk_err.contains("sk-secret123XYZ"),
            "落盘 meta.error 不得含明文密钥：{disk_err}"
        );

        while let Ok(event) = events.try_recv() {
            if let UiEvent::Error(err) = event {
                assert!(
                    !err.message.contains("sk-secret123XYZ"),
                    "app:error 不得含明文密钥：{}",
                    err.message
                );
            }
        }
    }
}
