// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
pub mod alter;
pub mod anchor;
pub mod cache;
pub mod catalog;
pub mod commands;
pub mod db;
pub mod error;
pub mod hdd_writer;
pub mod locator;
pub mod logger;
pub mod metadata;
pub mod models;
pub mod play_monitor;
pub mod plugins;
pub mod recommend;
pub mod save_watch;
pub mod scanner;
pub mod state;
pub mod store;
pub mod transfer;
pub mod tray;

#[cfg(not(test))]
use std::sync::atomic::Ordering;
#[cfg(not(test))]
use tauri::{Emitter, Manager, WindowEvent};

#[cfg(not(test))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let app_version = app.package_info().version.to_string();
            logger::init(&app_version);

            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            logger::info("app", &format!("data_dir={}", data_dir.display()));
            let db = match db::Db::open(&data_dir.join("sakugame.db")) {
                Ok(db) => db,
                Err(e) => {
                    logger::error("db", &format!("打开数据库失败：{e}"));
                    return Err(Box::new(e));
                }
            };
            // v2：启动对账（缓存记录 vs 池内目录）+ 未完成任务转暂停
            if let Err(e) = cache::reconcile(&db) {
                logger::warn("startup", &format!("cache::reconcile 失败：{e}"));
            }
            // 启动时刷一遍目录监听忽略名单：将老格式或缺失时间回填为本次启动时间
            if let Err(e) = save_watch::load_blacklist_entries(&db) {
                logger::warn("startup", &format!("save_watch::load_blacklist_entries 失败：{e}"));
            }
            // 清理在库游戏下无用户数据的历史残留 missing 版本，并重算档案大小
            match store::cleanup_orphan_missing_versions(&db) {
                Ok(n) if n > 0 => logger::info("startup", &format!("已清理 {n} 条无用户数据的历史缺失版本")),
                Ok(_) => {}
                Err(e) => logger::warn("startup", &format!("cleanup_orphan_missing_versions 失败：{e}")),
            }
            // v2.1：先恢复回写包（writeback 的 running 收尾为 error），再走 v2 的 running → paused
            if let Ok(pool) = cache::pool_root(&db) {
                if let Err(e) = alter::recover_on_startup(&db, &pool) {
                    logger::warn("startup", &format!("alter::recover_on_startup 失败：{e}"));
                }
            }
            if let Err(e) = transfer::recover_on_startup(&db) {
                logger::warn("startup", &format!("transfer::recover_on_startup 失败：{e}"));
            }
            // 统一旧随笔配图目录到 SakuMeta/<repo_id>/<game_uuid>/user_notes/images/
            if let Err(e) = metadata::migrate_legacy_user_notes_layout(&db) {
                logger::warn("startup", &format!("随笔配图目录迁移失败：{e}"));
            }
            // v0.4.0：扫描 SakuPlugin/ 并重建激活词表 / 数据源注册表（失败不阻断启动）
            if let Err(e) = plugins::scan(&db) {
                logger::warn("startup", &format!("plugins::scan 失败：{e}"));
            }
            let state = state::AppState::new(db);
            // v0.5.0：注入 play://state 事件出口并启动游玩监控 supervisor（无会话时休眠）
            let play_app = app.handle().clone();
            state.play.attach(std::sync::Arc::new(move |ev| {
                let _ = play_app.emit(play_monitor::EVENT_STATE, ev);
            }));
            let engine = state.transfer.clone();
            app.manage(state);
            if let Err(e) = tray::init_tray(app.handle()) {
                logger::warn("tray", &format!("系统托盘初始化失败：{e}"));
            }
            transfer::spawn_scheduler(engine, app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                if let Some(state) = app.try_state::<state::AppState>() {
                    if state.allow_exit.load(Ordering::SeqCst) {
                        return;
                    }
                    if tray::get_close_to_tray(&state.db).unwrap_or(true) {
                        api.prevent_close();
                        let _ = window.hide();
                        tray::refresh_tray_status(app);
                        return;
                    }
                    if tray::query_transfer_summary(&state.db).active_total() > 0 {
                        api.prevent_close();
                        tray::request_app_exit(app);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_repositories,
            commands::check_repository,
            commands::add_repository,
            commands::update_repository,
            commands::delete_repository,
            commands::list_games,
            commands::get_game,
            commands::update_game,
            commands::set_game_user_rating,
            commands::update_version,
            commands::update_version_play_stats,
            commands::get_custom_languages,
            commands::add_custom_language,
            commands::count_versions_using_language,
            commands::delete_custom_language,
            commands::set_selected_version,
            commands::set_selected_executable,
            commands::list_executable_candidates,
            commands::create_manual_version,
            commands::add_manual_executable,
            commands::delete_manual_executable,
            commands::delete_version,
            commands::delete_game,
            commands::list_missing_games,
            commands::set_missing_game_resolved,
            commands::delete_missing_game,
            commands::list_blocklist,
            commands::unblock,
            commands::start_scan,
            commands::start_scan_all,
            commands::scan_single_game,
            commands::pause_scan,
            commands::resume_scan,
            commands::cancel_scan,
            commands::scan_status,
            commands::get_cache_config,
            commands::set_cache_config,
            commands::get_cache_usage,
            commands::get_eviction_plan,
            commands::get_eviction_plan_for_bytes,
            commands::submit_eviction_feedback,
            commands::draw_recommendations,
            commands::count_recommend_pool,
            commands::record_recommend_feedback,
            commands::clear_recommend_cooldown,
            commands::preflight_transfer,
            commands::start_transfer,
            commands::list_transfers,
            commands::get_version_transfer,
            commands::pause_transfer,
            commands::resume_transfer,
            commands::cancel_transfer,
            commands::retry_transfer,
            // v0.8.0：SSD → HDD 入库（archive）
            commands::preflight_archive_game,
            commands::start_archive_game,
            commands::retry_archive_failed_files,
            commands::remove_cache,
            commands::start_writeback,
            commands::get_writeback_plan,
            commands::detect_cache_changes,
            commands::confirm_writeback,
            commands::abort_writeback,
            commands::set_version_user_path,
            commands::get_alter_summary,
            commands::get_version_detected_user_paths,
            commands::probe_version_user_paths,
            commands::dismiss_detected_user_path,
            commands::get_save_watch_blacklist,
            commands::add_save_watch_blacklist_pattern,
            commands::remove_save_watch_blacklist_pattern,
            commands::reset_save_watch_blacklist,
            commands::ignore_save_watch_top_dir,
            commands::get_version_states,
            commands::launch_game,
            commands::get_repository_delete_preview,
            commands::get_game_delete_preview,
            commands::get_version_delete_preview,
            commands::get_network_config,
            commands::set_network_config,
            commands::get_markdown_default_enabled,
            commands::set_markdown_default_enabled,
            commands::get_changelog_display_style,
            commands::set_changelog_display_style,
            commands::get_steam_changelog_types,
            commands::set_steam_changelog_types,
            commands::get_close_to_tray,
            commands::set_close_to_tray,
            commands::confirm_exit_app,
            commands::search_metadata,
            commands::fetch_metadata,
            commands::detect_game_search_hint,
            commands::cancel_metadata_fetch,
            commands::resolve_metadata_conflict,
            commands::cancel_metadata_conflict,
            commands::check_game_videos,
            commands::update_game_metadata,
            commands::import_game_meta_image,
            commands::import_game_meta_image_from_url,
            commands::update_game_user_notes,
            commands::import_user_note_image,
            commands::import_user_note_image_from_url,
            commands::list_global_notes,
            commands::create_global_note,
            commands::update_global_note,
            commands::toggle_global_note_pin,
            commands::delete_global_note,
            commands::import_global_note_image,
            commands::import_global_note_image_from_url,
            commands::open_plugin_dir,
            commands::get_app_paths,
            commands::backup_database,
            commands::log_frontend_error,
            // v0.7.0 v2：Git 版本更新检测
            commands::check_app_update,
            commands::open_in_explorer,
            commands::open_repository_path,
            commands::open_version_path,
            commands::get_game_direct_links,
            commands::update_game_custom_links,
            commands::scan_plugins,
            commands::list_plugins,
            commands::set_plugin_enabled,
            commands::set_plugin_config,
            commands::plugin_python_status,
            commands::set_plugin_python_path,
            commands::get_active_catalog,
            commands::get_active_providers,
            commands::get_plugin_logs,
            // v0.7.0 v2：启动器插件（协议 §2 / §5）
            commands::list_active_launchers,
            commands::set_version_launch_config,
            commands::list_collections,
            commands::create_collection,
            commands::rename_collection,
            commands::delete_collection,
            commands::reorder_collections,
            commands::add_games_to_collection,
            commands::remove_games_from_collection,
            commands::set_game_collections,
            commands::set_collection_pinned,
            commands::set_collection_cover,
            commands::set_collection_cover_from_url,
            commands::clear_collection_cover,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        // v0.5.0：退出钩子 —— 游玩中会话的剩余增量必须在退出前 flush 落库
        if let tauri::RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<state::AppState>() {
                state.play.flush_all_on_exit();
            }
            logger::info("app", "SakuGame 退出");
        }
    });
}
