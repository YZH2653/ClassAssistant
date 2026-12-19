// Tauri 命令（前端 invoke 入口）
//
// 异步命令内不做阻塞 IO（#10）：配置/存储的同步读写一律包 tokio::task::spawn_blocking，
// ConfigStore/SessionStore 自身保持同步实现不变。
use serde::Serialize;
use tauri::State;

use crate::app::{build_providers, AppState};
use crate::domain::session::{SessionDetail, SessionSnapshot};
use crate::domain::settings::{AppSettings, ProviderKind, TestResult};
use crate::error::{AppError, ErrorScope};
use crate::storage::config_store::ConfigStore;

// 后台阻塞任务自身失败（panic/取消）的统一映射
fn join_err(e: tokio::task::JoinError) -> AppError {
    AppError::new(ErrorScope::Storage, format!("后台文件任务失败：{e}"))
}

// 在阻塞线程上读配置（文件 IO 不占用异步执行器）；
// 运行期发现配置损坏/密钥无法解密时警告进日志并推送前端（C4，与启动路径一致）
async fn load_settings(
    store: ConfigStore,
    app: tauri::AppHandle,
) -> Result<AppSettings, AppError> {
    tokio::task::spawn_blocking(move || store.load_with_warning())
        .await
        .map_err(join_err)
        .map(|(settings, warnings)| {
            for message in warnings {
                // 警告文案不含 API 密钥（备份文件名/解密提示），可入日志
                log::warn!("配置加载警告：{message}");
                crate::ipc::events::emit_storage_warning(&app, &message);
            }
            settings
        })
}

// 应用信息
#[derive(Serialize)]
pub struct AppInfo {
    pub app_version: String,
    pub data_dir: String,
    pub asr_provider: String,
    pub summarizer_provider: String,
}

#[tauri::command]
pub fn get_app_info(state: State<'_, AppState>) -> AppInfo {
    let providers = state.providers.read().map(|g| g.clone());
    let (asr_provider, summarizer_provider) = match providers {
        Ok(providers) => (
            providers.asr.name().to_string(),
            providers.summarizer.name().to_string(),
        ),
        Err(_) => ("unknown".to_string(), "unknown".to_string()),
    };
    AppInfo {
        app_version: state.app_version.clone(),
        data_dir: state.data_dir.display().to_string(),
        asr_provider,
        summarizer_provider,
    }
}

#[tauri::command]
pub async fn start_class(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    title: Option<String>,
) -> Result<SessionDetail, AppError> {
    let settings = load_settings(state.config_store.clone(), app).await?;
    if settings.asr.provider == ProviderKind::Mimo && settings.asr.api_key.trim().is_empty() {
        return Err(AppError::new(
            ErrorScope::Session,
            "请先在设置页配置识别用的小米 MiMo API 密钥",
        ));
    }
    if settings.summarizer.provider == ProviderKind::Mimo
        && settings.summarizer.api_key.trim().is_empty()
    {
        return Err(AppError::new(
            ErrorScope::Session,
            "请先在设置页配置总结用的小米 MiMo API 密钥",
        ));
    }
    let options = crate::audio::CaptureOptions {
        device_name: (!settings.input_device.trim().is_empty())
            .then(|| settings.input_device.clone()),
        auto_gain: settings.auto_gain,
    };
    state.manager.start(title, options).await
}

#[tauri::command]
pub fn list_input_devices() -> Vec<String> {
    crate::audio::cpal_capture::list_input_devices()
}

#[tauri::command]
pub async fn end_class(state: State<'_, AppState>) -> Result<SessionSnapshot, AppError> {
    state.manager.end().await
}

#[tauri::command]
pub async fn get_current_session(
    state: State<'_, AppState>,
) -> Result<Option<SessionDetail>, AppError> {
    Ok(state.manager.get().await)
}

#[tauri::command]
pub async fn reset_session(state: State<'_, AppState>) -> Result<(), AppError> {
    state.manager.reset().await
}

