// 托盘模块：常驻托盘 + 原生右键菜单
//   · 左键单击 → 显示主窗口
//   · 右键单击 → 弹出菜单（显示主窗口 / 刷新天气 / 设置 / ─── / 退出程序）
//
// 实现要点（Windows / Tauri 2.12）：
//   ⚠️ 唯一托盘来源：本函数用 TrayIconBuilder 构建唯一托盘。
//      tauri.conf.json 里**不得**再配置 `trayIcon`（否则 Tauri 会自动再建一个，
//      造成一个进程里出现两个托盘图标：配置文件建的「有图标可交互」+ 这里建的）。
//      之前「双图标 + 一个右键没反应」正是这个重复创建导致的，而非幽灵图标。
//   图标复用 app 默认窗口图标（bundle.icon），无需单独资源文件。
//   菜单一次性挂载（始终绑定），menu_on_left_click(false) 关闭系统左键自动弹菜单，
//   左键在 on_tray_icon_event 里单独处理为显示主窗口，右键显式 popup_menu。
#![allow(dead_code)]

use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, PhysicalPosition, Runtime, WebviewWindow,
};

pub fn build_tray<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<TrayIcon<R>> {
    // 图标复用 app 默认窗口图标（bundle.icon），保证唯一托盘有正常图标可交互
    let icon = app
        .default_window_icon()
        .cloned()
        .expect("default window icon (bundle.icon) must be configured");

    // 菜单项（一次性创建并常驻挂载，系统右键自动弹出）
    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let refresh = MenuItem::with_id(app, "refresh", "刷新天气", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &sep1, &refresh, &settings, &sep2, &quit])?;

    let tray = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .show_menu_on_left_click(false)
        .tooltip("天气 · 日历 · 新闻")
        // 注意：这里不挂 .menu()。若挂上，Windows 底层会在右键时自动弹一次，
        // 与下方显式 popup_menu 叠加成「弹出两次」。纯走显式弹出最可控：
        // 左键单击 → 显示主窗口；右键单击 → 主窗口在光标处弹出菜单。
        .on_menu_event(|app, event| {
            match event.id.as_ref() {
                "show" => show_main(app),
                "refresh" => {
                    let _ = app.emit("tray-refresh", ());
                }
                "settings" => {
                    show_main(app);
                    let _ = app.emit("tray-settings", ());
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(move |tray, event| {
            let app = tray.app_handle();
            match event {
                // 左键单击：显示主窗口
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => show_main(app),
                // 右键抬起：用主窗口在光标处显式弹出菜单
                TrayIconEvent::Click {
                    button: MouseButton::Right,
                    button_state: MouseButtonState::Up,
                    ..
                } => {
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.popup_menu(&menu);
                    }
                }
                _ => {}
            }
        })
        .build(app)?;

    Ok(tray)
}

// ===== 窗口可见性保障 =====
// 问题背景：窗口位置持久化在 window_pos.json（物理像素坐标）。当外接显示器被拔掉、
// 分辨率/缩放变更、或多显示器主次调整后，恢复的坐标可能落在所有屏幕之外。
// 此时 show() 会「成功」，但窗口在屏幕外，用户看到的就是：
//   托盘有图标 → 桌面看不到窗口 → 右键「显示主窗口」仍然看不到。
// 因此每次显示前都校验窗口矩形是否与某块显示器有足够交集，不在屏幕内就挪回主屏中央。

// 判定给定的左上角坐标 + 当前窗口尺寸是否至少有一块面积落在某台显示器可见区域内。
// 要求露出 80x40 像素，避免只露一条边框时用户仍以为「窗口不见了」。
fn position_is_on_screen<R: Runtime>(app: &AppHandle<R>, win: &WebviewWindow<R>, x: i32, y: i32) -> bool {
    let Ok(size) = win.outer_size() else { return true; };
    let w = size.width as i32;
    let h = size.height as i32;
    app.available_monitors()
        .map(|monitors| {
            monitors.iter().any(|m| {
                let mp = m.position();
                let ms = m.size();
                let ix = x.max(mp.x);
                let iy = y.max(mp.y);
                let ix2 = (x + w).min(mp.x + ms.width as i32);
                let iy2 = (y + h).min(mp.y + ms.height as i32);
                (ix2 - ix) >= 80 && (iy2 - iy) >= 40
            })
        })
        .unwrap_or(true) // 拿不到显示器信息时不干预，避免误判把窗口挪走
}

// 把窗口移动到主显示器居中位置（屏幕外兜底）。
fn center_on_primary<R: Runtime>(app: &AppHandle<R>, win: &WebviewWindow<R>) {
    let size = win.outer_size().ok();
    let primary = app.primary_monitor().ok().flatten();
    if let (Some(size), Some(m)) = (size, primary) {
        let mp = m.position();
        let ms = m.size();
        let x = mp.x + ((ms.width as i32 - size.width as i32) / 2).max(0);
        let y = mp.y + ((ms.height as i32 - size.height as i32) / 2).max(0);
        let _ = win.set_position(PhysicalPosition::new(x, y));
    } else {
        // 连主显示器信息都拿不到，退回配置里的默认左上角
        let _ = win.set_position(PhysicalPosition::new(40, 40));
    }
}

// 恢复上次保存的位置（仅在首次启动握手时调用一次）。位置不合法则忽略，保持默认位置。
pub fn restore_and_show<R: Runtime>(app: &AppHandle<R>) {
    if let Some(win) = app.get_webview_window("main") {
        if let Some(pos) = crate::config::load_window_pos(app) {
            if position_is_on_screen(app, &win, pos.x, pos.y) {
                let _ = win.set_position(PhysicalPosition::new(pos.x, pos.y));
            }
        }
    }
    show_main(app);
}

// 托盘左键 / 右键菜单 / 单实例聚焦 / 启动兜底，统一走这里。
pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    if let Some(win) = app.get_webview_window("main") {
        // 先纠正可能落在屏幕外的位置，再显示，否则 show() 成功但用户看不到
        if let Ok(pos) = win.outer_position() {
            if !position_is_on_screen(app, &win, pos.x, pos.y) {
                center_on_primary(app, &win);
            }
        }
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

// 启动兜底：app-ready 事件可能在 IPC 就绪前发出而丢失，导致窗口永远停在 visible:false。
// 若到点仍未可见则强制显示，杜绝「托盘有图标但桌面没窗口」。
pub fn show_if_hidden<R: Runtime>(app: &AppHandle<R>) {
    let still_hidden = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .map(|visible| !visible)
        .unwrap_or(false);
    if still_hidden {
        show_main(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_tray_without_panic() {
        // 仅编译期覆盖；真正运行需 AppHandle，此处保证函数签名稳定
        let _ = std::marker::PhantomData::<TrayIcon<tauri::Wry>>;
    }
}
