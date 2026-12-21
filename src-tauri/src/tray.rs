//! 系统托盘（最小化驻留、右键菜单、实时搬运状态与退出保护）。

#[cfg(not(test))]
use std::sync::atomic::Ordering;

#[cfg(not(test))]
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
#[cfg(not(test))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
#[cfg(not(test))]
use tauri::{Emitter, Manager};
use tauri::AppHandle;

use crate::db::Db;
use crate::error::AppResult;
#[cfg(not(test))]
use crate::logger;
#[cfg(not(test))]
use crate::models::TransferStatus;
#[cfg(not(test))]
use crate::state::AppState;
#[cfg(not(test))]
use crate::transfer;

pub const TRAY_ID: &str = "sakugame-tray";
pub const CLOSE_TO_TRAY_KEY: &str = "close_to_tray";

pub const EVENT_TRAY_NAVIGATE: &str = "tray://navigate";
pub const EVENT_TRAY_CONFIRM_EXIT: &str = "tray://confirm-exit";

#[cfg(not(test))]
const MENU_SHOW_MAIN: &str = "tray_show_main";
#[cfg(not(test))]
const MENU_OPEN_NOTES: &str = "tray_open_notes";
#[cfg(not(test))]
const MENU_OPEN_TRANSFER: &str = "tray_open_transfer";
#[cfg(not(test))]
const MENU_TOGGLE_PAUSE: &str = "tray_toggle_pause";
#[cfg(not(test))]
const MENU_STATUS_LINE: &str = "tray_status_line";
#[cfg(not(test))]
const MENU_QUIT_APP: &str = "tray_quit_app";

