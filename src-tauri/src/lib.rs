// 未接入的实现暂不告警（cpal / mimo 占位）
#![allow(dead_code)]

mod app;
mod asr;
mod audio;
mod domain;
mod error;
mod ipc;
mod session;
mod storage;
mod summarizer;

use domain::settings::CloseBehavior;
use tauri::Manager;
use tauri_plugin_log::{RotationStrategy, Target, TargetKind, TimezoneStrategy};

// 滚动文件日志（#12）：写到应用数据目录 logs/ 子目录（与会话数据同目录，
// 用户「打开数据目录」即可一并拿到日志提交）。打包成 Windows GUI 后没有控制台，
// 文件日志是「录了一节课没声音/识别中断/总结失败」唯一可查材料；
// 控制台目标仅开发期（npm run tauri dev）可见，打包后无人消费、无副作用。
fn init_file_log(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    app.handle().plugin(
        tauri_plugin_log::Builder::default()
            .timezone_strategy(TimezoneStrategy::UseLocal)
            // 默认 Trace 会把 tao 键盘等第三方噪声灌满日志，收到 Info
            .level(log::LevelFilter::Info)
            // 滚动：单文件超 1MB 归档，保留最近 5 份归档 + 当前文件
            .rotation_strategy(RotationStrategy::KeepSome(5))
            .max_file_size(1024 * 1024)
            .targets([
                Target::new(TargetKind::Folder {
                    path: data_dir.join("logs"),
                    file_name: Some("class-assistant".to_string()),
                }),
                Target::new(TargetKind::Stdout),
            ])
            .build(),
    )?;
    // 只记版本与目录，不打印任何配置（API 密钥绝不入日志）
    log::info!(
        "应用启动：版本 {}，数据目录 {}",
        env!("CARGO_PKG_VERSION"),
        data_dir.display()
    );
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例：再次启动时唤起已有窗口，而不是新开一个
        .plugin(tauri_plugin_single_instance::init(|handle, _args, _cwd| {
            app::show_window(handle);
        }))
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // 先起文件日志，后面初始化过程的告警/故障才有处可查
            init_file_log(app)?;
            app::setup(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let behavior = window
                    .state::<app::AppState>()
                    .config_store
                    .load()
                    .close_behavior;
                if behavior == CloseBehavior::Tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            ipc::commands::get_app_info,
            ipc::commands::start_class,
            ipc::commands::end_class,
            ipc::commands::get_current_session,
            ipc::commands::reset_session,
            ipc::commands::reveal_data_dir,
            ipc::commands::get_settings,
            ipc::commands::save_settings,
            ipc::commands::get_last_summary,
            ipc::commands::test_provider_connection,
            ipc::commands::list_input_devices,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
