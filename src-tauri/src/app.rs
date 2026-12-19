// 应用装配：数据目录、Provider 工厂、会话编排启动
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager};

use crate::asr::funasr::FunasrAsrProvider;
use crate::asr::mimo::MimoAsrProvider;
use crate::asr::{AsrProvider, MockAsrProvider};
use crate::audio::cpal_capture::CpalCapture;
use crate::audio::{AudioCapture, MockAudioCapture};
use crate::domain::settings::{AppSettings, ProviderKind};
use crate::session::manager::{Providers, SessionManager, SharedProviders};
use crate::storage::config_store::ConfigStore;
use crate::storage::fs_store::FsSessionStore;
use crate::summarizer::mimo_flash::MimoFlashSummarizer;
use crate::summarizer::{MockSummarizer, SummarizerProvider};

// 全局应用状态
pub struct AppState {
    pub manager: SessionManager,
    pub config_store: ConfigStore,
    pub providers: SharedProviders,
    pub data_dir: PathBuf,
    pub app_version: String,
    pub store: Arc<dyn crate::storage::SessionStore>,
    // 启动读配置产生的存储警告（前端就绪后由 get_settings 补发 app:error）
    pub startup_warnings: Mutex<Vec<String>>,
}

// 按配置装配 Provider（识别：FunASR 本地 / 小米 MiMo / mock；总结：小米 MiMo / mock）
pub fn build_providers(settings: &AppSettings) -> Providers {
    let capture: Arc<dyn AudioCapture> = match settings.asr.provider {
        ProviderKind::Mock => Arc::new(MockAudioCapture::default()),
        ProviderKind::Mimo => Arc::new(CpalCapture),
        ProviderKind::Funasr => Arc::new(CpalCapture),
    };
    let asr: Arc<dyn AsrProvider> = match settings.asr.provider {
        ProviderKind::Mock => Arc::new(MockAsrProvider::default()),
        ProviderKind::Mimo => Arc::new(MimoAsrProvider::new(settings.asr.clone())),
        ProviderKind::Funasr => Arc::new(FunasrAsrProvider::new(settings.asr.clone())),
    };
    let summarizer: Arc<dyn SummarizerProvider> = match settings.summarizer.provider {
        ProviderKind::Mock => Arc::new(MockSummarizer::default()),
        ProviderKind::Mimo | ProviderKind::Funasr => {
            // 总结没有 FunASR 实现，回退到小米 MiMo；地址若是本地 WS 则重置，交给密钥推导
            let mut config = settings.summarizer.clone();
            let url = config.base_url.trim().to_string();
            if url.starts_with("ws://") || url.starts_with("wss://") {
                config.base_url = String::new();
            }
            Arc::new(MimoFlashSummarizer::new(config, settings.thinking))
        }
    };
    Providers {
        capture,
        asr,
        summarizer,
    }
}

pub fn setup(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    setup_tray(app)?;

    let config_store = ConfigStore::new(data_dir.join("config.json"));
    // 启动时检查一次配置（损坏文件已备份、坏密文已置空），警告推送给前端；
    // 前端监听可能尚未就绪，先记账，由 get_settings 补发
    let (settings, warnings) = config_store.load_with_warning();
    for message in &warnings {
        // 警告文案不含 API 密钥，可入日志（#12）
        log::warn!("存储警告：{message}");
        crate::ipc::events::emit_storage_warning(app.handle(), message);
    }
    let providers: SharedProviders = Arc::new(RwLock::new(Arc::new(build_providers(&settings))));
    let store: Arc<dyn crate::storage::SessionStore> = Arc::new(FsSessionStore::new(&data_dir));

    let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (manager, actor) = SessionManager::create(providers.clone(), store.clone(), sink);
    tauri::async_runtime::spawn(actor);

    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            crate::ipc::events::emit_ui_event(&handle, &event);
        }
    });

    app.manage(AppState {
        manager,
        config_store,
        providers,
        data_dir,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        store,
        startup_warnings: Mutex::new(warnings),
    });
    Ok(())
}

// 显示并置顶主窗口（托盘/单实例唤起共用）
pub fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

// 托盘图标：点击唤出主界面，右键菜单可退出
fn setup_tray(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let icon = app
        .default_window_icon()
        .ok_or("缺少应用图标")?
        .clone();

    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("ClassAssistant 课堂助手")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}