#[cfg(not(test))]
pub struct TrayState {
    pub toggle_pause_item: MenuItem<tauri::Wry>,
    pub status_item: MenuItem<tauri::Wry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayTransferSummary {
    pub running_or_queued: usize,
    pub waiting_confirm: usize,
    pub paused: usize,
    pub total_bytes: i64,
    pub written_bytes: i64,
}

impl TrayTransferSummary {
    pub fn active_total(&self) -> usize {
        self.running_or_queued + self.waiting_confirm
    }
}

/// 读取「关闭窗口时最小化到系统托盘」设置，缺省为 `true`。
pub fn get_close_to_tray(db: &Db) -> AppResult<bool> {
    Ok(db
        .get_setting(CLOSE_TO_TRAY_KEY)?
        .map(|raw| raw == "1" || raw.eq_ignore_ascii_case("true"))
        .unwrap_or(true))
}

/// 写入「关闭窗口时最小化到系统托盘」设置。
pub fn set_close_to_tray(db: &Db, enabled: bool) -> AppResult<bool> {
    db.set_setting(CLOSE_TO_TRAY_KEY, if enabled { "true" } else { "false" })?;
    Ok(enabled)
}

/// 唤起主窗口到前台并聚焦。
#[cfg(not(test))]
pub fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// 统计当前搬运/入库/回写任务摘要。
pub fn query_transfer_summary(db: &Db) -> TrayTransferSummary {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT status, total_bytes, written_bytes
             FROM transfer_tasks
             WHERE status IN ('queued','running','paused','waiting_confirm')",
        )?;
        let mut out = TrayTransferSummary::default();
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let status: String = r.get(0)?;
            let total: i64 = r.get(1)?;
            let written: i64 = r.get(2)?;
            match status.as_str() {
                "queued" | "running" => {
                    out.running_or_queued += 1;
                    out.total_bytes += total.max(0);
                    out.written_bytes += written.max(0).min(total.max(0));
                }
                "waiting_confirm" => {
                    out.waiting_confirm += 1;
                }
                "paused" => {
                    out.paused += 1;
                }
                _ => {}
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 纯函数：格式化托盘状态行、图标 Tooltip、暂停/恢复菜单文案及启用态。
pub fn format_tray_status(summary: &TrayTransferSummary) -> (String, String, String, bool) {
    if summary.running_or_queued > 0 {
        let pct = if summary.total_bytes > 0 {
            ((summary.written_bytes as f64 / summary.total_bytes as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as i64
        } else {
            0
        };
        let status_line = format!("状态：搬运中 {} 项（{}%）", summary.running_or_queued, pct);
        let tooltip = format!("SakuGame — 搬运中 {} 项（{}%）", summary.running_or_queued, pct);
        return (
            status_line,
            tooltip,
            "暂停全部搬运".to_string(),
            true,
        );
    }

    if summary.waiting_confirm > 0 {
        let status_line = format!("状态：待确认回写 {} 项", summary.waiting_confirm);
        let tooltip = format!("SakuGame — 待确认回写 {} 项", summary.waiting_confirm);
        return (
            status_line,
            tooltip,
            "暂停全部搬运".to_string(),
            false,
        );
    }

    if summary.paused > 0 {
        let status_line = format!("状态：已暂停 {} 项", summary.paused);
        let tooltip = format!("SakuGame — 已暂停 {} 项", summary.paused);
        return (
            status_line,
            tooltip,
            "恢复全部搬运".to_string(),
            true,
        );
    }

    (
        "状态：空闲".to_string(),
        "SakuGame".to_string(),
        "暂停全部搬运".to_string(),
        false,
    )
}

/// 刷新托盘菜单状态行、暂停/恢复按钮与悬停 Tooltip。
#[cfg(not(test))]
pub fn refresh_tray_status(app: &AppHandle) {
    let Some(app_state) = app.try_state::<AppState>() else {
        return;
    };
    let Some(tray_state) = app.try_state::<TrayState>() else {
        return;
    };

    let summary = query_transfer_summary(&app_state.db);
    let (status_line, tooltip, pause_label, pause_enabled) = format_tray_status(&summary);

    let _ = tray_state.status_item.set_text(&status_line);
    let _ = tray_state.toggle_pause_item.set_text(&pause_label);
    let _ = tray_state.toggle_pause_item.set_enabled(pause_enabled);

    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(&tooltip));
    }
}

#[cfg(test)]
pub fn refresh_tray_status(_app: &AppHandle) {}

/// 退出请求：存在活跃搬运任务时拉起主窗口弹二次确认，否则直接退出。
#[cfg(not(test))]
pub fn request_app_exit(app: &AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        let summary = query_transfer_summary(&state.db);
        let active = summary.active_total();
        if active > 0 {
            show_main_window(app);
            let _ = app.emit(EVENT_TRAY_CONFIRM_EXIT, active);
            return;
        }
        state.allow_exit.store(true, Ordering::SeqCst);
    }
    app.exit(0);
}

#[cfg(not(test))]
fn handle_toggle_pause(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let Ok(tasks) = transfer::list_tasks(&state.db) else {
        return;
    };

    let active_ids: Vec<i64> = tasks
        .iter()
        .filter(|t| matches!(t.status, TransferStatus::Running | TransferStatus::Queued))
        .map(|t| t.task_id)
        .collect();

    if !active_ids.is_empty() {
        for id in active_ids {
            if let Err(e) = transfer::pause_task(&state.transfer, id) {
                logger::warn("tray", &format!("暂停任务 #{id} 失败：{e}"));
            }
        }
    } else {
        let paused_ids: Vec<i64> = tasks
            .iter()
            .filter(|t| matches!(t.status, TransferStatus::Paused))
            .map(|t| t.task_id)
            .collect();
        for id in paused_ids {
            if let Err(e) = transfer::resume_task(&state.transfer, id) {
                logger::warn("tray", &format!("恢复任务 #{id} 失败：{e}"));
            }
        }
    }

    refresh_tray_status(app);
}

/// 初始化系统托盘图标与右键菜单。
#[cfg(not(test))]
pub fn init_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_main = MenuItem::with_id(app, MENU_SHOW_MAIN, "显示主界面", true, None::<&str>)?;
    let open_notes = MenuItem::with_id(app, MENU_OPEN_NOTES, "打开便签", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let open_transfer =
        MenuItem::with_id(app, MENU_OPEN_TRANSFER, "查看搬运队列", true, None::<&str>)?;
    let toggle_pause_item =
        MenuItem::with_id(app, MENU_TOGGLE_PAUSE, "暂停全部搬运", false, None::<&str>)?;
    let status_item = MenuItem::with_id(app, MENU_STATUS_LINE, "状态：空闲", false, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_app = MenuItem::with_id(app, MENU_QUIT_APP, "退出 SakuGame", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &show_main,
            &open_notes,
            &sep1,
            &open_transfer,
            &toggle_pause_item,
            &status_item,
            &sep2,
            &quit_app,
        ],
    )?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("SakuGame")
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                show_main_window(tray.app_handle());
            }
            _ => {}
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_SHOW_MAIN => {
                show_main_window(app);
            }
            MENU_OPEN_NOTES => {
                show_main_window(app);
                let _ = app.emit(EVENT_TRAY_NAVIGATE, "notes");
            }
            MENU_OPEN_TRANSFER => {
                show_main_window(app);
                let _ = app.emit(EVENT_TRAY_NAVIGATE, "transfer");
            }
            MENU_TOGGLE_PAUSE => {
                handle_toggle_pause(app);
            }
            MENU_QUIT_APP => {
                request_app_exit(app);
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    app.manage(TrayState {
        toggle_pause_item,
        status_item,
    });
    refresh_tray_status(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_status_formatting_covers_all_states() {
        let idle = TrayTransferSummary::default();
        assert_eq!(
            format_tray_status(&idle),
            (
                "状态：空闲".to_string(),
                "SakuGame".to_string(),
                "暂停全部搬运".to_string(),
                false
            )
        );

        let running = TrayTransferSummary {
            running_or_queued: 2,
            total_bytes: 1000,
            written_bytes: 640,
            ..Default::default()
        };
        assert_eq!(
            format_tray_status(&running),
            (
                "状态：搬运中 2 项（64%）".to_string(),
                "SakuGame — 搬运中 2 项（64%）".to_string(),
                "暂停全部搬运".to_string(),
                true
            )
        );

        let waiting = TrayTransferSummary {
            waiting_confirm: 1,
            ..Default::default()
        };
        assert_eq!(
            format_tray_status(&waiting),
            (
                "状态：待确认回写 1 项".to_string(),
                "SakuGame — 待确认回写 1 项".to_string(),
                "暂停全部搬运".to_string(),
                false
            )
        );

        let paused = TrayTransferSummary {
            paused: 3,
            ..Default::default()
        };
        assert_eq!(
            format_tray_status(&paused),
            (
                "状态：已暂停 3 项".to_string(),
                "SakuGame — 已暂停 3 项".to_string(),
                "恢复全部搬运".to_string(),
                true
            )
        );
    }

    #[test]
    fn close_to_tray_defaults_true_and_persists() {
        let dir = std::env::temp_dir().join(format!("sakugame_tray_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        assert!(get_close_to_tray(&db).unwrap());
        assert!(!set_close_to_tray(&db, false).unwrap());
        assert!(!get_close_to_tray(&db).unwrap());
        assert!(set_close_to_tray(&db, true).unwrap());
        assert!(get_close_to_tray(&db).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