#[tauri::command]
pub fn reveal_data_dir(state: State<'_, AppState>) -> Result<(), AppError> {
    std::process::Command::new("explorer")
        .arg(&state.data_dir)
        .spawn()
        .map_err(|e| AppError::new(ErrorScope::Storage, e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub async fn get_settings(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<AppSettings, AppError> {
    // 补发启动时的存储警告（setup 发出时前端监听可能尚未就绪，只发一次）
    let pending = state
        .startup_warnings
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default();
    for message in pending {
        crate::ipc::events::emit_storage_warning(&app, &message);
    }
    load_settings(state.config_store.clone(), app).await
}

// 最近一次总结（复位误触后仍可复制）
#[tauri::command]
pub async fn get_last_summary(state: State<'_, AppState>) -> Result<Option<String>, AppError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || store.read_last_summary())
        .await
        .map_err(join_err)?
        .map_err(|e| AppError::new(ErrorScope::Storage, e.0))
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, AppState>,
    settings: AppSettings,
) -> Result<(), AppError> {
    let store = state.config_store.clone();
    let to_save = settings.clone();
    tokio::task::spawn_blocking(move || store.save(&to_save))
        .await
        .map_err(join_err)?
        .map_err(|e| AppError::new(ErrorScope::Storage, e.0))?;
    let providers = build_providers(&settings);
    let mut guard = state
        .providers
        .write()
        .map_err(|e| AppError::new(ErrorScope::Session, e.to_string()))?;
    *guard = std::sync::Arc::new(providers);
    Ok(())
}

#[tauri::command]
pub async fn test_provider_connection(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    kind: String,
) -> Result<TestResult, AppError> {
    let settings = load_settings(state.config_store.clone(), app).await?;
    let config = match kind.as_str() {
        "asr" => settings.asr,
        "summarizer" => settings.summarizer,
        _ => {
            return Ok(TestResult {
                ok: false,
                message: "未知的配置项".to_string(),
            })
        }
    };
    // 总结没有 FunASR 实现，与 Provider 工厂一致回退到 MiMo
    let is_summary = kind.as_str() == "summarizer";
    let provider = if is_summary && config.provider == ProviderKind::Funasr {
        ProviderKind::Mimo
    } else {
        config.provider
    };
    Ok(match provider {
        ProviderKind::Mock => TestResult {
            ok: true,
            message: "Mock 连接正常".to_string(),
        },
        ProviderKind::Mimo => probe_mimo(&config).await,
        ProviderKind::Funasr => probe_funasr(&config).await,
    })
}

// 探测 FunASR 服务连通性
async fn probe_funasr(config: &crate::domain::settings::ProviderConfig) -> TestResult {
    let trimmed = config.base_url.trim().trim_end_matches('/');
    let url = if trimmed.is_empty() {
        crate::domain::settings::FUNASR_BASE_URL
    } else {
        trimmed
    };
    match crate::asr::funasr::probe(url).await {
        Ok(()) => TestResult {
            ok: true,
            message: "FunASR 服务连接正常".to_string(),
        },
        Err(err) => TestResult {
            ok: false,
            message: err.0,
        },
    }
}

// 探测 MiMo 接口连通性
async fn probe_mimo(config: &crate::domain::settings::ProviderConfig) -> TestResult {
    let api_key = config.api_key.trim();
    if api_key.is_empty() {
        return TestResult {
            ok: false,
            message: "请先填写 API Key".to_string(),
        };
    }
    // 本地 FunASR 地址不属于 MiMo，清空后按密钥推导
    let mut config = config.clone();
    let url = config.base_url.trim().to_string();
    if url.starts_with("ws://") || url.starts_with("wss://") {
        config.base_url = String::new();
    }
    let base_url = config.effective_base_url();
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            return TestResult {
                ok: false,
                message: format!("初始化失败：{e}"),
            }
        }
    };
    match client
        .get(format!("{base_url}/models"))
        .bearer_auth(api_key)
        .send()
        .await
    {
        Ok(response) => {
            if response.status().is_success() {
                TestResult {
                    ok: true,
                    message: "连接正常".to_string(),
                }
            } else {
                TestResult {
                    ok: false,
                    message: format!("接口返回 {}", response.status()),
                }
            }
        }
        Err(e) => TestResult {
            ok: false,
            message: format!("连接失败：{e}"),
        },
    }
}
