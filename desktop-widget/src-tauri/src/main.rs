// 入口：初始化插件、注册命令、启动常驻托盘、启动后端提醒定时器、防白屏握手。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod calendar;
mod commands;
mod config;
mod news;
mod reminders;
mod tray;
mod weather;

use commands::SettingsState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Emitter, Listener, Manager};
use tokio::sync::RwLock;

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // 单实例互斥：重复启动时只聚焦已开窗口，绝不新建窗口/托盘（基线红线：同一时刻只能跑一个实例）
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // 走统一显示逻辑（含屏幕外纠正），避免聚焦到屏幕外窗口仍「看不到」
            tray::show_main(app);
        }))
        .setup(|app| {
            let handle = app.handle().clone();

            // 加载本地配置
            let settings = config::load_settings(&handle);
            app.manage::<SettingsState>(Arc::new(RwLock::new(settings)));

            // 常驻托盘
            tray::build_tray(&handle)?;

            // 防白屏握手：前端首帧渲染完成后 emit("app-ready")，这里才 show 窗口。
            // 用 once 门闩保证只处理一次：事件若因任何原因重复触发，不会把用户已拖到
            // 新位置的窗口又拽回旧坐标。
            let h = handle.clone();
            let ready_done = Arc::new(AtomicBool::new(false));
            let ready_flag = ready_done.clone();
            let _ = handle.listen("app-ready", move |_event| {
                if ready_flag.swap(true, Ordering::SeqCst) {
                    return;
                }
                tray::restore_and_show(&h);
            });

            // 兜底：前端在模块加载早期 emit，事件可能早于 Rust listener / IPC 就绪而丢失，
            // 窗口会永远停在 visible:false（托盘有图标但桌面没窗口）。1.5s 后仍未显示
            // 则强制显示一次，彻底消除这个「有几率」出现的现象。
            let h_boot = handle.clone();
            let boot_flag = ready_done.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                // 握手已正常处理则不再插手（用户这段时间内主动隐藏到托盘属正常行为）
                if boot_flag.load(Ordering::SeqCst) {
                    return;
                }
                tray::show_if_hidden(&h_boot);
            });

            // 处理托盘「刷新天气」「设置」事件转发给前端
            let h_tray = handle.clone();
            handle.listen("tray-refresh", move |_| {
                let _ = h_tray.emit("refresh-weather", ());
            });
            let h_set = handle.clone();
            handle.listen("tray-settings", move |_| {
                let _ = h_set.emit("open-settings", ());
            });

            // 后端提醒定时器（每分钟检查天气变化 + 预设时间摘要）
            // 注意：.setup() 中不能用原生 tokio::spawn（runtime 未就绪会 panic），
            // 必须用 tauri::async_runtime::spawn 调度到 Tauri 管理的 Tokio runtime。
            let reminder_state = Arc::new(RwLock::new(reminders::ReminderState::new()));
            let h2 = handle.clone();
            tauri::async_runtime::spawn(async move {
                reminders::run_loop(h2, reminder_state).await;
            });

            // 每 30 分钟通知前端刷新天气（PRD 5.3）
            let h3 = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut iv = tokio::time::interval(std::time::Duration::from_secs(1800));
                iv.tick().await; // 跳过首次立即触发
                loop {
                    iv.tick().await;
                    let _ = h3.emit("refresh-weather", ());
                }
            });

            // 每 30 分钟刷新新闻（PRD 8.2）：后端清缓存 + 通知前端重拉
            let h4 = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut iv = tokio::time::interval(std::time::Duration::from_secs(1800));
                iv.tick().await; // 跳过首次立即触发
                loop {
                    iv.tick().await;
                    news::invalidate_news_cache();
                    let _ = h4.emit("refresh-news", ());
                }
            });

            Ok(())
        })
        // 关闭窗口 = 隐藏到托盘（常驻），真正退出走托盘「退出」
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            } else if let tauri::WindowEvent::Moved(pos) = event {
                // 拖动到新位置后持久化（Moved 携带物理像素坐标，直接存物理坐标，
                // 恢复时也用物理坐标，避免 Logical/Physical 换算在多 DPI / 多显示器下漂移）
                let app = window.app_handle();
                let _ = config::save_window_pos(&app, config::WindowPos { x: pos.x, y: pos.y });
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::fetch_weather,
            commands::fetch_news,
            commands::get_settings,
            commands::set_settings,
            commands::validate_rss,
            commands::add_time_reminder,
            commands::open_url,
            news::invalidate_news_cache
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {});
}
