//! Tauri 命令层：仓库配置、档案 / 版本读写、扫描控制、黑名单。
//! 依据：DSPlans/MVPv1.1技术规格.md §7（行为细则）、§8（IPC 协议）

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::alter;
use crate::anchor;
use crate::cache;
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::locator;
use crate::metadata;
use crate::plugins;
use crate::models::{
    AlterRef, AlterSummary, AppPathsInfo, BlocklistRow, CacheConfig, CacheUsage, CollectionRow,
    DeleteCachePreview, ExecutableRow, ExeCandidate, GameDetail, GameMetadataPatch, GameRow,
    GameVersionRow, LocatorKind, MetaImageKind, MetadataConflictChoice, MetadataCreators,
    MetadataDetailSection, MetadataFetchOutcome, MetadataSearchItem, MissingGameRow, NetworkConfig,
    NewRepository, RepositoryDeletePreview, RepositoryLocator, RepositoryRow, ScanPhase,
    ScanProgress, ScanScope, ScanSummary, SearchHint, TransferPreflight, TransferTaskView,
    UnblockOutcome, VersionState, VideoAvailability, WritebackCandidates,
};
use crate::play_monitor;
use crate::scanner::{self, ScanConfig, ScanControl};
use crate::state::{ActiveScan, AppState, ScanSlot};
use crate::store;
use crate::transfer;

// ---------------------------------------------------------------------------
// 仓库
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn list_repositories(state: State<'_, AppState>) -> AppResult<Vec<RepositoryRow>> {
    state.db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, share_name, relative_root, active_locator, last_scan_at, is_offline,
                    storage_type
             FROM repositories ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(RepositoryRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    share_name: r.get(2)?,
                    relative_root: r.get(3)?,
                    active_locator: r.get(4)?,
                    last_scan_at: r.get(5)?,
                    is_offline: r.get::<_, i64>(6)? != 0,
                    // v0.7.0：索引 7 = 仓库存储类型（旧库由 v14 迁移补齐，默认 hdd）
                    storage_type: r.get(7)?,
                    locators: Vec::new(),
                    resolved_path: None,
                    missing_count: 0,
                    missing_resolved_count: 0,
                })
            })?
            .filter_map(|r| r.ok())
            .collect::<Vec<_>>();

        let mut out = Vec::with_capacity(rows.len());
        for mut row in rows {
            row.locators = load_locators(conn, row.id)?;
            row.resolved_path = row.active_locator.as_ref().and_then(|kind| {
                row.locators
                    .iter()
                    .find(|l| &l.kind == kind)
                    .map(|l| l.path_template.clone())
            });
            let (mc, mrc) = count_missing_games(conn, row.id)?;
            row.missing_count = mc;
            row.missing_resolved_count = mrc;
            out.push(row);
        }
        Ok(out)
    })
}

#[tauri::command]
pub fn check_repository(state: State<'_, AppState>, repository_id: i64) -> AppResult<RepositoryRow> {
    state.db.with(|conn| {
        let mut repo = load_repository(conn, repository_id)?;
        repo.locators = load_locators(conn, repository_id)?;
        // D16：按可达性探测（盘符 → IP → 主机名）
        if let Some((kind, path)) = locator::resolve(&repo.locators) {
            conn.execute(
                "UPDATE repositories SET active_locator=?1, is_offline=0 WHERE id=?2",
                params![kind.as_str(), repository_id],
            )?;
            conn.execute(
                "UPDATE repository_locators SET last_ok_at=?1 WHERE repository_id=?2 AND kind=?3",
                params![Db::now(), repository_id, kind.as_str()],
            )?;
            repo.active_locator = Some(kind.as_str().to_string());
            repo.is_offline = false;
            repo.resolved_path = Some(path);
        } else {
            conn.execute(
                "UPDATE repositories SET is_offline=1 WHERE id=?1",
                params![repository_id],
            )?;
            repo.is_offline = true;
            repo.resolved_path = None;
        }
        Ok(repo)
    })
}

#[tauri::command]
pub fn add_repository(state: State<'_, AppState>, payload: NewRepository) -> AppResult<i64> {
    validate_new_repository(&payload)?;
    let name = repository_display_name(&payload);
    // v0.7.0：仓库路径与缓存池路径不得相同或互为父子目录（未配置缓存池时跳过）
    ensure_paths_disjoint_with_pool(&state.db, &locator_templates(&payload))?;
    // 分配缓存池槽位号（最小可用号，删库后空号复用）
    let slot = cache::alloc_slot(&state.db)?;

    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO repositories(
                name, share_name, relative_root, storage_type, created_at, is_offline, cache_slot)
             VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![
                name,
                payload.share_name,
                payload.relative_root,
                payload.storage_type,
                Db::now(),
                slot
            ],
        )?;
        let id = tx.last_insert_rowid();
        for loc in &payload.locators {
            tx.execute(
                "INSERT OR REPLACE INTO repository_locators(repository_id, kind, path_template)
                 VALUES(?1, ?2, ?3)",
                params![id, loc.kind, loc.path_template],
            )?;
        }
        tx.commit()?;
        Ok(id)
    })
}

#[tauri::command]
pub fn update_repository(
    state: State<'_, AppState>,
    repository_id: i64,
    payload: NewRepository,
) -> AppResult<()> {
    if is_scanning(&state) {
        return Err(AppError::ScanInProgress);
    }
    validate_new_repository(&payload)?;
    // v0.7.0：仓库路径与缓存池路径不得相同或互为父子目录（未配置缓存池时跳过）
    ensure_paths_disjoint_with_pool(&state.db, &locator_templates(&payload))?;
    // v0.7.0：切换仓库存储类型前，硬拦截「已缓存 / 在途任务 / 运行中游戏」
    let old_storage_type: String = state.db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT storage_type FROM repositories WHERE id=?1",
                params![repository_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(AppError::RepositoryNotFound(repository_id))?)
    })?;
    if old_storage_type != payload.storage_type {
        ensure_storage_type_switchable(&state.db, repository_id, |vid| state.play.busy(vid))?;
    }
    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let affected = tx.execute(
            "UPDATE repositories SET name=?1, share_name=?2, relative_root=?3, storage_type=?4
             WHERE id=?5",
            params![
                repository_display_name(&payload),
                payload.share_name,
                payload.relative_root,
                payload.storage_type,
                repository_id
            ],
        )?;
        if affected == 0 {
            return Err(AppError::RepositoryNotFound(repository_id));
        }
        // 档案只记相对路径（O3），改路径无需触碰档案
        tx.execute(
            "DELETE FROM repository_locators WHERE repository_id=?1",
            params![repository_id],
        )?;
        for loc in &payload.locators {
            tx.execute(
                "INSERT OR REPLACE INTO repository_locators(repository_id, kind, path_template)
                 VALUES(?1, ?2, ?3)",
                params![repository_id, loc.kind, loc.path_template],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

#[tauri::command]
pub fn delete_repository(state: State<'_, AppState>, repository_id: i64) -> AppResult<()> {
    if is_scanning(&state) {
        return Err(AppError::ScanInProgress);
    }
    let db = &state.db;
    // v2：有在途搬运任务时拒绝（否则任务会往正在被删的路径里写）
    let active: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE repository_id=?1
             AND status IN ('queued','running','paused')",
            params![repository_id],
            |r| r.get(0),
        )?)
    })?;
    if active > 0 {
        return Err(AppError::InvalidInput(
            "该仓库还有搬运任务，请先取消任务再删除".into(),
        ));
    }
    // v0.7.0：仓库下有正在运行的游戏时拒绝删除（进程还在写盘，删元数据等于丢档）
    let version_ids = db.with(|conn| repo_version_ids(conn, repository_id))?;
    if version_ids.iter().any(|vid| state.play.busy(*vid)) {
        return Err(AppError::InvalidInput(
            "该仓库还有正在运行的游戏，请先停止游戏再删除".into(),
        ));
    }
    // v2：连带清理该仓库在缓存池中的目录（R{槽位号}）
    // v0.7.0：仅 HDD 仓库清理缓存池；SSD 仓库原地直玩，不碰缓存池，也不因未配置缓存池报错
    let repo: Option<(i64, String)> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT COALESCE(cache_slot, id), storage_type FROM repositories WHERE id=?1",
                params![repository_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    })?;
    let Some((slot, storage_type)) = repo else {
        return Err(AppError::RepositoryNotFound(repository_id));
    };
    if storage_type != "ssd" {
        if let Ok(pool) = cache::pool_root(db) {
            let dir = cache::repo_dir(&pool, slot);
            if dir.exists() {
                std::fs::remove_dir_all(scanner::extend_path(&dir))?;
            }
        }
    }
    // v0.3.0：同步销毁该档案库下的 SakuMeta/<repo_id>/
    metadata::cleanup_repo_meta(repository_id);
    db.with(|conn| {
        // 档案随仓库级联删除（O5）
        let affected = conn.execute(
            "DELETE FROM repositories WHERE id=?1",
            params![repository_id],
        )?;
        if affected == 0 {
            return Err(AppError::RepositoryNotFound(repository_id));
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// 档案
// ---------------------------------------------------------------------------

/// 档案行查询（v0.5.0：改为 `LEFT JOIN game_metadata`，列索引被 `map_game_row` 按位置消费，
/// **新增列只能追加在尾部、不得插队**）。
///
/// 索引对照见 `map_game_row`：`0..=12` 档案自身 → `13` tags_json / `14` rating / `15` cover_local →
/// `16` has_cached_version → `17..=24` 元数据搜索字段 → `25` archive_time_secs →
/// `26` series_name（v0.6.0，所属系列名搜索字段）→ `27` meta_fetched（v0.6.0 v3，元数据获取状态）→
/// `28` repo_storage_type（v0.7.0，所属仓库类型 hdd / ssd）。
const GAME_ROW_SQL: &str = "SELECT g.id, g.repository_id, g.relative_path, g.layout, g.display_name,
        g.game_code, g.cover_path, g.size_bytes, g.status, g.selected_version_id, g.updated_at,
        (SELECT COUNT(*) FROM game_versions v WHERE v.game_id = g.id AND v.status = 'ok'),
        (SELECT v.display_name FROM game_versions v WHERE v.id = g.selected_version_id AND v.status = 'ok'),
        gm.tags_json,
        gm.rating,
        gm.cover_local,
        EXISTS (
            SELECT 1 FROM game_versions gv
            JOIN cache_entries ce ON ce.version_id = gv.id
            WHERE gv.game_id = g.id AND gv.status = 'ok' AND ce.status = 'ok'
        ),
        gm.workno,
        gm.title,
        gm.work_type,
        gm.age_category,
        gm.release_date,
        gm.maker_name,
        gm.maker_id,
        gm.creators_json,
        (SELECT MAX(v.anchor_created_at) FROM game_versions v
         WHERE v.game_id = g.id AND v.status = 'ok'),
        gm.series_name,
        CASE WHEN gm.game_id IS NOT NULL AND gm.source <> 'manual' THEN 1 ELSE 0 END AS meta_fetched,
        r.storage_type
   FROM games g
   LEFT JOIN game_metadata gm ON gm.game_id = g.id
   JOIN repositories r ON r.id = g.repository_id";

#[tauri::command]
pub fn list_games(
    state: State<'_, AppState>,
    repository_id: Option<i64>,
) -> AppResult<Vec<GameRow>> {
    state.db.with(|conn| {
        let sql = format!(
            "{GAME_ROW_SQL}
             WHERE g.status = 'ok' AND (?1 IS NULL OR g.repository_id = ?1)
             ORDER BY g.display_name COLLATE NOCASE ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows: Vec<GameRow> = stmt
            .query_map(params![repository_id], map_game_row)?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);
        // v0.6.0 v3：有效版本语言汇总一次性查出（避免逐行 N+1）
        let languages = load_all_game_languages(conn)?;
        for row in rows.iter_mut() {
            row.version_languages = languages.get(&row.id).cloned().unwrap_or_default();
        }
        Ok(rows)
    })
}

#[tauri::command]
pub fn get_game(state: State<'_, AppState>, game_id: i64) -> AppResult<GameDetail> {
    state.db.with(|conn| {
        let sql = format!("{GAME_ROW_SQL} WHERE g.id=?1");
        let mut row = conn
            .prepare(&sql)?
            .query_row(params![game_id], map_game_row)
            .optional()?
            .ok_or(AppError::GameNotFound(game_id))?;
        // v0.6.0 v3：单游戏有效版本语言汇总（详情页展示用）
        row.version_languages = load_game_languages(conn, game_id)?;

        let versions = load_versions(conn, game_id)?;
        let abs = absolute_path(conn, &row)?;
        let meta = metadata::load_game_metadata(conn, game_id)?;
        // v0.6.0 v2：「我的随笔」独立存 games.user_notes_json，与在线元数据互不影响
        let user_notes = load_user_notes(conn, game_id)?;
        // v0.6.0：row 即将被 move 进 GameDetail，先按当前激活词表解析展示标签项
        let meta_tag_items = crate::catalog::catalog().display_tag_items(&row.meta_tag_ids);
        Ok(GameDetail {
            row,
            versions,
            absolute_path: abs,
            metadata: meta,
            meta_tag_items,
            user_notes,
        })
    })
}

#[tauri::command]
pub fn update_game(
    state: State<'_, AppState>,
    game_id: i64,
    display_name: String,
    game_code: Option<String>,
    cover_path: Option<String>,
) -> AppResult<()> {
    state.db.with(|conn| {
        let affected = conn.execute(
            "UPDATE games SET display_name=?1, game_code=?2, cover_path=?3, updated_at=?4 WHERE id=?5",
            params![
                display_name,
                game_code.filter(|s| !s.trim().is_empty()),
                cover_path.filter(|s| !s.trim().is_empty()),
                Db::now(),
                game_id
            ],
        )?;
        if affected == 0 {
            return Err(AppError::GameNotFound(game_id));
        }
        Ok(())
    })
}

#[tauri::command]
pub fn update_version(
    state: State<'_, AppState>,
    version_id: i64,
    display_name: String,
    note: Option<String>,
    languages: Option<Vec<String>>,
) -> AppResult<()> {
    let name = display_name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::InvalidInput("版本名称不能为空".into()));
    }
    state.db.with(|conn| {
        let now = Db::now();
        let note = note.filter(|s| !s.trim().is_empty());
        // v0.6.0 v2：`languages` 为 None 时保持原值，避免其它调用点误清空语言
        let affected = match languages {
            Some(langs) => {
                let json = languages_json_of(&langs);
                conn.execute(
                    "UPDATE game_versions SET display_name=?1, note=?2, languages_json=?3,
                        updated_at=?4 WHERE id=?5",
                    params![name, note, json, now, version_id],
                )?
            }
            None => conn.execute(
                "UPDATE game_versions SET display_name=?1, note=?2, updated_at=?3 WHERE id=?4",
                params![name, note, now, version_id],
            )?,
        };
        if affected == 0 {
            return Err(AppError::VersionNotFound(version_id));
        }
        Ok(())
    })
}

/// 语言列表 → 入库 JSON（规范化后序列化；序列化失败兜底空数组）。
fn languages_json_of(langs: &[String]) -> String {
    let normalized = normalize_languages(langs.to_vec());
    serde_json::to_string(&normalized).unwrap_or_else(|_| "[]".to_string())
}

// ---------------------------------------------------------------------------
// v0.6.0 v2：自定义语言词表（全局共享，存 settings.custom_languages）
// ---------------------------------------------------------------------------

/// 默认语言词表（内置，不可删除）；与前端 `DEFAULT_LANGS` 严格一致。
const DEFAULT_LANGUAGES: [&str; 6] = ["机翻", "AI", "汉化", "官中", "日文", "英文"];

const CUSTOM_LANGUAGES_KEY: &str = "custom_languages";

/// 读取自定义语言词表（顺序即用户添加顺序）
fn read_custom_languages(db: &Db) -> AppResult<Vec<String>> {
    Ok(parse_json_string_list(db.get_setting(CUSTOM_LANGUAGES_KEY)?))
}

#[tauri::command]
pub fn get_custom_languages(state: State<'_, AppState>) -> AppResult<Vec<String>> {
    read_custom_languages(&state.db)
}

/// 新增自定义语言：trim 后校验空值与重名（含默认 6 项，ASCII 大小写不敏感）。
fn add_custom_language_impl(db: &Db, name: &str) -> AppResult<Vec<String>> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::InvalidInput("语言名称不能为空".into()));
    }
    if DEFAULT_LANGUAGES
        .iter()
        .any(|builtin| builtin.eq_ignore_ascii_case(&name))
    {
        return Err(AppError::InvalidInput(format!(
            "「{name}」是内置语言，无需重复添加"
        )));
    }
    let mut list = read_custom_languages(db)?;
    if list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&name))
    {
        return Err(AppError::InvalidInput(format!(
            "自定义语言「{name}」已存在"
        )));
    }
    list.push(name);
    db.set_setting(CUSTOM_LANGUAGES_KEY, &languages_json_of(&list))?;
    Ok(list)
}

#[tauri::command]
pub fn add_custom_language(state: State<'_, AppState>, name: String) -> AppResult<Vec<String>> {
    add_custom_language_impl(&state.db, &name)
}

/// 统计全库有多少个版本使用了该语言（含 `missing` 记录，与删除清理口径一致）。
fn count_versions_using_language_impl(db: &Db, name: &str) -> AppResult<usize> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(0);
    }
    db.with(|conn| {
        let mut stmt = conn.prepare("SELECT languages_json FROM game_versions")?;
        let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
        let mut count = 0usize;
        for raw in rows.flatten() {
            if parse_json_string_list(raw).iter().any(|item| item == name) {
                count += 1;
            }
        }
        Ok(count)
    })
}

#[tauri::command]
pub fn count_versions_using_language(
    state: State<'_, AppState>,
    name: String,
) -> AppResult<usize> {
    count_versions_using_language_impl(&state.db, &name)
}

/// 删除自定义语言：事务内从 settings 移除，并级联清除所有版本上的该语言。
fn delete_custom_language_impl(db: &Db, name: &str) -> AppResult<Vec<String>> {
    let name = name.trim().to_string();
    if name.is_empty()
        || DEFAULT_LANGUAGES
            .iter()
            .any(|builtin| builtin.eq_ignore_ascii_case(&name))
    {
        return Err(AppError::InvalidInput("内置语言不可删除".into()));
    }
    let mut list = read_custom_languages(db)?;
    list.retain(|existing| !existing.eq_ignore_ascii_case(&name));
    let settings_json = languages_json_of(&list);
    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let rows: Vec<(i64, String)> = {
            let mut stmt = tx.prepare("SELECT id, languages_json FROM game_versions")?;
            let collected: Vec<(i64, String)> = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default()))
                })?
                .filter_map(|r| r.ok())
                .collect();
            collected
        };
        for (version_id, raw) in rows {
            let langs = parse_json_string_list(Some(raw));
            if !langs.iter().any(|item| item == &name) {
                continue;
            }
            let kept: Vec<String> = langs.into_iter().filter(|item| item != &name).collect();
            tx.execute(
                "UPDATE game_versions SET languages_json=?1 WHERE id=?2",
                params![
                    serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_string()),
                    version_id
                ],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
            params![CUSTOM_LANGUAGES_KEY, settings_json],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(list)
}

#[tauri::command]
pub fn delete_custom_language(
    state: State<'_, AppState>,
    name: String,
) -> AppResult<Vec<String>> {
    delete_custom_language_impl(&state.db, &name)
}

/// v0.5.0：手动编辑版本的游玩次数与累计时长
///
/// 版本处于「启动中 / 游玩中」时拒绝，避免手动保存与后台计时互相覆写。
#[tauri::command]
pub fn update_version_play_stats(
    state: State<'_, AppState>,
    version_id: i64,
    play_count: i64,
    play_duration_secs: i64,
) -> AppResult<()> {
    play_monitor::validate_play_stats(play_count, play_duration_secs)?;
    state.play.ensure_stats_editable(version_id)?;
    state.db.with(|conn| {
        let affected = conn.execute(
            "UPDATE game_versions SET play_count=?1, play_duration_secs=?2, updated_at=?3
              WHERE id=?4",
            params![play_count, play_duration_secs, Db::now(), version_id],
        )?;
        if affected == 0 {
            return Err(AppError::VersionNotFound(version_id));
        }
        Ok(())
    })
}

#[tauri::command]
pub fn set_selected_version(
    state: State<'_, AppState>,
    game_id: i64,
    version_id: i64,
) -> AppResult<()> {
    state.db.with(|conn| {
        let belongs: Option<i64> = conn
            .query_row(
                "SELECT id FROM game_versions WHERE id=?1 AND game_id=?2",
                params![version_id, game_id],
                |r| r.get(0),
            )
            .optional()?;
        if belongs.is_none() {
            return Err(AppError::VersionNotFound(version_id));
        }
        conn.execute(
            "UPDATE games SET selected_version_id=?1, updated_at=?2 WHERE id=?3",
            params![version_id, Db::now(), game_id],
        )?;
        Ok(())
    })
}

#[tauri::command]
pub fn set_selected_executable(
    state: State<'_, AppState>,
    version_id: i64,
    executable_id: i64,
) -> AppResult<()> {
    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let game_id: Option<i64> = tx
            .query_row(
                "SELECT game_id FROM game_versions WHERE id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(game_id) = game_id else {
            return Err(AppError::VersionNotFound(version_id));
        };
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM game_version_executables WHERE id=?1 AND version_id=?2",
                params![executable_id, version_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(AppError::ExecutableNotFound(executable_id));
        }
        let now = Db::now();
        // 启动项在每个版本内唯一（各版本可各自保留自己的启动项配置）
        tx.execute(
            "UPDATE game_version_executables SET is_selected=0 WHERE version_id=?1",
            params![version_id],
        )?;
        tx.execute(
            "UPDATE game_version_executables SET is_selected=1, invalid=0 WHERE id=?1",
            params![executable_id],
        )?;
        // 设置启动项同时把该版本设为当前版本
        tx.execute(
            "UPDATE games SET selected_version_id=?1, updated_at=?2 WHERE id=?3",
            params![version_id, now, game_id],
        )?;
        tx.commit()?;
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// 版本（手动）
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn list_executable_candidates(
    state: State<'_, AppState>,
    repository_id: i64,
    relative_path: String,
    max_depth: Option<u32>,
) -> AppResult<Vec<ExeCandidate>> {
    let root = resolve_repository(&state.db, repository_id)?;
    let rel = normalize_rel_arg(&relative_path);
    let base = join_rel(Path::new(&root), &rel);
    if !base.is_dir() {
        return Err(AppError::InvalidInput(format!("目录不存在：{rel}")));
    }
    let mut out = Vec::new();
    collect_exes(&base, &rel, 0, max_depth.unwrap_or(2), &mut out);
    out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(out)
}

#[tauri::command]
pub fn create_manual_version(
    state: State<'_, AppState>,
    game_id: i64,
    relative_path: String,
    executable_relative_path: String,
    display_name: Option<String>,
    languages: Option<Vec<String>>,
) -> AppResult<i64> {
    let rel = normalize_rel_arg(&relative_path);
    let exe_rel = normalize_rel_arg(&executable_relative_path);
    // v0.6.0 v2：新建版本时一并写入语言；None 表示不动（复用时保持原值 / 新行落空数组）
    let langs_json = languages.map(|l| languages_json_of(&l));

    let (repository_id, game_rel): (i64, String) = state.db.with(|conn| {
        conn.query_row(
            "SELECT repository_id, relative_path FROM games WHERE id=?1",
            params![game_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(AppError::GameNotFound(game_id))
    })?;

    // 目录必须是该游戏目录自身或其子目录
    if rel != game_rel && !rel.starts_with(&format!("{game_rel}/")) {
        return Err(AppError::InvalidInput(
            "版本目录必须位于该游戏目录之下".into(),
        ));
    }
    // 启动项必须位于该版本目录之下（允许更深层，用于兜底不规范结构）
    if !exe_rel.starts_with(&format!("{rel}/")) {
        return Err(AppError::InvalidInput(
            "启动项必须位于该版本目录之下".into(),
        ));
    }

    let root = resolve_repository(&state.db, repository_id)?;
    let dir = join_rel(Path::new(&root), &rel);
    if !dir.is_dir() {
        return Err(AppError::InvalidInput(format!("目录不存在：{rel}")));
    }
    let exe_path = join_rel(Path::new(&root), &exe_rel);
    if !exe_path.is_file() {
        return Err(AppError::InvalidInput(format!("文件不存在：{exe_rel}")));
    }

    let label = rel.rsplit('/').next().unwrap_or(&rel).to_string();
    let shown = display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| label.clone());
    let file_name = exe_rel.rsplit('/').next().unwrap_or(&exe_rel).to_string();
    let size = std::fs::metadata(&exe_path).map(|m| m.len()).unwrap_or(0);

    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let now = Db::now();
        // 同路径的已存在版本直接复用（避免重复）
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM game_versions WHERE game_id=?1 AND relative_path=?2",
                params![game_id, rel],
                |r| r.get(0),
            )
            .optional()?;

        let version_id = match existing {
            Some(id) => {
                tx.execute(
                    "UPDATE game_versions SET source='manual', status='ok', updated_at=?1 WHERE id=?2",
                    params![now, id],
                )?;
                if let Some(json) = langs_json.as_deref() {
                    tx.execute(
                        "UPDATE game_versions SET languages_json=?1 WHERE id=?2",
                        params![json, id],
                    )?;
                }
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                        note, game_type, size_bytes, source, status, created_at, updated_at,
                        languages_json)
                     VALUES(?1, ?2, ?3, ?4, NULL, 'folder', 0, 'manual', 'ok', ?5, ?5, ?6)",
                    params![
                        game_id,
                        rel,
                        label,
                        shown,
                        now,
                        langs_json.as_deref().unwrap_or("[]")
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };

        tx.execute(
            "INSERT OR REPLACE INTO game_version_executables(version_id, relative_path, file_name,
                size_bytes, is_selected, source, invalid, created_at)
             VALUES(?1, ?2, ?3, ?4, 0, 'manual', 0, ?5)",
            params![version_id, exe_rel, file_name, size as i64, now],
        )?;
        tx.execute(
            "UPDATE game_version_executables SET is_selected=0 WHERE version_id=?1",
            params![version_id],
        )?;
        tx.execute(
            "UPDATE game_version_executables SET is_selected=1 WHERE version_id=?1 AND relative_path=?2",
            params![version_id, exe_rel],
        )?;
        tx.execute(
            "UPDATE games SET selected_version_id=?1, updated_at=?2 WHERE id=?3",
            params![version_id, now, game_id],
        )?;
        tx.commit()?;
        Ok(version_id)
    })
}

#[tauri::command]
pub fn add_manual_executable(
    state: State<'_, AppState>,
    version_id: i64,
    relative_path: String,
) -> AppResult<i64> {
    let exe_rel = normalize_rel_arg(&relative_path);
    let (repository_id, version_rel): (i64, String) = state.db.with(|conn| {
        conn.query_row(
            "SELECT g.repository_id, v.relative_path
             FROM game_versions v JOIN games g ON g.id = v.game_id WHERE v.id=?1",
            params![version_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(AppError::VersionNotFound(version_id))
    })?;

    if !exe_rel.starts_with(&format!("{version_rel}/")) {
        return Err(AppError::InvalidInput(
            "启动项必须位于该版本目录之下".into(),
        ));
    }
    let root = resolve_repository(&state.db, repository_id)?;
    let exe_path = join_rel(Path::new(&root), &exe_rel);
    if !exe_path.is_file() {
        return Err(AppError::InvalidInput(format!("文件不存在：{exe_rel}")));
    }
    let file_name = exe_rel.rsplit('/').next().unwrap_or(&exe_rel).to_string();
    let size = std::fs::metadata(&exe_path).map(|m| m.len()).unwrap_or(0);

    state.db.with(|conn| {
        // 同路径已有行（scan 或 manual）→ 直接复用：不改 source，避免把扫描行改成手动行后重扫删掉
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM game_version_executables WHERE version_id=?1 AND relative_path=?2",
                params![version_id, exe_rel],
                |r| r.get(0),
            )
            .optional()?;
        match existing {
            Some(id) => {
                conn.execute(
                    "UPDATE game_version_executables SET size_bytes=?1, invalid=0 WHERE id=?2",
                    params![size as i64, id],
                )?;
                Ok(id)
            }
            None => {
                conn.execute(
                    "INSERT INTO game_version_executables(version_id, relative_path, file_name,
                        size_bytes, is_selected, source, invalid, created_at)
                     VALUES(?1, ?2, ?3, ?4, 0, 'manual', 0, ?5)",
                    params![version_id, exe_rel, file_name, size as i64, Db::now()],
                )?;
                Ok(conn.last_insert_rowid())
            }
        }
    })
}

/// 删除手动指定的启动项（扫描候选不可删，由重扫自动维护）。
/// 删除的是当前选中项时，回退选中首条有效候选；没有候选则置空（启动按钮随之为不可用）。
#[tauri::command]
pub fn delete_manual_executable(
    state: State<'_, AppState>,
    version_id: i64,
    executable_id: i64,
) -> AppResult<()> {
    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let row: Option<(String, bool)> = tx
            .query_row(
                "SELECT source, is_selected FROM game_version_executables
                 WHERE id=?1 AND version_id=?2",
                params![executable_id, version_id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        let Some((source, selected)) = row else {
            return Err(AppError::ExecutableNotFound(executable_id));
        };
        if source != "manual" {
            return Err(AppError::InvalidInput(
                "扫描发现的候选不能手动删除（重新扫描会自动维护）".into(),
            ));
        }

        tx.execute(
            "DELETE FROM game_version_executables WHERE id=?1",
            params![executable_id],
        )?;

        if selected {
            tx.execute(
                "UPDATE game_version_executables SET is_selected=0 WHERE version_id=?1",
                params![version_id],
            )?;
            let next: Option<i64> = tx
                .query_row(
                    "SELECT id FROM game_version_executables
                     WHERE version_id=?1 AND invalid=0 ORDER BY id LIMIT 1",
                    params![version_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(next_id) = next {
                tx.execute(
                    "UPDATE game_version_executables SET is_selected=1 WHERE id=?1",
                    params![next_id],
                )?;
            }
        }

        tx.commit()?;
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// 删除（黑名单）
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn delete_version(state: State<'_, AppState>, version_id: i64) -> AppResult<()> {
    // v0.7.0：运行中 / 有在途任务时直接拦截，避免删掉正在写盘的版本
    let blocked: &str = "当前游戏正在运行或存在搬运/回写任务，请先停止后再删除";
    if state.play.busy(version_id) {
        return Err(AppError::InvalidInput(blocked.into()));
    }
    let active: i64 = state.db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE version_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![version_id],
            |r| r.get(0),
        )?)
    })?;
    if active > 0 {
        return Err(AppError::InvalidInput(blocked.into()));
    }

    let mut cached_dirs: Vec<String> = Vec::new();
    state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT v.game_id, v.relative_path FROM game_versions v WHERE v.id=?1",
                params![version_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((game_id, version_rel)) = row else {
            return Err(AppError::VersionNotFound(version_id));
        };

        let repository_id: i64 = tx.query_row(
            "SELECT repository_id FROM games WHERE id=?1",
            params![game_id],
            |r| r.get(0),
        )?;

        // v0.7.0：先记下该版本在缓存池内的落点，事务提交后联动清理池内副本
        cached_dirs = {
            let mut stmt =
                tx.prepare("SELECT dest_rel FROM cache_entries WHERE version_id=?1")?;
            let it = stmt.query_map(params![version_id], |r| r.get::<_, String>(0))?;
            it.filter_map(|r| r.ok()).collect()
        };

        let now = Db::now();
        tx.execute(
            "INSERT OR REPLACE INTO blocklist(repository_id, kind, relative_path, created_at)
             VALUES(?1, 'version', ?2, ?3)",
            params![repository_id, version_rel, now],
        )?;
        tx.execute(
            "DELETE FROM game_versions WHERE id=?1",
            params![version_id],
        )?;

        // 删除的是当前选中版本 → 回退到剩余第一个，无则清空
        let selected: Option<i64> = tx
            .query_row(
                "SELECT selected_version_id FROM games WHERE id=?1",
                params![game_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if selected == Some(version_id) {
            let next: Option<i64> = tx
                .query_row(
                    "SELECT id FROM game_versions WHERE game_id=?1
                     ORDER BY version_label COLLATE NOCASE ASC LIMIT 1",
                    params![game_id],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute(
                "UPDATE games SET selected_version_id=?1 WHERE id=?2",
                params![next, game_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    })?;
    // 缓存池未配置 / 目录已不存在时静默跳过；源文件与 SakuAlter 一律不动
    cleanup_cached_dirs(&state.db, &cached_dirs)?;
    Ok(())
}

#[tauri::command]
pub fn delete_game(state: State<'_, AppState>, game_id: i64) -> AppResult<()> {
    // v0.7.0：档案下任一版本运行中 / 有在途任务时直接拦截
    let blocked: &str = "当前游戏正在运行或存在搬运/回写任务，请先停止后再删除";
    let version_ids = state.db.with(|conn| game_version_ids(conn, game_id))?;
    if version_ids.iter().any(|vid| state.play.busy(*vid)) {
        return Err(AppError::InvalidInput(blocked.into()));
    }
    let active: i64 = state.db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![game_id],
            |r| r.get(0),
        )?)
    })?;
    if active > 0 {
        return Err(AppError::InvalidInput(blocked.into()));
    }

    let mut cached_dirs: Vec<String> = Vec::new();
    let meta_target: Option<(i64, Option<String>)> = state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let row: Option<(i64, String, Option<String>)> = tx
            .query_row(
                "SELECT repository_id, relative_path, game_uuid FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((repository_id, game_rel, game_uuid)) = row else {
            return Err(AppError::GameNotFound(game_id));
        };

        // v0.7.0：先记下该档案所有版本的缓存池落点，事务提交后联动清理
        cached_dirs = {
            let mut stmt = tx.prepare(
                "SELECT ce.dest_rel FROM cache_entries ce
                 JOIN game_versions v ON v.id = ce.version_id
                 WHERE v.game_id=?1",
            )?;
            let it = stmt.query_map(params![game_id], |r| r.get::<_, String>(0))?;
            it.filter_map(|r| r.ok()).collect()
        };

        let now = Db::now();
        // 只写一条档案记录：档案被拉黑后，其下版本目录自然不会参与扫描。
        // 已被单独拉黑的版本记录保持原样（便于恢复档案时排除这些版本）。
        tx.execute(
            "INSERT OR REPLACE INTO blocklist(repository_id, kind, relative_path, created_at)
             VALUES(?1, 'game', ?2, ?3)",
            params![repository_id, game_rel, now],
        )?;
        tx.execute("DELETE FROM games WHERE id=?1", params![game_id])?;
        tx.commit()?;
        Ok(Some((repository_id, game_uuid)))
    })?;
    // 缓存池未配置 / 目录已不存在时静默跳过；源文件与 SakuAlter 一律不动
    cleanup_cached_dirs(&state.db, &cached_dirs)?;
    if let Some((repo_id, Some(guuid))) = meta_target {
        metadata::cleanup_game_meta(repo_id, &guuid);
        // v0.6.0 v2：随笔配图目录独立于在线元数据媒体，需单独清理
        metadata::cleanup_game_user_notes(repo_id, &guuid);
    }
    Ok(())
}

/// 列出某仓库下所有失效的游戏档案（游戏标识层丢失）
#[tauri::command]
pub fn list_missing_games(
    state: State<'_, AppState>,
    repository_id: i64,
) -> AppResult<Vec<MissingGameRow>> {
    state.db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, repository_id, relative_path, display_name, game_code, missing_resolved, updated_at
             FROM games
             WHERE repository_id=?1 AND status='missing'
             ORDER BY updated_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![repository_id], |r| {
                Ok(MissingGameRow {
                    id: r.get(0)?,
                    repository_id: r.get(1)?,
                    relative_path: r.get(2)?,
                    display_name: r.get(3)?,
                    game_code: r.get(4)?,
                    missing_resolved: r.get::<_, i64>(5)? != 0,
                    updated_at: r.get(6)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

/// 切换失效游戏档案的「已找回」划线标记（仅持久化标识，不删除记录）
#[tauri::command]
pub fn set_missing_game_resolved(
    state: State<'_, AppState>,
    game_id: i64,
    resolved: bool,
) -> AppResult<()> {
    state.db.with(|conn| {
        let affected = conn.execute(
            "UPDATE games SET missing_resolved=?1 WHERE id=?2 AND status='missing'",
            params![if resolved { 1i64 } else { 0i64 }, game_id],
        )?;
        if affected == 0 {
            return Err(AppError::GameNotFound(game_id));
        }
        Ok(())
    })
}

/// 永久删除一条失效游戏档案记录（不进入黑名单，同时清理对应 SakuMeta）
#[tauri::command]
pub fn delete_missing_game(state: State<'_, AppState>, game_id: i64) -> AppResult<()> {
    let meta_target: Option<(i64, Option<String>)> = state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let row: Option<(i64, Option<String>, String)> = tx
            .query_row(
                "SELECT repository_id, game_uuid, status FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((repository_id, game_uuid, status)) = row else {
            return Err(AppError::GameNotFound(game_id));
        };
        if status != "missing" {
            return Err(AppError::InvalidInput("仅失效记录可通过此操作删除".into()));
        }
        tx.execute("DELETE FROM games WHERE id=?1", params![game_id])?;
        tx.commit()?;
        Ok(Some((repository_id, game_uuid)))
    })?;
    if let Some((repo_id, Some(guuid))) = meta_target {
        metadata::cleanup_game_meta(repo_id, &guuid);
        // v0.6.0 v2：随笔配图目录独立于在线元数据媒体，需单独清理
        metadata::cleanup_game_user_notes(repo_id, &guuid);
    }
    Ok(())
}

#[tauri::command]
pub fn list_blocklist(state: State<'_, AppState>) -> AppResult<Vec<BlocklistRow>> {
    state.db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, repository_id, kind, relative_path, created_at
             FROM blocklist ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(BlocklistRow {
                    id: r.get(0)?,
                    repository_id: r.get(1)?,
                    kind: r.get(2)?,
                    relative_path: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

/// 取消拉黑。返回是否已**立即**恢复（不再等下次扫描）。
#[tauri::command]
pub fn unblock(state: State<'_, AppState>, blocklist_id: i64) -> AppResult<UnblockOutcome> {
    let (kind, relative_path, repository_id): (String, String, i64) = state.db.with(|conn| {
        conn.query_row(
            "SELECT kind, relative_path, repository_id FROM blocklist WHERE id=?1",
            params![blocklist_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(AppError::BlocklistNotFound(blocklist_id))
    })?;

    // 先解除拉黑（即使后续恢复失败，记录也应删除）
    state.db.with(|conn| {
        conn.execute("DELETE FROM blocklist WHERE id=?1", params![blocklist_id])?;
        Ok(())
    })?;

    if kind == "game" {
        return Ok(try_restore(&state.db, repository_id, &relative_path));
    }

    // 版本：档案未被拉黑才有地方恢复
    let game_rel = relative_path
        .split('/')
        .next()
        .unwrap_or(&relative_path)
        .to_string();
    let game_exists: Option<i64> = state.db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT id FROM games WHERE repository_id=?1 AND relative_path=?2",
                params![repository_id, game_rel],
                |r| r.get(0),
            )
            .optional()?)
    })?;
    if game_exists.is_none() {
        return Ok(UnblockOutcome {
            restored: false,
            message: "该档案当前处于删除状态；恢复档案后此版本会一并生效".into(),
        });
    }
    Ok(try_restore(&state.db, repository_id, &game_rel))
}

/// 立即恢复一个游戏（单档案枚举 + 落库，走与「档案重扫」相同的保护规则）
fn try_restore(db: &Db, repository_id: i64, game_rel: &str) -> UnblockOutcome {
    match restore_inner(db, repository_id, game_rel) {
        Ok(message) => UnblockOutcome {
            restored: true,
            message,
        },
        Err(message) => UnblockOutcome {
            restored: false,
            message,
        },
    }
}

fn restore_inner(db: &Db, repository_id: i64, game_rel: &str) -> Result<String, String> {
    let root = resolve_repository(db, repository_id)
        .map_err(|_| "仓库当前不可达，将在下次扫描时恢复".to_string())?;
    if !join_rel(Path::new(&root), game_rel).is_dir() {
        return Err("仓库中已找不到该目录，无法恢复".to_string());
    }

    let config = load_scan_config(db);
    let (entry, _warnings) = scanner::scan_one_game(Path::new(&root), game_rel, &config);

    let existing: Option<i64> = db
        .with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id FROM games WHERE repository_id=?1 AND relative_path=?2",
                    params![repository_id, game_rel],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .map_err(|e| e.to_string())?;

    match existing {
        // 档案仍在（恢复某个版本）→ 只刷新该档案
        Some(game_id) => store::apply_single(db, game_id, &entry)
            .map(|_| "已恢复到档案".to_string())
            .map_err(|e| format!("恢复失败：{e}")),
        // 档案已被删除（恢复整个档案）→ 重新建档
        None => store::apply_report(db, repository_id, std::slice::from_ref(&entry), false)
            .map(|_| "已恢复到主页".to_string())
            .map_err(|e| format!("恢复失败：{e}")),
    }
}

// ---------------------------------------------------------------------------
// 扫描控制（D9 / D10）
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn start_scan(
    app: AppHandle,
    state: State<'_, AppState>,
    repository_id: i64,
) -> AppResult<u64> {
    let db = state.db.clone();
    let slot = state.scan.clone();
    let root = resolve_repository(&db, repository_id)?;
    let start_index: u32 = db.with(|conn| {
        let v: Option<i64> = conn
            .query_row(
                "SELECT next_index FROM scan_checkpoints WHERE repository_id=?1",
                params![repository_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.unwrap_or(0).max(0) as u32)
    })?;

    let (job_id, control, last) = begin_job(&db, &slot, repository_id)?;
    insert_job_row(&db, repository_id)?;

    let app2 = app.clone();
    let db2 = db.clone();
    let slot2 = slot.clone();
    std::thread::spawn(move || {
        run_full_scan(
            app2, db2, slot2, repository_id, job_id, control, last, start_index, root,
        );
    });
    Ok(job_id)
}

#[tauri::command]
pub fn scan_single_game(
    app: AppHandle,
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<u64> {
    let db = state.db.clone();
    let slot = state.scan.clone();

    let (repository_id, game_rel): (i64, String) = db.with(|conn| {
        conn.query_row(
            "SELECT repository_id, relative_path FROM games WHERE id=?1",
            params![game_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(AppError::GameNotFound(game_id))
    })?;
    let root = resolve_repository(&db, repository_id)?;

    let (job_id, control, last) = begin_job(&db, &slot, repository_id)?;
    insert_job_row(&db, repository_id)?;

    let app2 = app.clone();
    let db2 = db.clone();
    let slot2 = slot.clone();
    std::thread::spawn(move || {
        run_single_scan(
            app2, db2, slot2, repository_id, game_id, job_id, control, last, root, game_rel,
        );
    });
    Ok(job_id)
}

#[tauri::command]
pub fn pause_scan(state: State<'_, AppState>) -> AppResult<()> {
    let guard = state.scan.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    let active = guard.active.as_ref().ok_or(AppError::NoActiveScan)?;
    active.control.set_paused(true);

    // 落断点：已完成数（D10）
    let done = active
        .last
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.done))
        .unwrap_or(0);
    state.db.with(|conn| {
        conn.execute(
            "INSERT OR REPLACE INTO scan_checkpoints(repository_id, next_index, total_entries, committed_games, updated_at)
             VALUES(?1, ?2, ?3, 0, ?4)",
            params![active.repository_id, done as i64, done as i64, Db::now()],
        )?;
        conn.execute(
            "UPDATE scan_jobs SET status='paused' WHERE repository_id=?1 AND status='running'",
            params![active.repository_id],
        )?;
        Ok(())
    })?;
    Ok(())
}

#[tauri::command]
pub fn resume_scan(state: State<'_, AppState>) -> AppResult<()> {
    let guard = state.scan.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    let active = guard.active.as_ref().ok_or(AppError::NoActiveScan)?;
    active.control.set_paused(false);
    state.db.with(|conn| {
        conn.execute(
            "UPDATE scan_jobs SET status='running' WHERE repository_id=?1 AND status='paused'",
            params![active.repository_id],
        )?;
        Ok(())
    })?;
    Ok(())
}

#[tauri::command]
pub fn cancel_scan(state: State<'_, AppState>) -> AppResult<()> {
    let guard = state.scan.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    let active = guard.active.as_ref().ok_or(AppError::NoActiveScan)?;
    active.control.cancel();
    // 清除断点（D10：取消 = 从头再来）
    state.db.with(|conn| {
        conn.execute(
            "DELETE FROM scan_checkpoints WHERE repository_id=?1",
            params![active.repository_id],
        )?;
        Ok(())
    })?;
    Ok(())
}

#[tauri::command]
pub fn scan_status(state: State<'_, AppState>) -> AppResult<Option<ScanProgress>> {
    let guard = state.scan.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    let Some(active) = guard.active.as_ref() else {
        return Ok(None);
    };
    let mut p = active
        .last
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or(ScanProgress {
            job_id: active.job_id,
            repository_id: active.repository_id,
            done: 0,
            total: 0,
            found_games: 0,
            current: None,
            phase: ScanPhase::Idle,
            warnings: 0,
            scope: ScanScope::Full,
        });
    if active.control.signal() == scanner::ControlSignal::Paused {
        p.phase = ScanPhase::Paused;
    }
    Ok(Some(p))
}

// ---------------------------------------------------------------------------
// 扫描执行
// ---------------------------------------------------------------------------

fn begin_job(
    db: &Db,
    slot: &Arc<Mutex<ScanSlot>>,
    repository_id: i64,
) -> AppResult<(u64, ScanControl, Arc<Mutex<Option<ScanProgress>>>)> {
    let _ = db;
    let mut guard = slot.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    if guard.active.is_some() {
        return Err(AppError::ScanBusy);
    }
    let job_id = guard.alloc_job_id();
    let control = ScanControl::new();
    let last: Arc<Mutex<Option<ScanProgress>>> = Arc::new(Mutex::new(None));
    guard.active = Some(ActiveScan {
        job_id,
        repository_id,
        control: control.clone(),
        last: last.clone(),
    });
    Ok((job_id, control, last))
}

fn insert_job_row(db: &Db, repository_id: i64) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "INSERT INTO scan_jobs(repository_id, started_at, status) VALUES(?1, ?2, 'running')",
            params![repository_id, Db::now()],
        )?;
        Ok(())
    })
}

fn release_job(slot: &Arc<Mutex<ScanSlot>>, job_id: u64) {
    if let Ok(mut guard) = slot.lock() {
        if guard
            .active
            .as_ref()
            .map(|a| a.job_id == job_id)
            .unwrap_or(false)
        {
            guard.active = None;
        }
    }
}

fn persist_progress(last: &Arc<Mutex<Option<ScanProgress>>>, p: &ScanProgress) {
    if let Ok(mut g) = last.lock() {
        *g = Some(p.clone());
    }
}

fn save_checkpoint_every(db: &Db, repository_id: i64, done: u32, total: u32) {
    let _ = db.with(|conn| {
        conn.execute(
            "INSERT OR REPLACE INTO scan_checkpoints(repository_id, next_index, total_entries, committed_games, updated_at)
             VALUES(?1, ?2, ?3, 0, ?4)",
            params![repository_id, done as i64, total as i64, Db::now()],
        )?;
        Ok(())
    });
}

fn finish_cancelled(app: &AppHandle, db: &Db, repository_id: i64, job_id: u64) {
    let _ = db.with(|conn| {
        conn.execute(
            "DELETE FROM scan_checkpoints WHERE repository_id=?1",
            params![repository_id],
        )?;
        conn.execute(
            "UPDATE scan_jobs SET status='cancelled', finished_at=?1
             WHERE repository_id=?2 AND status IN ('running','paused')",
            params![Db::now(), repository_id],
        )?;
        Ok(())
    });
    let _ = app.emit(
        "scan://failed",
        serde_json::json!({ "job_id": job_id, "message": "扫描已取消" }),
    );
}

fn finish_failed(app: &AppHandle, db: &Db, repository_id: i64, job_id: u64, err: &str) {
    let _ = db.with(|conn| {
        conn.execute(
            "UPDATE scan_jobs SET status='failed', finished_at=?1, error_message=?2
             WHERE repository_id=?3 AND status IN ('running','paused')",
            params![Db::now(), err, repository_id],
        )?;
        Ok(())
    });
    let _ = app.emit(
        "scan://failed",
        serde_json::json!({ "job_id": job_id, "message": err }),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_full_scan(
    app: AppHandle,
    db: Arc<Db>,
    slot: Arc<Mutex<ScanSlot>>,
    repository_id: i64,
    job_id: u64,
    control: ScanControl,
    last: Arc<Mutex<Option<ScanProgress>>>,
    start_index: u32,
    root: String,
) {
    let mut config = load_scan_config(&db);
    // v2.1：全库扫描允许按锚点跳过未变化的版本；单档案 / 续扫传空 map（强制重扫）
    config.known_anchors = anchor::load_anchor_map(&db, repository_id);
    let mut last_emit = Instant::now();
    let mut last_saved = 0u32;

    let result = scanner::scan_repository(
        Path::new(&root),
        &config,
        &control,
        start_index,
        |ev| {
            let progress = ScanProgress {
                job_id,
                repository_id,
                done: ev.done,
                total: ev.total,
                found_games: ev.found,
                current: ev.current.map(|s| s.to_string()),
                phase: ScanPhase::Scanning,
                warnings: 0,
                scope: ScanScope::Full,
            };
            persist_progress(&last, &progress);
            // 节流 ≥100ms（§7.2）
            if last_emit.elapsed() >= Duration::from_millis(100) {
                let _ = app.emit("scan://progress", &progress);
                last_emit = Instant::now();
            }
            // 每 50 条落一次断点（避免频繁写库）
            if ev.done - last_saved >= 50 {
                save_checkpoint_every(&db, repository_id, ev.done, ev.total);
                last_saved = ev.done;
            }
        },
    );

    let cancelled =
        result.cancelled || control.signal() == scanner::ControlSignal::Cancelled;
    if cancelled {
        finish_cancelled(&app, &db, repository_id, job_id);
        release_job(&slot, job_id);
        return;
    }

    let warnings = result.report.warnings;
    match store::apply_report(
        &db,
        repository_id,
        &result.report.games,
        start_index == 0,
    ) {
        Ok(outcome) => {
            // v2.1：落库后同步锚点（每个版本都落；只读盘 / 网络失败只计告警，不影响扫描结果）
            let anchor_report = anchor::sync_repository(&db, Path::new(&root), repository_id)
                .unwrap_or_default();
            // v0.3.0：对 missing 档案进行跨库 .SakuAnchor.json 核查，找不到则销毁对应 SakuMeta
            if start_index == 0 {
                metadata::reconcile_missing_games_meta(&db, repository_id);
            }
            let warning_total = warnings.total() + anchor_report.failed;
            let _ = db.with(|conn| {
                conn.execute(
                    "DELETE FROM scan_checkpoints WHERE repository_id=?1",
                    params![repository_id],
                )?;
                conn.execute(
                    "UPDATE repositories SET last_scan_at=?1, is_offline=0 WHERE id=?2",
                    params![Db::now(), repository_id],
                )?;
                conn.execute(
                    "UPDATE scan_jobs SET status='done', finished_at=?1, found_count=?2, warning_count=?3
                     WHERE repository_id=?4 AND status IN ('running','paused')",
                    params![
                        Db::now(),
                        (outcome.added + outcome.updated) as i64,
                        warning_total as i64,
                        repository_id
                    ],
                )?;
                Ok(())
            });
            let summary = ScanSummary {
                job_id,
                repository_id,
                found_count: result.report.games.len() as u32,
                added: outcome.added,
                updated: outcome.updated,
                missing: outcome.missing,
                warning_count: warning_total,
                root_loose_files: warnings.root_loose_files,
                truncated_with_version_dirs: warnings.truncated_with_version_dirs,
                enum_failed: warnings.enum_failed,
                anchor_failed: anchor_report.failed,
                scope: ScanScope::Full,
            };
            let _ = app.emit("scan://finished", &summary);
        }
        Err(e) => finish_failed(&app, &db, repository_id, job_id, &e.to_string()),
    }
    release_job(&slot, job_id);
}

#[allow(clippy::too_many_arguments)]
fn run_single_scan(
    app: AppHandle,
    db: Arc<Db>,
    slot: Arc<Mutex<ScanSlot>>,
    repository_id: i64,
    game_id: i64,
    job_id: u64,
    control: ScanControl,
    last: Arc<Mutex<Option<ScanProgress>>>,
    root: String,
    game_rel: String,
) {
    let config = load_scan_config(&db);

    let progress = ScanProgress {
        job_id,
        repository_id,
        done: 0,
        total: 1,
        found_games: 0,
        current: Some(game_rel.clone()),
        phase: ScanPhase::Scanning,
        warnings: 0,
        scope: ScanScope::Single,
    };
    persist_progress(&last, &progress);
    let _ = app.emit("scan://progress", &progress);

    if control.signal() == scanner::ControlSignal::Cancelled {
        finish_cancelled(&app, &db, repository_id, job_id);
        release_job(&slot, job_id);
        return;
    }

    let (game, warnings) = scanner::scan_one_game(Path::new(&root), &game_rel, &config);
    let direction = root_display(&root);

    // 目录已不存在 → 标记 missing 并明确报错，不静默
    let dir = join_rel(Path::new(&root), &game_rel);
    if !dir.is_dir() {
        let now = Db::now();
        let _ = db.with(|conn| {
            conn.execute(
                "UPDATE games SET status='missing', updated_at=?1 WHERE id=?2",
                params![now, game_id],
            )?;
            conn.execute(
                "UPDATE game_versions SET status='missing', updated_at=?1
                 WHERE game_id=?2 AND status='ok' AND source != 'manual'",
                params![now, game_id],
            )?;
            Ok(())
        });
        finish_failed(
            &app,
            &db,
            repository_id,
            job_id,
            &format!("目录已不存在：{direction}\\{game_rel}"),
        );
        release_job(&slot, job_id);
        return;
    }

    match store::apply_single(&db, game_id, &game) {
        Ok(outcome) => {
            // v2.1：单档案重扫仅同步该档案的锚点，避免扫动同仓库其他条目
            let anchor_report = anchor::sync_game(&db, Path::new(&root), game_id)
                .unwrap_or_default();
            let warning_total = warnings.total() + anchor_report.failed;
            let _ = db.with(|conn| {
                conn.execute(
                    "UPDATE repositories SET last_scan_at=?1, is_offline=0 WHERE id=?2",
                    params![Db::now(), repository_id],
                )?;
                conn.execute(
                    "UPDATE scan_jobs SET status='done', finished_at=?1, found_count=1, warning_count=?2
                     WHERE repository_id=?3 AND status IN ('running','paused')",
                    params![Db::now(), warning_total as i64, repository_id],
                )?;
                Ok(())
            });
            let summary = ScanSummary {
                job_id,
                repository_id,
                found_count: 1,
                added: outcome.added,
                updated: outcome.updated,
                missing: outcome.missing,
                warning_count: warning_total,
                root_loose_files: warnings.root_loose_files,
                truncated_with_version_dirs: warnings.truncated_with_version_dirs,
                enum_failed: warnings.enum_failed,
                anchor_failed: anchor_report.failed,
                scope: ScanScope::Single,
            };
            let _ = app.emit("scan://finished", &summary);
        }
        Err(e) => finish_failed(&app, &db, repository_id, job_id, &e.to_string()),
    }
    release_job(&slot, job_id);
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 解析库里存的 JSON 字符串数组（语言词表等）；NULL 或解析失败一律兜底为空数组。
fn parse_json_string_list(raw: Option<String>) -> Vec<String> {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

/// 语言词表规范化：trim、丢弃空串、按首次出现去重（保留用户选择顺序）。
fn normalize_languages(langs: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(langs.len());
    for raw in langs {
        let name = raw.trim();
        if name.is_empty() || out.iter().any(|existing| existing == name) {
            continue;
        }
        out.push(name.to_string());
    }
    out
}

/// 读取「我的随笔」分段内容（`games.user_notes_json`）；解析失败兜底为空数组。
fn load_user_notes(conn: &Connection, game_id: i64) -> AppResult<Vec<MetadataDetailSection>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT user_notes_json FROM games WHERE id=?1",
            params![game_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default())
}

// ---------------------------------------------------------------------------
// v0.6.0 v3：版本语言汇总（语言字段进入筛选 / 详情页展示）
// ---------------------------------------------------------------------------

/// 版本语言词表固定顺序（与前端 `LanguageMultiSelect.vue` 的 `DEFAULT_LANGS` 同序）
const DEFAULT_LANGUAGE_ORDER: [&str; 6] = ["机翻", "AI", "汉化", "官中", "日文", "英文"];

/// 版本语言规范化 + 排序：去空、去重；词表内按固定顺序，词表外按首次出现顺序追加在尾部。
fn order_languages(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for item in raw {
        let name = item.trim();
        if name.is_empty() || seen.iter().any(|existing| existing.as_str() == name) {
            continue;
        }
        seen.push(name.to_string());
    }
    let mut ordered = Vec::with_capacity(seen.len());
    for preset in DEFAULT_LANGUAGE_ORDER {
        if seen.iter().any(|name| name.as_str() == preset) {
            ordered.push(preset.to_string());
        }
    }
    ordered.extend(
        seen.into_iter()
            .filter(|name| !DEFAULT_LANGUAGE_ORDER.contains(&name.as_str())),
    );
    ordered
}

/// 单游戏有效版本语言汇总（详情页用；仅 `status='ok'` 版本）
fn load_game_languages(conn: &Connection, game_id: i64) -> AppResult<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT languages_json FROM game_versions WHERE game_id=?1 AND status='ok'")?;
    let rows = stmt.query_map(params![game_id], |r| r.get::<_, String>(0))?;
    let mut raw: Vec<String> = Vec::new();
    for row in rows {
        raw.extend(parse_json_string_list(Some(row?)));
    }
    Ok(order_languages(raw))
}

/// 全库有效版本语言汇总（主页列表用；一次查询，避免 N+1）
fn load_all_game_languages(conn: &Connection) -> AppResult<HashMap<i64, Vec<String>>> {
    let mut stmt =
        conn.prepare("SELECT game_id, languages_json FROM game_versions WHERE status='ok'")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut acc: HashMap<i64, Vec<String>> = HashMap::new();
    for row in rows {
        let (game_id, json) = row?;
        acc.entry(game_id)
            .or_default()
            .extend(parse_json_string_list(Some(json)));
    }
    Ok(acc
        .into_iter()
        .map(|(game_id, raw)| (game_id, order_languages(raw)))
        .collect())
}

fn map_game_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GameRow> {
    // 索引 13：`LEFT JOIN` 后未刮削档案整行为 NULL，必须按 Option 读
    let tags_json: Option<String> = r.get(13)?;
    let tag_ids: Vec<String> = tags_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    // v0.4.0：库里存的是词表 `genre_id`，主页卡片直出中文原名（GameCard.vue 零改动）
    let meta_tags = crate::catalog::catalog().display_tag_list(&tag_ids);
    let release_date: Option<String> = r.get(21)?;
    let creators_json: Option<String> = r.get(24)?;
    let meta_creators: Option<MetadataCreators> = creators_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    Ok(GameRow {
        id: r.get(0)?,
        repository_id: r.get(1)?,
        relative_path: r.get(2)?,
        layout: r.get(3)?,
        display_name: r.get(4)?,
        game_code: r.get(5)?,
        cover_path: r.get(6)?,
        size_bytes: r.get(7)?,
        status: r.get(8)?,
        selected_version_id: r.get(9)?,
        updated_at: r.get(10)?,
        version_count: r.get(11)?,
        selected_version_label: r.get(12)?,
        meta_tags,
        meta_rating: r.get(14)?,
        meta_cover_path: r.get(15)?,
        has_cached_version: r.get::<_, i64>(16)? != 0,
        meta_workno: r.get(17)?,
        meta_title: r.get(18)?,
        meta_work_type: r.get(19)?,
        meta_age_category: r.get(20)?,
        meta_release_year: parse_release_year(release_date.as_deref()),
        meta_maker_name: r.get(22)?,
        meta_maker_id: r.get(23)?,
        meta_tag_ids: tag_ids,
        meta_creators,
        // 索引 25：v0.5.0 主页档案时间排序（游戏级最新锚点创建时间，Unix 秒）
        archive_time_secs: r.get(25)?,
        meta_release_date_key: parse_release_date_key(release_date.as_deref()),
        // 索引 26：v0.6.0 所属系列名（搜索字段）
        meta_series_name: r.get(26)?,
        // 索引 27：v0.6.0 v3 元数据获取状态（在线来源记录存在且非 manual）
        meta_fetched: r.get::<_, i64>(27)? != 0,
        // v0.6.0 v3：语言汇总不来自 SQL，由调用方（list_games / get_game）填充
        version_languages: Vec::new(),
        // 索引 28：v0.7.0 所属仓库存储类型（hdd / ssd）
        repo_storage_type: r.get(28)?,
    })
}

/// 从发售日期文本解析年份（v0.5.0 年份筛选用）。
///
/// 兼容 `2024-12-08` / `2024年12月8日` / `Dec 8, 2024` / `2024/12/08` / `2025 年 8 月 21 日` 等：
/// 扫描文本中的**连续数字段**，取首个长度恰为 4 且落在 `1980..=2100` 的作为年份；
/// 无日期或解析失败返回 `None`（长度不为 4 的数字段一律跳过，避免从 5 位以上编号里截取）。
pub(crate) fn parse_release_year(raw: Option<&str>) -> Option<i32> {
    let text = raw?.trim();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        // 起点与终点都是 ASCII 数字，切片必然落在 char 边界上
        let digits = &text[start..i];
        if digits.len() == 4 {
            if let Ok(year) = digits.parse::<i32>() {
                if (1980..=2100).contains(&year) {
                    return Some(year);
                }
            }
        }
    }
    None
}

/// 从发售日期文本解析标准化排序键 `YYYYMMDD`（v0.5.0 主页发售日排序用）。
///
/// 兼容：
/// - 完整日期：`2024-12-08` / `2024/12/08` / `2024.12.08` / `2024年12月8日`
///   （兼容带空格如 `2025 年 8 月 21 日`）、英文月份
///   `Dec 8, 2024` / `December 8, 2024` / `8 Dec, 2024`；
/// - 仅年月（如 `2025-08` / `2025年8月` / `Aug 2025`）补为当月 1 日 `YYYYMM01`；
/// - 仅年份（如 `2025`，且年份在 `1980..=2100`，排除 5 位及以上数字编号）补为当年 1 月 1 日 `YYYY0101`。
///
/// 无法解析（`TBA` / `即将推出` / `Coming soon` / 越界年份 / 日期字段越界）返回 `None`（排序缺失值沉底）。
/// **不修改存库原始字符串**，仅查询组装 `GameRow` 时生成只读排序键。
pub(crate) fn parse_release_date_key(raw: Option<&str>) -> Option<i32> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    // 含 ASCII 字母的文本只可能是英文月份格式（或无法解析的自由文本），交给英文分支统一裁决
    if text.bytes().any(|b| b.is_ascii_alphabetic()) {
        return parse_english_date(text);
    }
    parse_numeric_date(text)
}

/// 英文月份表（全名 + 三字母缩写，小写）
fn english_month(word: &str) -> Option<i32> {
    const MONTHS: [&str; 24] = [
        "january", "february", "march", "april", "may", "june", "july", "august", "september",
        "october", "november", "december", "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug",
        "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| *m == word)
        .map(|i| (i % 12 + 1) as i32)
}

/// 英文月份日期：`Dec 8, 2024` / `December 8, 2024` / `8 Dec, 2024` / `Aug 2025`。
/// 出现月份词但缺少年份时返回 `None`。
fn parse_english_date(text: &str) -> Option<i32> {
    let mut month: Option<i32> = None;
    let mut numbers: Vec<&str> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = text[start..i].to_ascii_lowercase();
            if let Some(m) = english_month(&word) {
                month = Some(m);
            }
        } else if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            numbers.push(&text[start..i]);
        } else {
            i += 1;
        }
    }
    let month = month?;
    // 4 位且落在年份区间的数字段视为年，其余 1~2 位数字段视为日
    let mut year: Option<i32> = None;
    let mut day: Option<i32> = None;
    for n in &numbers {
        match n.len() {
            4 => {
                if let Ok(v) = n.parse::<i32>() {
                    if (1980..=2100).contains(&v) {
                        year = Some(v);
                    }
                }
            }
            1 | 2 => {
                if day.is_none() {
                    day = n.parse::<i32>().ok();
                }
            }
            _ => {}
        }
    }
    build_date_key(year?, month, day.unwrap_or(1))
}

/// 数字 / 中文日期：`2024-12-08` / `2025 年 8 月 21 日` / `2025-08` / `2025`。
/// 数字段之外只允许空白与日期分隔符；段数或段长不符即视为无法解析。
fn parse_numeric_date(text: &str) -> Option<i32> {
    let mut nums: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let ch = text[i..].chars().next()?;
        if ch.is_ascii_digit() {
            let start = i;
            while i < text.len() && text.as_bytes()[i].is_ascii_digit() {
                i += 1;
            }
            nums.push(&text[start..i]);
        } else {
            if !matches!(ch, ' ' | '-' | '/' | '.' | '年' | '月' | '日') {
                return None;
            }
            i += ch.len_utf8();
        }
    }
    match nums.as_slice() {
        [y] if y.len() == 4 => build_date_key(y.parse().ok()?, 1, 1),
        [y, m] if y.len() == 4 => build_date_key(y.parse().ok()?, m.parse().ok()?, 1),
        [y, m, d] if y.len() == 4 => {
            build_date_key(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)
        }
        _ => None,
    }
}

/// 校验并拼装 `YYYYMMDD` 整数键；年份区间沿用 `1980..=2100`。
fn build_date_key(year: i32, month: i32, day: i32) -> Option<i32> {
    if !(1980..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(year * 10_000 + month * 100 + day)
}

fn load_versions(conn: &Connection, game_id: i64) -> AppResult<Vec<GameVersionRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, game_id, relative_path, version_label, display_name, note, game_type,
                size_bytes, source, status, updated_at, user_path,
                play_count, play_duration_secs, languages_json
         FROM game_versions WHERE game_id=?1 AND status='ok'
         ORDER BY version_label COLLATE NOCASE ASC",
    )?;
    let mut rows: Vec<GameVersionRow> = stmt
        .query_map(params![game_id], |r| {
            Ok(GameVersionRow {
                id: r.get(0)?,
                game_id: r.get(1)?,
                relative_path: r.get(2)?,
                version_label: r.get(3)?,
                display_name: r.get(4)?,
                note: r.get(5)?,
                game_type: r.get(6)?,
                size_bytes: r.get(7)?,
                source: r.get(8)?,
                status: r.get(9)?,
                updated_at: r.get(10)?,
                user_path: r.get(11)?,
                play_count: r.get(12)?,
                play_duration_secs: r.get(13)?,
                languages: parse_json_string_list(r.get(14)?),
                executables: Vec::new(),
            })
        })?
        .filter_map(|r| r.ok())
        .collect();
    drop(stmt);

    for v in &mut rows {
        v.executables = load_executables(conn, v.id)?;
    }
    Ok(rows)
}

fn load_executables(conn: &Connection, version_id: i64) -> AppResult<Vec<ExecutableRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, relative_path, file_name, size_bytes, is_selected, source, invalid
         FROM game_version_executables WHERE version_id=?1
         ORDER BY is_selected DESC, invalid ASC, file_name COLLATE NOCASE ASC",
    )?;
    let rows = stmt
        .query_map(params![version_id], |r| {
            Ok(ExecutableRow {
                id: r.get(0)?,
                relative_path: r.get(1)?,
                file_name: r.get(2)?,
                size_bytes: r.get(3)?,
                is_selected: r.get::<_, i64>(4)? != 0,
                source: r.get(5)?,
                invalid: r.get::<_, i64>(6)? != 0,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

fn load_repository(conn: &Connection, id: i64) -> AppResult<RepositoryRow> {
    let mut stmt = conn.prepare(
        "SELECT id, name, share_name, relative_root, active_locator, last_scan_at, is_offline,
                storage_type
         FROM repositories WHERE id=?1",
    )?;
    let mut row = stmt
        .query_row(params![id], |r| {
            Ok(RepositoryRow {
                id: r.get(0)?,
                name: r.get(1)?,
                share_name: r.get(2)?,
                relative_root: r.get(3)?,
                active_locator: r.get(4)?,
                last_scan_at: r.get(5)?,
                is_offline: r.get::<_, i64>(6)? != 0,
                // v0.7.0：索引 7 = 仓库存储类型
                storage_type: r.get(7)?,
                locators: Vec::new(),
                resolved_path: None,
                missing_count: 0,
                missing_resolved_count: 0,
            })
        })
        .optional()?
        .ok_or(AppError::RepositoryNotFound(id))?;
    let (mc, mrc) = count_missing_games(conn, row.id)?;
    row.missing_count = mc;
    row.missing_resolved_count = mrc;
    Ok(row)
}

fn count_missing_games(conn: &Connection, repository_id: i64) -> AppResult<(u32, u32)> {
    let (missing, resolved): (i64, i64) = conn.query_row(
        "SELECT
            COALESCE(SUM(CASE WHEN missing_resolved = 0 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN missing_resolved != 0 THEN 1 ELSE 0 END), 0)
         FROM games
         WHERE repository_id=?1 AND status='missing'",
        params![repository_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((missing.max(0) as u32, resolved.max(0) as u32))
}

fn load_locators(conn: &Connection, repository_id: i64) -> AppResult<Vec<RepositoryLocator>> {
    let mut stmt = conn.prepare(
        "SELECT kind, path_template, last_ok_at FROM repository_locators
         WHERE repository_id=?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![repository_id], |r| {
            Ok(RepositoryLocator {
                kind: r.get(0)?,
                path_template: r.get(1)?,
                last_ok_at: r.get(2)?,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

/// 解析仓库可达路径（D16：盘符 → IP → 主机名，按可达性跳过）
fn resolve_repository(db: &Db, repository_id: i64) -> AppResult<String> {
    let locators = db.with(|conn| load_locators(conn, repository_id))?;
    match locator::resolve(&locators) {
        Some((kind, path)) => {
            db.with(|conn| {
                conn.execute(
                    "UPDATE repositories SET active_locator=?1, is_offline=0 WHERE id=?2",
                    params![kind.as_str(), repository_id],
                )?;
                conn.execute(
                    "UPDATE repository_locators SET last_ok_at=?1 WHERE repository_id=?2 AND kind=?3",
                    params![Db::now(), repository_id, kind.as_str()],
                )?;
                Ok(())
            })?;
            Ok(path)
        }
        None => {
            db.with(|conn| {
                conn.execute(
                    "UPDATE repositories SET is_offline=1 WHERE id=?1",
                    params![repository_id],
                )?;
                Ok(())
            })?;
            Err(AppError::RepositoryUnreachable)
        }
    }
}

/// 加载扫描配置（根级目录排除名单来自 settings）
fn load_scan_config(db: &Db) -> ScanConfig {
    let mut config = ScanConfig::default();
    if let Ok(raw) = db.get_setting("root_excluded_dirs") {
        let parsed = scanner::parse_root_excluded(raw);
        if !parsed.is_empty() {
            config.root_excluded_dirs = parsed;
        }
    }
    config
}

fn root_display(root: &str) -> String {
    root.trim_end_matches(['\\', '/']).to_string()
}

/// 相对路径拼接（"/" 分隔）
fn join_rel(root: &Path, rel: &str) -> std::path::PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

fn normalize_rel_arg(rel: &str) -> String {
    rel.replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

/// 递归收集启动项候选（仅用于手动配置，深度受限）。
///
/// 0.3.0 起收录 `.exe` / `.bat` / `.cmd`，且**不过排除名单**——这里是兜底给人工认的，
/// 误杀奇葩命名的游戏本体比混进 setup.exe 更糟。
fn collect_exes(
    dir: &Path,
    rel: &str,
    depth: u32,
    max_depth: u32,
    out: &mut Vec<ExeCandidate>,
) {
    let Ok(entries) = std::fs::read_dir(scanner::extend_path(dir)) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            subdirs.push((entry.path(), name));
            continue;
        }
        let lower = name.to_lowercase();
        let ext = Path::new(&lower)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !scanner::LAUNCH_EXTS.contains(&ext) {
            continue;
        }
        out.push(ExeCandidate {
            relative_path: format!("{rel}/{name}"),
            file_name: name,
            size_bytes: meta.len(),
        });
    }
    if depth >= max_depth {
        return;
    }
    for (path, name) in subdirs {
        collect_exes(&path, &format!("{rel}/{name}"), depth + 1, max_depth, out);
    }
}

/// 拼接绝对路径（详情页"本机详情"）
fn absolute_path(conn: &Connection, row: &GameRow) -> AppResult<Option<String>> {
    let repo = load_repository(conn, row.repository_id)?;
    let locators = load_locators(conn, row.repository_id)?;
    let base = repo
        .active_locator
        .as_ref()
        .and_then(|kind| locators.iter().find(|l| &l.kind == kind))
        .or_else(|| locators.first())
        .map(|l| l.path_template.clone());

    Ok(base.map(|b| {
        format!(
            "{}\\{}",
            b.trim_end_matches(['\\', '/']),
            row.relative_path.replace('/', "\\")
        )
    }))
}

fn repository_display_name(payload: &NewRepository) -> String {
    payload
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| {
            payload
                .locators
                .iter()
                .find(|l| l.kind == "drive")
                .map(|l| l.path_template.clone())
        })
        .unwrap_or_else(|| payload.relative_root.clone())
}

fn validate_new_repository(payload: &NewRepository) -> AppResult<()> {
    if payload.locators.is_empty() {
        return Err(AppError::InvalidInput("至少需要一个定位项".into()));
    }
    // D16：盘符必填
    if !payload.locators.iter().any(|l| l.kind == "drive") {
        return Err(AppError::InvalidInput("盘符定位项为必填".into()));
    }
    for l in &payload.locators {
        if LocatorKind::parse(&l.kind).is_none() {
            return Err(AppError::InvalidInput(format!("未知定位项类型: {}", l.kind)));
        }
        if l.path_template.trim().is_empty() {
            return Err(AppError::InvalidInput("定位项路径不能为空".into()));
        }
    }
    if payload.relative_root.trim().is_empty() {
        return Err(AppError::InvalidInput("相对根路径不能为空".into()));
    }
    // v0.7.0：仓库存储类型只允许 hdd / ssd
    if !matches!(payload.storage_type.as_str(), "hdd" | "ssd") {
        return Err(AppError::InvalidInput(
            "仓库类型仅支持 hdd 或 ssd".into(),
        ));
    }
    Ok(())
}

/// 取出 payload 里所有定位项路径（供路径冲突校验与落库复用）
fn locator_templates(payload: &NewRepository) -> Vec<String> {
    payload
        .locators
        .iter()
        .map(|l| l.path_template.clone())
        .collect()
}

/// 缓存池/仓库路径冲突的统一中文报错（双向校验共用）
fn path_conflict_error() -> AppError {
    AppError::InvalidInput("仓库路径与缓存池路径不能相同或互为父子目录".into())
}

/// 校验一批仓库定位项路径与当前已配置的缓存池路径是否重叠（v0.7.0）。
///
/// 缓存池未配置时直接跳过——纯 SSD 用户不配缓存池也能正常建库。
fn ensure_paths_disjoint_with_pool(db: &Db, templates: &[String]) -> AppResult<()> {
    let Some(pool) = cache::load_config(db)?.root else {
        return Ok(());
    };
    let pool_path = Path::new(&pool);
    for template in templates {
        if cache::paths_overlap(pool_path, Path::new(template)) {
            return Err(path_conflict_error());
        }
    }
    Ok(())
}

/// 校验新缓存池路径与数据库中所有仓库定位项路径是否重叠（v0.7.0，反方向）。
fn ensure_pool_disjoint_with_repositories(db: &Db, pool: &str) -> AppResult<()> {
    let templates: Vec<String> = db.with(|conn| {
        let mut stmt = conn.prepare("SELECT path_template FROM repository_locators")?;
        let it = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    let pool_path = Path::new(pool);
    if templates
        .iter()
        .any(|t| cache::paths_overlap(pool_path, Path::new(t)))
    {
        return Err(path_conflict_error());
    }
    Ok(())
}

/// 某仓库下所有版本 id（游玩会话按 version_id 记账）
fn repo_version_ids(conn: &Connection, repository_id: i64) -> AppResult<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT v.id FROM game_versions v JOIN games g ON g.id = v.game_id
         WHERE g.repository_id=?1",
    )?;
    let it = stmt.query_map(params![repository_id], |r| r.get::<_, i64>(0))?;
    Ok(it.filter_map(|r| r.ok()).collect())
}

/// 某档案下所有版本 id
fn game_version_ids(conn: &Connection, game_id: i64) -> AppResult<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT id FROM game_versions WHERE game_id=?1")?;
    let it = stmt.query_map(params![game_id], |r| r.get::<_, i64>(0))?;
    Ok(it.filter_map(|r| r.ok()).collect())
}

/// 切换仓库存储类型前的硬约束（v0.7.0）：已缓存 / 在途任务 / 运行中游戏三者任一命中即拒绝。
///
/// 游玩会话在 `PlayMonitor` 内存态里，故用回调注入判活逻辑，保持库侧查询可单测。
fn ensure_storage_type_switchable(
    db: &Db,
    repository_id: i64,
    is_playing: impl Fn(i64) -> bool,
) -> AppResult<()> {
    const BLOCKED: &str =
        "该仓库存在已缓存版本、进行中的任务或运行中的游戏，请先移出缓存或停止游戏后再切换类型";
    let (cached, active) = db.with(|conn| {
        let cached: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cache_entries WHERE repository_id=?1 AND status='ok'",
            params![repository_id],
            |r| r.get(0),
        )?;
        let active: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE repository_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![repository_id],
            |r| r.get(0),
        )?;
        Ok((cached, active))
    })?;
    if cached > 0 || active > 0 {
        return Err(AppError::InvalidInput(BLOCKED.into()));
    }
    let version_ids = db.with(|conn| repo_version_ids(conn, repository_id))?;
    if version_ids.iter().any(|vid| is_playing(*vid)) {
        return Err(AppError::InvalidInput(BLOCKED.into()));
    }
    Ok(())
}

/// 删除缓存池内的版本副本（v0.7.0：删档 / 删版本联动清理）。
///
/// 缓存池未配置或目录已不存在时静默跳过，不报错；**绝不触碰仓库源文件与 SakuAlter**。
fn cleanup_cached_dirs(db: &Db, dest_rels: &[String]) -> AppResult<()> {
    let Ok(pool) = cache::pool_root(db) else {
        return Ok(());
    };
    for rel in dest_rels {
        let dir = cache::join_rel(&pool, rel);
        if dir.exists() {
            std::fs::remove_dir_all(scanner::extend_path(&dir))?;
        }
    }
    Ok(())
}

fn is_scanning(state: &State<'_, AppState>) -> bool {
    state
        .scan
        .lock()
        .map(|g| g.active.is_some())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 缓存池（v2）
// 依据：DSPlans/Specs/MVPv2技术规格.md §5 / §11
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_cache_config(state: State<'_, AppState>) -> AppResult<(CacheConfig, CacheUsage)> {
    let db = &state.db;
    let cfg = cache::load_config(db)?;
    let usage = cache::usage(db)?;
    Ok((cfg, usage))
}

#[tauri::command]
pub fn set_cache_config(
    state: State<'_, AppState>,
    root: Option<String>,
    quota_bytes: i64,
) -> AppResult<()> {
    // v0.7.0：新缓存池路径不得与任何仓库路径相同或互为父子目录（双向校验的另一半）
    if let Some(pool) = root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        ensure_pool_disjoint_with_repositories(&state.db, pool)?;
    }
    cache::save_config(&state.db, root.as_deref(), quota_bytes)
}

#[tauri::command]
pub fn get_cache_usage(state: State<'_, AppState>) -> AppResult<CacheUsage> {
    cache::usage(&state.db)
}

/// 点搬运前的即时判（纯读，不预留）。v2.1：源路径由锚点定位。
#[tauri::command]
pub async fn preflight_transfer(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<TransferPreflight> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let version_root = anchor::resolve_version_root(&db, version_id)?;
        cache::preflight(&db, version_id, &version_root)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

// ---------------------------------------------------------------------------
// 搬运（v2）
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn start_transfer(state: State<'_, AppState>, version_id: i64) -> AppResult<i64> {
    let engine = state.transfer.clone();
    tauri::async_runtime::spawn_blocking(move || transfer::start_transfer(&engine, version_id))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
}

#[tauri::command]
pub fn list_transfers(state: State<'_, AppState>) -> AppResult<Vec<TransferTaskView>> {
    transfer::list_tasks(&state.db)
}

/// 详情页按钮态：该版本当前的任务（排队/搬运/暂停/出错）
#[tauri::command]
pub fn get_version_transfer(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<Option<TransferTaskView>> {
    let db = &state.db;
    let task_id: Option<i64> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT id FROM transfer_tasks WHERE version_id=?1
                 AND status IN ('queued','running','paused','waiting_confirm','error') ORDER BY id DESC LIMIT 1",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?)
    })?;
    Ok(task_id.and_then(|id| transfer::task_view(db, id)))
}

#[tauri::command]
pub fn pause_transfer(state: State<'_, AppState>, task_id: i64) -> AppResult<()> {
    transfer::pause_task(&state.transfer, task_id)
}

#[tauri::command]
pub fn resume_transfer(state: State<'_, AppState>, task_id: i64) -> AppResult<()> {
    transfer::resume_task(&state.transfer, task_id)
}

#[tauri::command]
pub fn cancel_transfer(state: State<'_, AppState>, task_id: i64) -> AppResult<()> {
    transfer::cancel_task(&state.transfer, task_id)
}

#[tauri::command]
pub async fn retry_transfer(state: State<'_, AppState>, task_id: i64) -> AppResult<i64> {
    let engine = state.transfer.clone();
    tauri::async_runtime::spawn_blocking(move || transfer::retry_task(&engine, task_id))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 从缓存池移除（只删池内副本）
///
/// v2.1 起「移出缓存」走 `start_writeback`（先检测变更组再确认）；
/// 本命令保留给无变更组需求的强制清理，前端不再默认调用。
#[tauri::command]
pub fn remove_cache(app: AppHandle, state: State<'_, AppState>, version_id: i64) -> AppResult<()> {
    cache::remove_cache(&state.db, version_id)?;
    let _ = app.emit("transfer://state", Option::<TransferTaskView>::None);
    Ok(())
}

// ---------------------------------------------------------------------------
// v2.1：变更组 / 回写 / 用户路径
// ---------------------------------------------------------------------------

/// 启动回写流程：建 writeback 任务 → 调度器执行检测 → 停在 `waiting_confirm`
#[tauri::command]
pub fn start_writeback(state: State<'_, AppState>, version_id: i64) -> AppResult<i64> {
    // v0.5.0：游玩中（starting / playing）不允移出缓存，避免边玩边删缓存或触发回写
    state.play.ensure_cache_removable(version_id)?;
    transfer::start_writeback(&state.transfer, version_id)
}

/// 读取已落盘的检测候选（不重扫；`waiting_confirm` 时前端用它渲染勾选树）
#[tauri::command]
pub fn get_writeback_plan(
    state: State<'_, AppState>,
    task_id: i64,
) -> AppResult<WritebackCandidates> {
    alter::plan_view(&state.db, task_id)
}

/// 确认回写：`selection` 必须覆盖全部 `required`（缺失时后端自动补上）
#[tauri::command]
pub fn confirm_writeback(
    app: AppHandle,
    state: State<'_, AppState>,
    task_id: i64,
    selection: Vec<AlterRef>,
) -> AppResult<()> {
    alter::confirm(&state.db, task_id, &selection)?;
    transfer::emit_task_state(Some(&app), &state.db, task_id);
    state.transfer.notify();
    Ok(())
}

/// 中止回写：任务停在 paused，游戏与已提取存档原样保留（绝不删任务）
#[tauri::command]
pub fn abort_writeback(app: AppHandle, state: State<'_, AppState>, task_id: i64) -> AppResult<()> {
    alter::abort(&state.db, task_id)?;
    transfer::emit_task_state(Some(&app), &state.db, task_id);
    Ok(())
}

/// 设置 / 清空版本的用户目录（SakuAlter/UD 的追踪目标）
#[tauri::command]
pub fn set_version_user_path(
    state: State<'_, AppState>,
    version_id: i64,
    path: Option<String>,
) -> AppResult<()> {
    let db = &state.db;
    let cleaned = path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    if let Some(p) = cleaned.as_deref() {
        let pp = Path::new(p);
        if !pp.is_absolute() {
            return Err(AppError::UserPathInvalid("必须填写绝对路径".into()));
        }
        if !pp.is_dir() {
            return Err(AppError::UserPathInvalid(format!(
                "目录不存在或不可访问：{p}"
            )));
        }
    }
    let changed = db.with(|conn| {
        conn.execute(
            "UPDATE game_versions SET user_path=?1, updated_at=?2 WHERE id=?3",
            params![cleaned, Db::now(), version_id],
        )?;
        Ok(conn.changes())
    })?;
    if changed == 0 {
        return Err(AppError::VersionNotFound(version_id));
    }

    // v2.1：路径变化后，该版本若停在「待确认 / 已中止」的回写任务，重新入队做一次检测，
    // 让刚配好的用户目录按「全量新增」重新出现在候选里（方案：未配置→配置必定全失配）
    let requeued = db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='queued', stage='detect', updated_at=?1
             WHERE version_id=?2 AND direction='writeback'
               AND status IN ('waiting_confirm','paused')",
            params![Db::now(), version_id],
        )?;
        Ok(conn.changes())
    })?;
    if requeued > 0 {
        state.transfer.notify();
    }
    Ok(())
}

/// 变更组摘要（详情页配置抽屉：文件数 / 字节 / 锚点 / 基线 / 用户路径状态）
#[tauri::command]
pub fn get_alter_summary(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<AlterSummary> {
    alter::summary(&state.db, version_id)
}

/// 详情页按钮态机：一次拿该档案下所有版本的缓存与任务状态
#[tauri::command]
pub fn get_version_states(
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<Vec<VersionState>> {
    let db = &state.db;
    // 先在一个 with 里收集原始状态（避免在持锁闭包内再调 task_view 造成重入死锁）
    let raw: Vec<(i64, Option<String>, Option<i64>)> = db.with(|conn| {
        let mut stmt =
            conn.prepare("SELECT id FROM game_versions WHERE game_id=?1 ORDER BY id ASC")?;
        let ids: Vec<i64> = stmt
            .query_map(params![game_id], |r| r.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for vid in ids {
            let cache: Option<String> = conn
                .query_row(
                    "SELECT status FROM cache_entries WHERE version_id=?1",
                    params![vid],
                    |r| r.get(0),
                )
                .optional()?;
            let task_id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM transfer_tasks WHERE version_id=?1
                     AND status IN ('queued','running','paused','waiting_confirm','error')
                     ORDER BY id DESC LIMIT 1",
                    params![vid],
                    |r| r.get(0),
                )
                .optional()?;
            out.push((vid, cache, task_id));
        }
        Ok(out)
    })?;

    let mut out = Vec::with_capacity(raw.len());
    for (vid, cache, task_id) in raw {
        out.push(VersionState {
            version_id: vid,
            cached: cache.as_deref() == Some("ok"),
            cache_missing: cache.as_deref() == Some("missing"),
            task: task_id.and_then(|t| transfer::task_view(db, t)),
            play_status: state.play.status(vid),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 启动（v2）
// ---------------------------------------------------------------------------

/// 启动当前版本的启动项。启动项可以是 `.exe` / `.bat` / `.cmd`（扫描或手动指定），
/// 也可以是手动指定的非常规文件（由系统默认程序打开）。见下方按扩展名分派。
#[tauri::command]
pub fn launch_game(state: State<'_, AppState>, game_id: i64) -> AppResult<()> {
    let db = &state.db;
    let version_id = selected_version_id(db, game_id)?.ok_or(AppError::LaunchNoExecutable)?;
    // v0.5.0：同一版本处于 starting / playing 时拦截重复启动
    state.play.ensure_launchable(version_id)?;

    let exe_rel: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT relative_path FROM game_version_executables
                 WHERE version_id=?1 AND is_selected=1 AND invalid=0",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?)
    })?;
    let exe_rel = exe_rel.ok_or(AppError::LaunchNoExecutable)?;

    let mapped: Option<(String, String)> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT v.relative_path, c.dest_rel FROM game_versions v
                 JOIN cache_entries c ON c.version_id = v.id
                 WHERE v.id=?1 AND c.status='ok'",
                params![version_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?)
    })?;
    let (version_rel, dest_rel) =
        mapped.ok_or_else(|| AppError::LaunchFailed("该版本尚未缓存，请先搬运".into()))?;

    let pool = cache::pool_root(db)?;
    let prefix = format!("{}/", version_rel.trim_end_matches('/'));
    let suffix = exe_rel.strip_prefix(&prefix).unwrap_or(&exe_rel);
    let exe_abs = cache::join_rel(&pool, &dest_rel).join(suffix.replace('/', "\\"));

    let abs_str = exe_abs.to_string_lossy().to_string();
    if abs_str.chars().count() > 260 {
        return Err(AppError::LaunchFailed(
            "启动项路径超过系统 260 字符限制，游戏可能无法启动".into(),
        ));
    }
    if !exe_abs.exists() {
        return Err(AppError::LaunchFailed(
            "启动项文件不存在，缓存可能已被清理".into(),
        ));
    }

    let ext = exe_abs
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    // v0.5.0：版本缓存目录 = 进程判活的前缀基准（小写 + 尾部 `\`，在监控器里规范化）
    let version_root = cache::join_rel(&pool, &dest_rel);
    let dir = exe_abs.parent().map(|p| p.to_path_buf()).unwrap_or(pool);

    // 0.3.0：按扩展名分派启动方式
    // - .exe            直接执行（工作目录 = 启动项所在目录）
    // - .bat / .cmd     走 cmd /C，照常弹控制台窗口（不隐藏）
    // - 其余（.lnk/.html/.jar/.swf…）交给系统默认程序，等同双击
    let spawned = match ext.as_str() {
        "exe" => std::process::Command::new(&exe_abs)
            .current_dir(&dir)
            .spawn(),
        "bat" | "cmd" => std::process::Command::new("cmd")
            .arg("/C")
            .arg(&abs_str)
            .current_dir(&dir)
            .spawn(),
        _ => std::process::Command::new("explorer").arg(&abs_str).spawn(),
    };
    spawned.map_err(|e| AppError::LaunchFailed(e.to_string()))?;
    // 拉起成功 → 注册游玩会话（starting 态，前端按钮立刻变「启动中...」）
    state.play.start(version_id, &version_root);
    Ok(())
}

fn selected_version_id(db: &Db, game_id: i64) -> AppResult<Option<i64>> {
    db.with(|conn| {
        let v: Option<Option<i64>> = conn
            .query_row(
                "SELECT selected_version_id FROM games WHERE id=?1",
                params![game_id],
                |r| r.get(0),
            )
            .optional()?;
        match v {
            None => Err(AppError::GameNotFound(game_id)),
            Some(inner) => Ok(inner),
        }
    })
}

// ---------------------------------------------------------------------------
// 仓库删除预览（v2）
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_repository_delete_preview(
    state: State<'_, AppState>,
    repository_id: i64,
) -> AppResult<RepositoryDeletePreview> {
    state.db.with(|conn| {
        let (cache_count, cache_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes),0) FROM cache_entries
             WHERE repository_id=?1 AND status='ok'",
            params![repository_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let active: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE repository_id=?1
             AND status IN ('queued','running','paused')",
            params![repository_id],
            |r| r.get(0),
        )?;
        let storage_type: String = conn.query_row(
            "SELECT storage_type FROM repositories WHERE id=?1",
            params![repository_id],
            |r| r.get(0),
        )?;
        Ok(RepositoryDeletePreview {
            cache_count,
            cache_bytes,
            active_task_count: active,
            storage_type,
        })
    })
}

// ---------------------------------------------------------------------------
// 删档 / 删版本缓存预览（v0.7.0）
// ---------------------------------------------------------------------------

/// 档案删除预览：受影响版本的缓存条目数 / 占用字节 / 活跃任务 / 是否运行中。
#[tauri::command]
pub fn get_game_delete_preview(
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<DeleteCachePreview> {
    let db = &state.db;
    let exists: bool = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM games WHERE id=?1",
            params![game_id],
            |r| r.get::<_, i64>(0),
        )? > 0)
    })?;
    if !exists {
        return Err(AppError::GameNotFound(game_id));
    }
    let (cached_version_count, cached_bytes) = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(ce.size_bytes),0) FROM cache_entries ce
             JOIN game_versions v ON v.id = ce.version_id
             WHERE v.game_id=?1 AND ce.status='ok'",
            params![game_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?)
    })?;
    let active_task_count: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![game_id],
            |r| r.get(0),
        )?)
    })?;
    let version_ids = db.with(|conn| game_version_ids(conn, game_id))?;
    let is_playing = version_ids.iter().any(|vid| state.play.busy(*vid));
    Ok(DeleteCachePreview {
        cached_version_count,
        cached_bytes,
        active_task_count,
        is_playing,
    })
}

/// 版本删除预览：该版本的缓存条目数 / 占用字节 / 活跃任务 / 是否运行中。
#[tauri::command]
pub fn get_version_delete_preview(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<DeleteCachePreview> {
    let db = &state.db;
    let exists: bool = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM game_versions WHERE id=?1",
            params![version_id],
            |r| r.get::<_, i64>(0),
        )? > 0)
    })?;
    if !exists {
        return Err(AppError::VersionNotFound(version_id));
    }
    let (cached_version_count, cached_bytes) = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes),0) FROM cache_entries
             WHERE version_id=?1 AND status='ok'",
            params![version_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?)
    })?;
    let active_task_count: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE version_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![version_id],
            |r| r.get(0),
        )?)
    })?;
    Ok(DeleteCachePreview {
        cached_version_count,
        cached_bytes,
        active_task_count,
        is_playing: state.play.busy(version_id),
    })
}

// ---------------------------------------------------------------------------
// v0.3.0：在线元数据与网络配置
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_network_config(state: State<'_, AppState>) -> AppResult<NetworkConfig> {
    metadata::get_network_config(&state.db)
}

#[tauri::command]
pub fn set_network_config(state: State<'_, AppState>, config: NetworkConfig) -> AppResult<()> {
    metadata::set_network_config(&state.db, &config)
}

// ---------------------------------------------------------------------------
// v0.6.0 v3：界面偏好设置（「设置 → 常规」）
// ---------------------------------------------------------------------------

const MARKDOWN_DEFAULT_ENABLED_KEY: &str = "markdown_default_enabled";

/// 「Markdown 渲染默认开关」：仅作用于「＋ 添加段落」新建的随笔段落，缺省关闭
#[tauri::command]
pub fn get_markdown_default_enabled(state: State<'_, AppState>) -> AppResult<bool> {
    Ok(state
        .db
        .get_setting(MARKDOWN_DEFAULT_ENABLED_KEY)?
        .map(|raw| parse_bool_setting(&raw))
        .unwrap_or(false))
}

#[tauri::command]
pub fn set_markdown_default_enabled(state: State<'_, AppState>, enabled: bool) -> AppResult<bool> {
    state.db.set_setting(
        MARKDOWN_DEFAULT_ENABLED_KEY,
        if enabled { "true" } else { "false" },
    )?;
    Ok(enabled)
}

/// 设置项布尔解析：兼容 `"1"` / `"true"`（不区分大小写）
fn parse_bool_setting(raw: &str) -> bool {
    raw == "1" || raw.eq_ignore_ascii_case("true")
}

/// 统一搜索入口：内置 Steam；其他数据源由已启用扩展插件提供
#[tauri::command]
pub async fn search_metadata(
    state: State<'_, AppState>,
    source: String,
    keyword: String,
) -> AppResult<Vec<MetadataSearchItem>> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = metadata::get_network_config(&db)?;
        metadata::search_metadata(&db, &cfg, &source, &keyword)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// v0.4.0：统一抓取入口（`source` = 内置 Steam 或插件数据源 id）
///
/// 跨主源（例如 Steam 与插件数据源之间切换）且 `force_overwrite` 为 false 时，
/// 后端返回 `status = "needs_overwrite"`，前端确认后带 true 重试执行整条覆盖。
#[tauri::command]
pub async fn fetch_metadata(
    app: AppHandle,
    state: State<'_, AppState>,
    game_id: i64,
    source: String,
    workno: String,
    force_overwrite: Option<bool>,
) -> AppResult<MetadataFetchOutcome> {
    let db = state.db.clone();
    let cancel = state.meta_cancel.clone();
    let sessions = state.meta_sessions.clone();
    let force = force_overwrite.unwrap_or(false);

    let (outcome, pending) = tauri::async_runtime::spawn_blocking(move || {
        metadata::fetch_and_prepare(&app, &db, game_id, &source, &workno, force, &cancel)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))??;

    if let (Some(sid), Some(p)) = (&outcome.session_id, pending) {
        if let Ok(mut guard) = sessions.lock() {
            guard.insert(sid.clone(), p);
        }
    }
    Ok(outcome)
}

/// v0.4.0：打开弹窗时自动识别目录编号 / 清洗游戏名（规格 L3.1）
#[tauri::command]
pub fn detect_game_search_hint(
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<SearchHint> {
    metadata::detect_game_search_hint(&state.db, game_id)
}

#[tauri::command]
pub fn cancel_metadata_fetch(state: State<'_, AppState>) -> AppResult<()> {
    state
        .meta_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
pub async fn resolve_metadata_conflict(
    state: State<'_, AppState>,
    session_id: String,
    choices: Vec<MetadataConflictChoice>,
) -> AppResult<()> {
    let pending = {
        let mut guard = state
            .meta_sessions
            .lock()
            .map_err(|e| AppError::Internal(e.to_string()))?;
        guard
            .remove(&session_id)
            .ok_or_else(|| AppError::InvalidInput("冲突会话已过期或不存在".into()))?
    };
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || metadata::resolve_conflict(&db, pending, &choices))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
}

#[tauri::command]
pub async fn cancel_metadata_conflict(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<()> {
    let pending = {
        let mut guard = state
            .meta_sessions
            .lock()
            .map_err(|e| AppError::Internal(e.to_string()))?;
        guard.remove(&session_id)
    };
    if let Some(p) = pending {
        let db = state.db.clone();
        tauri::async_runtime::spawn_blocking(move || metadata::cancel_conflict(&db, p))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))??;
    }
    Ok(())
}

#[tauri::command]
pub fn check_game_videos(
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<Vec<VideoAvailability>> {
    metadata::check_game_videos(&state.db, game_id)
}

// ---------------------------------------------------------------------------
// v0.3.0_2：编辑档案弹窗（手动元数据写入 / 详情配图导入）
// ---------------------------------------------------------------------------

/// 读取游戏所在的仓库与 game_uuid（缺失时补一个并写回）
fn game_meta_identity(state: &State<'_, AppState>, game_id: i64) -> AppResult<(i64, String)> {
    state.db.with(|conn| {
        let (repository_id, uuid): (i64, Option<String>) = conn
            .query_row(
                "SELECT repository_id, game_uuid FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(AppError::GameNotFound(game_id))?;
        let uuid = match uuid.filter(|u| !u.trim().is_empty()) {
            Some(u) => u,
            None => {
                let created = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "UPDATE games SET game_uuid=?1 WHERE id=?2",
                    params![created, game_id],
                )?;
                created
            }
        };
        Ok((repository_id, uuid))
    })
}

#[tauri::command]
pub fn update_game_metadata(
    state: State<'_, AppState>,
    game_id: i64,
    patch: GameMetadataPatch,
) -> AppResult<()> {
    let meta = state.db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let meta = metadata::apply_manual_patch(&tx, game_id, &patch)?;
        tx.commit()?;
        Ok(meta)
    })?;

    // 图集：删除不再被引用的本地文件（detail_images / samples / videos 与旧 cover.*、thumb.*）
    let keep: HashSet<String> = std::iter::once(meta.cover_local.clone())
        .chain(std::iter::once(meta.thumb_local.clone()))
        .flatten()
        .chain(meta.samples.iter().filter_map(|s| s.local_path.clone()))
        .chain(
            meta.details
                .iter()
                .flat_map(|sec| sec.images.iter())
                .filter_map(|img| img.local_path.clone()),
        )
        .chain(
            meta.videos
                .iter()
                .flat_map(|v| [v.local_path.clone(), v.thumb_local.clone()])
                .flatten(),
        )
        .collect();
    if let Ok((repository_id, game_uuid)) = game_meta_identity(&state, game_id) {
        let _ = metadata::cleanup_unused_media(repository_id, &game_uuid, &keep);
    }
    Ok(())
}

#[tauri::command]
pub fn import_game_meta_image(
    state: State<'_, AppState>,
    game_id: i64,
    source_path: String,
    kind: MetaImageKind,
) -> AppResult<String> {
    let (repository_id, game_uuid) = game_meta_identity(&state, game_id)?;
    metadata::import_meta_image(repository_id, &game_uuid, Path::new(&source_path), kind)
}

// ---------------------------------------------------------------------------
// v0.6.0 v2：「我的随笔」读写与本地配图
// ---------------------------------------------------------------------------

/// 保存「我的随笔」：只写 `games.user_notes_json`，绝不触碰在线元数据
/// （未下载过元数据的档案同样可保存）；落库后清理随笔配图目录内的孤立图片。
#[tauri::command]
pub fn update_game_user_notes(
    state: State<'_, AppState>,
    game_id: i64,
    notes: Vec<MetadataDetailSection>,
) -> AppResult<Vec<MetadataDetailSection>> {
    let (repository_id, game_uuid) = game_meta_identity(&state, game_id)?;
    let json = serde_json::to_string(&notes).unwrap_or_else(|_| "[]".to_string());
    state.db.with(|conn| {
        let affected = conn.execute(
            "UPDATE games SET user_notes_json=?1 WHERE id=?2",
            params![json, game_id],
        )?;
        if affected == 0 {
            return Err(AppError::GameNotFound(game_id));
        }
        Ok(())
    })?;
    let keep: HashSet<String> = notes
        .iter()
        .flat_map(|section| section.images.iter())
        .filter_map(|image| image.local_path.clone())
        .collect();
    metadata::cleanup_unused_user_note_images(repository_id, &game_uuid, &keep);
    Ok(notes)
}

/// 导入随笔本地配图：复制到 `SakuMeta/<repo_id>/user_notes/<game_uuid>/images/`，返回落盘路径。
#[tauri::command]
pub fn import_user_note_image(
    state: State<'_, AppState>,
    game_id: i64,
    source_path: String,
) -> AppResult<String> {
    let (repository_id, game_uuid) = game_meta_identity(&state, game_id)?;
    metadata::import_user_note_image(repository_id, &game_uuid, Path::new(&source_path))
}

// ---------------------------------------------------------------------------
// v0.4.0 扩展插槽（Phase B）
// ---------------------------------------------------------------------------

/// 打开 `SakuPlugin/` 目录（不存在则创建）于系统文件管理器。
#[tauri::command]
pub fn open_plugin_dir(app: AppHandle) -> AppResult<()> {
    let root = plugins::plugin_root()?;
    std::fs::create_dir_all(&root)?;
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_path(root.to_string_lossy().to_string(), None::<String>)
        .map_err(|e| AppError::Internal(format!("打开插件目录失败: {e}")))
}

/// 重新扫描 `SakuPlugin/`：解析清单、应用默认启用、重建激活词表与数据源注册表。
#[tauri::command]
pub async fn scan_plugins(state: State<'_, AppState>) -> AppResult<Vec<plugins::PluginInfo>> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || plugins::scan(&db))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 最近一次扫描结果（不触发重新扫描）。
#[tauri::command]
pub fn list_plugins() -> AppResult<Vec<plugins::PluginInfo>> {
    Ok(plugins::list())
}

/// 启用 / 禁用插件：写 `settings` 后立即重新扫描以重建激活词表。
#[tauri::command]
pub async fn set_plugin_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> AppResult<Vec<plugins::PluginInfo>> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        db.set_setting(&format!("plugin_enabled_{id}"), if enabled { "1" } else { "0" })?;
        plugins::scan(&db)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 保存插件 `settings_schema` 配置（JSON 字符串存 `settings` 表）。
#[tauri::command]
pub fn set_plugin_config(
    state: State<'_, AppState>,
    id: String,
    config: serde_json::Value,
) -> AppResult<()> {
    state
        .db
        .set_setting(&format!("plugin_config_{id}"), &config.to_string())
}

/// 检测 Python 运行环境（`plugin_python_path` 覆盖自动探测；默认走进程缓存，`refresh=true` 强制重探）。
#[tauri::command]
pub async fn plugin_python_status(
    state: State<'_, AppState>,
    refresh: Option<bool>,
) -> AppResult<plugins::PythonStatus> {
    let db = state.db.clone();
    let fresh = refresh.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        if fresh {
            plugins::detect_python_fresh(&db)
        } else {
            plugins::detect_python(&db)
        }
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 自定义 Python 解释器路径（空串 = 恢复自动探测）。
#[tauri::command]
pub fn set_plugin_python_path(state: State<'_, AppState>, path: String) -> AppResult<()> {
    state.db.set_setting("plugin_python_path", path.trim())?;
    plugins::invalidate_python_cache();
    Ok(())
}

/// 激活词表快照（分组 + 词条），供编辑弹窗与插件分组渲染。
#[tauri::command]
pub fn get_active_catalog() -> AppResult<plugins::ActiveCatalogDto> {
    Ok(plugins::active_catalog_dto())
}

/// 已启用插件的提供商列表（数据源胶囊动态生成用）。
#[tauri::command]
pub fn get_active_providers() -> AppResult<Vec<plugins::ProviderDto>> {
    Ok(plugins::active_providers())
}

/// 插件最近一次执行的日志（stderr + 状态行；内存缓存，重启清空）。
#[tauri::command]
pub fn get_plugin_logs(id: String) -> AppResult<Option<String>> {
    Ok(plugins::last_log(&id))
}

// ---------------------------------------------------------------------------
// v0.5.0：应用路径 / 文件管理器直达
// ---------------------------------------------------------------------------

/// 探测仓库当前可达根路径（纯函数：不写库、不拉起系统进程）。
///
/// 只是 `locator::resolve` 的薄封装，便于在测试里直接喂定位项；
/// 返回命中的 `path_template`（**不**拼接 `relative_root`）。
///
/// 命令层仍走 `resolve_repository`（它额外负责写回 `active_locator` / `is_offline`），
/// 这个封装只用于「算路径、判可达性」的纯逻辑与回归测试。
#[allow(dead_code)]
pub(crate) fn probe_repository_root(
    locators: &[RepositoryLocator],
) -> Option<(LocatorKind, String)> {
    locator::resolve(locators)
}

/// 解析「版本目录」在文件管理器中的实际落点（纯函数：不拉起进程、不写库）。
///
/// - `target = "repo"`：`repo_root + version.relative_path`。注意 `game_versions.relative_path`
///   **已包含游戏目录**（扫描时就是仓库根相对路径），严禁再拼 `game.relative_path`。
/// - `target = "cache"`：读 `cache_entries.dest_rel`（仅 `status = 'ok'`），按缓存池根拼接。
///
/// `repo_root` / `pool_root` 由调用方传入：`resolve_repository` 与 `cache::pool_root` 都需要
/// `&Db`，而这里只接受 `&Connection` 以保持可测。
pub(crate) fn resolve_version_target(
    conn: &Connection,
    repo_root: Option<&Path>,
    pool_root: Option<&Path>,
    version_id: i64,
    target: &str,
) -> AppResult<PathBuf> {
    match target {
        "repo" => {
            let root = repo_root.ok_or(AppError::RepositoryUnreachable)?;
            let version_rel: String = conn
                .query_row(
                    "SELECT relative_path FROM game_versions WHERE id=?1",
                    params![version_id],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(AppError::VersionNotFound(version_id))?;
            let dir = join_rel(root, &version_rel);
            if !dir.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "路径不可达或仓库离线：{}",
                    dir.display()
                )));
            }
            Ok(dir)
        }
        "cache" => {
            let pool = pool_root.ok_or(AppError::CacheNotConfigured)?;
            let dest_rel: Option<String> = conn
                .query_row(
                    "SELECT dest_rel FROM cache_entries WHERE version_id=?1 AND status='ok'",
                    params![version_id],
                    |r| r.get(0),
                )
                .optional()?;
            let dest_rel = dest_rel
                .ok_or_else(|| AppError::InvalidInput("该版本尚未缓存到缓存池".into()))?;
            let dir = cache::join_rel(pool, &dest_rel);
            if !dir.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "缓存池目录不存在：{}",
                    dir.display()
                )));
            }
            Ok(dir)
        }
        other => Err(AppError::InvalidInput(format!(
            "未知的打开目标：{other}（仅支持 repo / cache）"
        ))),
    }
}

/// 用系统默认文件管理器打开目录。
fn open_dir(app: &AppHandle, dir: &Path) -> AppResult<()> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_path(dir.to_string_lossy().to_string(), None::<String>)
        .map_err(|e| AppError::Internal(format!("打开文件管理器失败: {e}")))
}

/// 应用关键路径（设置 → 关于）。
#[tauri::command]
pub fn get_app_paths(app: AppHandle) -> AppResult<AppPathsInfo> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| AppError::Internal(format!("无法获取应用数据目录: {e}")))?;
    let plugin_dir = plugins::plugin_root()?;
    let meta_dir = metadata::saku_meta_root()?;
    // 首次使用时这两个目录可能尚未创建；先补齐，保证「关于」里的点击直达不因目录缺失而失败
    let _ = std::fs::create_dir_all(&plugin_dir);
    let _ = std::fs::create_dir_all(&meta_dir);
    Ok(AppPathsInfo {
        db_path: data_dir.join("sakugame.db").to_string_lossy().to_string(),
        plugin_dir: plugin_dir.to_string_lossy().to_string(),
        meta_dir: meta_dir.to_string_lossy().to_string(),
    })
}

/// 通用「在文件管理器中打开」：`select = true` 时定位并高亮目标本身（用于 `.db` 文件）。
///
/// 复用 `tauri_plugin_opener`：Windows 下走 `SHOpenFolderAndSelectItems`，不像手写
/// `explorer /select,<path>` 那样在路径含空格时断参。
#[tauri::command]
pub fn open_in_explorer(app: AppHandle, path: String, select: Option<bool>) -> AppResult<()> {
    let target = PathBuf::from(path.trim());
    if target.as_os_str().is_empty() {
        return Err(AppError::InvalidInput("路径不能为空".into()));
    }
    if !target.is_absolute() {
        return Err(AppError::InvalidInput(format!(
            "必须提供绝对路径：{}",
            target.display()
        )));
    }
    if !target.exists() {
        return Err(AppError::InvalidInput(format!(
            "路径不存在：{}",
            target.display()
        )));
    }
    if select.unwrap_or(false) {
        use tauri_plugin_opener::OpenerExt;
        return app
            .opener()
            .reveal_item_in_dir(&target)
            .map_err(|e| AppError::Internal(format!("打开文件管理器失败: {e}")));
    }
    open_dir(&app, &target)
}

/// 打开仓库当前可达根目录（离线 / 不可达时返回明确错误，前端 toast）。
#[tauri::command]
pub fn open_repository_path(
    app: AppHandle,
    state: State<'_, AppState>,
    repository_id: i64,
) -> AppResult<()> {
    // 复用既有解析逻辑：它会写回 active_locator / 复位 is_offline / 刷新 last_ok_at
    let root = resolve_repository(&state.db, repository_id)?;
    let dir = PathBuf::from(root);
    if !dir.is_dir() {
        return Err(AppError::RepositoryUnreachable);
    }
    open_dir(&app, &dir)
}

/// 打开版本的仓库目录（`target = "repo"`）或缓存池目录（`target = "cache"`）。
#[tauri::command]
pub fn open_version_path(
    app: AppHandle,
    state: State<'_, AppState>,
    version_id: i64,
    target: String,
) -> AppResult<()> {
    let db = &state.db;
    if target != "repo" && target != "cache" {
        return Err(AppError::InvalidInput(format!(
            "未知的打开目标：{target}（仅支持 repo / cache）"
        )));
    }
    let repository_id: i64 = db.with(|conn| {
        conn.query_row(
            "SELECT g.repository_id FROM game_versions gv
             JOIN games g ON g.id = gv.game_id WHERE gv.id=?1",
            params![version_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(AppError::VersionNotFound(version_id))
    })?;
    // 仓库离线不该妨碍打开缓存池目录，因此只在 repo 目标时做可达性探测
    let repo_root = if target == "repo" {
        Some(resolve_repository(db, repository_id)?)
    } else {
        None
    };
    let pool = cache::pool_root(db).ok();
    let dir = db.with(|conn| {
        resolve_version_target(
            conn,
            repo_root.as_deref().map(Path::new),
            pool.as_deref(),
            version_id,
            &target,
        )
    })?;
    open_dir(&app, &dir)
}

// ---------------------------------------------------------------------------
// v0.5.0：收藏架（多收藏夹，多对多归属）
// ---------------------------------------------------------------------------

/// 收藏夹名称规范化：`trim()` 后非空、长度上限 32 字
fn normalize_collection_name(name: &str) -> AppResult<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput("收藏夹名称不能为空".into()));
    }
    if trimmed.chars().count() > 32 {
        return Err(AppError::InvalidInput("收藏夹名称不能超过 32 个字符".into()));
    }
    Ok(trimmed.to_string())
}

/// 重名校验：名称列 `COLLATE NOCASE`，不区分大小写；`exclude_id` 用于重命名排除自身
fn ensure_collection_name_free(
    conn: &Connection,
    name: &str,
    exclude_id: Option<i64>,
) -> AppResult<()> {
    let hit: Option<i64> = conn
        .query_row(
            "SELECT id FROM collections WHERE name = ?1 COLLATE NOCASE
             AND (?2 IS NULL OR id != ?2)",
            params![name, exclude_id],
            |r| r.get(0),
        )
        .optional()?;
    if hit.is_some() {
        return Err(AppError::InvalidInput("已存在同名收藏夹".into()));
    }
    Ok(())
}

/// 收藏夹存在性校验（不存在统一按业务错误返回）
fn ensure_collection_exists(conn: &Connection, collection_id: i64) -> AppResult<()> {
    let hit: Option<i64> = conn
        .query_row(
            "SELECT id FROM collections WHERE id=?1",
            params![collection_id],
            |r| r.get(0),
        )
        .optional()?;
    if hit.is_none() {
        return Err(AppError::InvalidInput("收藏夹不存在".into()));
    }
    Ok(())
}

fn list_collections_impl(conn: &Connection) -> AppResult<Vec<CollectionRow>> {
    let mut rows: Vec<CollectionRow> = {
        let mut stmt = conn.prepare(
            "SELECT id, name, sort_order, pinned, cover_path, created_at, updated_at FROM collections
             ORDER BY sort_order ASC, id ASC",
        )?;
        let collected: Vec<CollectionRow> = stmt
            .query_map([], |r| {
                Ok(CollectionRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    sort_order: r.get(2)?,
                    pinned: r.get::<_, i64>(3)? != 0,
                    cover_path: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                    game_ids: Vec::new(),
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        collected
    };

    // 只计有效档案（missing 不删关系、不计数；重扫找回后自动重新出现）
    let mut games_stmt = conn.prepare(
        "SELECT cg.game_id FROM collection_games cg
         JOIN games g ON g.id = cg.game_id
         WHERE cg.collection_id = ?1 AND g.status = 'ok'
         ORDER BY cg.game_id",
    )?;
    for row in rows.iter_mut() {
        row.game_ids = games_stmt
            .query_map(params![row.id], |r| r.get(0))?
            .filter_map(|r| r.ok())
            .collect();
    }
    Ok(rows)
}

fn create_collection_impl(conn: &Connection, name: &str) -> AppResult<CollectionRow> {
    let name = normalize_collection_name(name)?;
    ensure_collection_name_free(conn, &name, None)?;
    let tx = conn.unchecked_transaction()?;
    let next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM collections",
        [],
        |r| r.get(0),
    )?;
    let now = Db::now();
    tx.execute(
        "INSERT INTO collections(name, sort_order, created_at, updated_at) VALUES(?1, ?2, ?3, ?4)",
        params![name, next, now, now],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(CollectionRow {
        id,
        name,
        sort_order: next,
        pinned: false,
        cover_path: None,
        created_at: now.clone(),
        updated_at: now,
        game_ids: Vec::new(),
    })
}

fn rename_collection_impl(conn: &Connection, collection_id: i64, name: &str) -> AppResult<()> {
    let name = normalize_collection_name(name)?;
    ensure_collection_exists(conn, collection_id)?;
    ensure_collection_name_free(conn, &name, Some(collection_id))?;
    conn.execute(
        "UPDATE collections SET name=?1, updated_at=?2 WHERE id=?3",
        params![name, Db::now(), collection_id],
    )?;
    Ok(())
}

/// 删除收藏夹（级联清 `collection_games`，绝不动 `games`）
fn delete_collection_impl(conn: &Connection, collection_id: i64) -> AppResult<()> {
    let affected = conn.execute(
        "DELETE FROM collections WHERE id=?1",
        params![collection_id],
    )?;
    if affected == 0 {
        return Err(AppError::InvalidInput("收藏夹不存在".into()));
    }
    Ok(())
}

/// 手动重排：传入顺序取 `0, 1, 2, …`；未列出的收藏夹按原 `(sort_order, id)` 相对序接末尾
fn reorder_collections_impl(conn: &Connection, ordered_ids: &[i64]) -> AppResult<()> {
    let mut original: Vec<(i64, i64)> = {
        let mut stmt = conn.prepare("SELECT id, sort_order FROM collections")?;
        let collected: Vec<(i64, i64)> = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        collected
    };
    original.sort_by_key(|(id, order)| (*order, *id));

    // 去重 + 过滤不存在的 id（保持传入的相对顺序）
    let mut listed: Vec<i64> = Vec::new();
    for id in ordered_ids {
        if listed.contains(id) || !original.iter().any(|(oid, _)| oid == id) {
            continue;
        }
        listed.push(*id);
    }
    let rest: Vec<i64> = original
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !listed.contains(id))
        .collect();

    let tx = conn.unchecked_transaction()?;
    for (index, id) in listed.iter().chain(rest.iter()).enumerate() {
        tx.execute(
            "UPDATE collections SET sort_order=?1 WHERE id=?2",
            params![index as i64, *id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn add_games_to_collection_impl(
    conn: &Connection,
    collection_id: i64,
    game_ids: &[i64],
) -> AppResult<usize> {
    if game_ids.is_empty() {
        return Ok(0);
    }
    ensure_collection_exists(conn, collection_id)?;
    let tx = conn.unchecked_transaction()?;
    let now = Db::now();
    let mut inserted = 0usize;
    let mut seen: HashSet<i64> = HashSet::new();
    for game_id in game_ids {
        if !seen.insert(*game_id) {
            continue;
        }
        // 已存在的关系 IGNORE；不存在的 game 由 EXISTS 守卫跳过（避免外键报错）
        inserted += tx.execute(
            "INSERT OR IGNORE INTO collection_games(collection_id, game_id, added_at)
             SELECT ?1, ?2, ?3 WHERE EXISTS(SELECT 1 FROM games WHERE id = ?2)",
            params![collection_id, game_id, now],
        )?;
    }
    tx.commit()?;
    Ok(inserted)
}

fn remove_games_from_collection_impl(
    conn: &Connection,
    collection_id: i64,
    game_ids: &[i64],
) -> AppResult<usize> {
    if game_ids.is_empty() {
        return Ok(0);
    }
    ensure_collection_exists(conn, collection_id)?;
    let tx = conn.unchecked_transaction()?;
    let mut removed = 0usize;
    for game_id in game_ids {
        removed += tx.execute(
            "DELETE FROM collection_games WHERE collection_id=?1 AND game_id=?2",
            params![collection_id, game_id],
        )?;
    }
    tx.commit()?;
    Ok(removed)
}

/// 单游戏覆盖设置所属收藏夹集合（先删后插；供「编辑档案」使用）
fn set_game_collections_impl(
    conn: &Connection,
    game_id: i64,
    collection_ids: &[i64],
) -> AppResult<()> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM games WHERE id=?1",
            params![game_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(AppError::GameNotFound(game_id));
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM collection_games WHERE game_id=?1",
        params![game_id],
    )?;
    let now = Db::now();
    let mut seen: HashSet<i64> = HashSet::new();
    for collection_id in collection_ids {
        if !seen.insert(*collection_id) {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO collection_games(collection_id, game_id, added_at)
             SELECT ?1, ?2, ?3 WHERE EXISTS(SELECT 1 FROM collections WHERE id = ?1)",
            params![collection_id, game_id, now],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[tauri::command]
pub fn list_collections(state: State<'_, AppState>) -> AppResult<Vec<CollectionRow>> {
    state.db.with(list_collections_impl)
}

#[tauri::command]
pub fn create_collection(
    state: State<'_, AppState>,
    name: String,
) -> AppResult<CollectionRow> {
    state.db.with(|conn| create_collection_impl(conn, &name))
}

#[tauri::command]
pub fn rename_collection(
    state: State<'_, AppState>,
    collection_id: i64,
    name: String,
) -> AppResult<()> {
    state.db
        .with(|conn| rename_collection_impl(conn, collection_id, &name))
}

const COLLECTION_PIN_LIMIT: i64 = 5;

fn set_collection_pinned_impl(
    conn: &Connection,
    collection_id: i64,
    pinned: bool,
) -> AppResult<()> {
    let cur: Option<i64> = conn
        .query_row(
            "SELECT pinned FROM collections WHERE id=?1",
            params![collection_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(cur_pinned) = cur else {
        return Err(AppError::InvalidInput("收藏夹不存在".into()));
    };
    if pinned && cur_pinned == 0 {
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM collections WHERE pinned != 0",
            [],
            |r| r.get(0),
        )?;
        if cnt >= COLLECTION_PIN_LIMIT {
            return Err(AppError::InvalidInput(format!(
                "侧栏最多置顶 {COLLECTION_PIN_LIMIT} 个收藏夹"
            )));
        }
    }
    conn.execute(
        "UPDATE collections SET pinned=?1, updated_at=?2 WHERE id=?3",
        params![if pinned { 1 } else { 0 }, Db::now(), collection_id],
    )?;
    Ok(())
}

fn set_collection_cover_path_impl(
    conn: &Connection,
    collection_id: i64,
    cover_path: Option<&str>,
) -> AppResult<()> {
    ensure_collection_exists(conn, collection_id)?;
    conn.execute(
        "UPDATE collections SET cover_path=?1, updated_at=?2 WHERE id=?3",
        params![cover_path, Db::now(), collection_id],
    )?;
    Ok(())
}

#[tauri::command]
pub fn delete_collection(state: State<'_, AppState>, collection_id: i64) -> AppResult<()> {
    state
        .db
        .with(|conn| delete_collection_impl(conn, collection_id))?;
    metadata::remove_bookshelf_cover(collection_id);
    Ok(())
}

#[tauri::command]
pub fn set_collection_pinned(
    state: State<'_, AppState>,
    collection_id: i64,
    pinned: bool,
) -> AppResult<()> {
    state
        .db
        .with(|conn| set_collection_pinned_impl(conn, collection_id, pinned))
}

#[tauri::command]
pub fn set_collection_cover(
    state: State<'_, AppState>,
    collection_id: i64,
    source_path: String,
) -> AppResult<String> {
    state
        .db
        .with(|conn| ensure_collection_exists(conn, collection_id))?;
    let saved = metadata::import_bookshelf_cover(collection_id, Path::new(&source_path))?;
    state
        .db
        .with(|conn| set_collection_cover_path_impl(conn, collection_id, Some(&saved)))?;
    Ok(saved)
}

#[tauri::command]
pub fn clear_collection_cover(state: State<'_, AppState>, collection_id: i64) -> AppResult<()> {
    state
        .db
        .with(|conn| set_collection_cover_path_impl(conn, collection_id, None))?;
    metadata::remove_bookshelf_cover(collection_id);
    Ok(())
}

#[tauri::command]
pub fn reorder_collections(
    state: State<'_, AppState>,
    ordered_ids: Vec<i64>,
) -> AppResult<()> {
    state.db
        .with(|conn| reorder_collections_impl(conn, &ordered_ids))
}

#[tauri::command]
pub fn add_games_to_collection(
    state: State<'_, AppState>,
    collection_id: i64,
    game_ids: Vec<i64>,
) -> AppResult<usize> {
    state
        .db
        .with(|conn| add_games_to_collection_impl(conn, collection_id, &game_ids))
}

#[tauri::command]
pub fn remove_games_from_collection(
    state: State<'_, AppState>,
    collection_id: i64,
    game_ids: Vec<i64>,
) -> AppResult<usize> {
    state
        .db
        .with(|conn| remove_games_from_collection_impl(conn, collection_id, &game_ids))
}

#[tauri::command]
pub fn set_game_collections(
    state: State<'_, AppState>,
    game_id: i64,
    collection_ids: Vec<i64>,
) -> AppResult<()> {
    state
        .db
        .with(|conn| set_game_collections_impl(conn, game_id, &collection_ids))
}

// ---------------------------------------------------------------------------
// v0.5.0：单测（纯函数 + 查询口径；不触发任何系统进程）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_cmd_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        (Db::open(&path).expect("open db"), dir)
    }

    /// 建一个「1 仓库 / 1 档案 / 1 版本」的最小夹具，返回 `(repository_id, game_id, version_id)`
    fn seed_game_with_version(
        db: &Db,
        game_rel: &str,
        version_rel: &str,
    ) -> (i64, i64, i64) {
        db.with(|c| -> AppResult<(i64, i64, i64)> {
            c.execute(
                "INSERT INTO repositories(name, relative_root, created_at) VALUES('r', 'Game', 'now')",
                [],
            )?;
            let repo_id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO games(repository_id, relative_path, layout, display_name, created_at, updated_at)
                 VALUES(?1, ?2, 'standard', '示例档案', 'now', 'now')",
                params![repo_id, game_rel],
            )?;
            let game_id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name, game_type, created_at, updated_at)
                 VALUES(?1, ?2, 'v1', 'v1', 'folder', 'now', 'now')",
                params![game_id, version_rel],
            )?;
            let version_id = c.last_insert_rowid();
            Ok((repo_id, game_id, version_id))
        })
        .expect("seed")
    }

    fn insert_cache(
        db: &Db,
        repo_id: i64,
        game_id: i64,
        version_id: i64,
        dest_rel: &str,
        status: &str,
    ) {
        db.with(|c| -> AppResult<()> {
            c.execute(
                "INSERT INTO cache_entries(
                    repository_id, game_id, version_id, repo_no, dest_rel,
                    size_bytes, file_count, status, created_at)
                 VALUES(?1, ?2, ?3, '01', ?4, 0, 0, ?5, 'now')",
                params![repo_id, game_id, version_id, dest_rel, status],
            )?;
            Ok(())
        })
        .expect("insert cache entry");
    }

    fn game_row_of(db: &Db, game_id: i64) -> GameRow {
        db.with(|c| {
            let sql = format!("{GAME_ROW_SQL} WHERE g.id=?1");
            Ok(c.query_row(&sql, params![game_id], map_game_row)?)
        })
        .expect("query game row")
    }

    // ---- parse_release_year ----

    #[test]
    fn parse_release_year_accepts_common_formats() {
        assert_eq!(parse_release_year(Some("2024-12-08")), Some(2024));
        assert_eq!(parse_release_year(Some("2024/12/08")), Some(2024));
        assert_eq!(parse_release_year(Some("2024年12月8日")), Some(2024));
        assert_eq!(parse_release_year(Some("2025 年 8 月 21 日")), Some(2025));
        assert_eq!(parse_release_year(Some("Dec 8, 2024")), Some(2024));
    }

    #[test]
    fn parse_release_year_rejects_invalid() {
        assert_eq!(parse_release_year(None), None);
        assert_eq!(parse_release_year(Some("   ")), None);
        assert_eq!(parse_release_year(Some("TBA")), None);
        // 5 位数字段是编号，不得被截成 4 位年份
        assert_eq!(parse_release_year(Some("12345")), None);
        // 越界年份
        assert_eq!(parse_release_year(Some("1975-01-01")), None);
        assert_eq!(parse_release_year(Some("2101")), None);
    }

    // ---- parse_release_date_key ----

    #[test]
    fn parse_release_date_key_accepts_common_formats() {
        assert_eq!(parse_release_date_key(Some("2024-12-08")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("2024/12/08")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("2024.12.08")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("2024年12月8日")), Some(20241208));
        assert_eq!(
            parse_release_date_key(Some("2025 年 8 月 21 日")),
            Some(20250821)
        );
        assert_eq!(parse_release_date_key(Some("2024/8/1")), Some(20240801));
        assert_eq!(parse_release_date_key(Some("Dec 8, 2024")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("December 8, 2024")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("8 Dec, 2024")), Some(20241208));
        assert_eq!(parse_release_date_key(Some("Aug 21, 2025")), Some(20250821));
    }

    #[test]
    fn parse_release_date_key_fills_incomplete_dates() {
        assert_eq!(parse_release_date_key(Some("2025-08")), Some(20250801));
        assert_eq!(parse_release_date_key(Some("2025年8月")), Some(20250801));
        assert_eq!(parse_release_date_key(Some("Aug 2025")), Some(20250801));
        assert_eq!(parse_release_date_key(Some("August 2025")), Some(20250801));
        assert_eq!(parse_release_date_key(Some("2025")), Some(20250101));
    }

    #[test]
    fn parse_release_date_key_rejects_invalid() {
        assert_eq!(parse_release_date_key(None), None);
        assert_eq!(parse_release_date_key(Some("   ")), None);
        assert_eq!(parse_release_date_key(Some("TBA")), None);
        assert_eq!(parse_release_date_key(Some("Coming soon")), None);
        assert_eq!(parse_release_date_key(Some("即将推出")), None);
        // 5 位数字段是编号，不得被当成日期
        assert_eq!(parse_release_date_key(Some("12345")), None);
        // 越界年份
        assert_eq!(parse_release_date_key(Some("1975-01-01")), None);
        assert_eq!(parse_release_date_key(Some("2101")), None);
        // 越界月 / 日
        assert_eq!(parse_release_date_key(Some("2024-13-01")), None);
        assert_eq!(parse_release_date_key(Some("2024-02-32")), None);
    }

    // ---- probe_repository_root ----

    #[test]
    fn probe_repository_root_picks_reachable_entry() {
        let reachable = std::env::temp_dir().to_string_lossy().to_string();
        let locators = vec![
            RepositoryLocator {
                kind: "drive".into(),
                path_template: "Q:\\definitely-not-exists\\sakugame".into(),
                last_ok_at: None,
            },
            RepositoryLocator {
                kind: "ip".into(),
                path_template: reachable.clone(),
                last_ok_at: None,
            },
        ];
        let got = probe_repository_root(&locators).expect("应命中可达项");
        assert_eq!(got.1, reachable);
    }

    #[test]
    fn probe_repository_root_none_when_all_unreachable() {
        let locators = vec![RepositoryLocator {
            kind: "drive".into(),
            path_template: "Q:\\definitely-not-exists\\sakugame".into(),
            last_ok_at: None,
        }];
        assert!(probe_repository_root(&locators).is_none());
    }

    // ---- resolve_version_target ----

    #[test]
    fn resolve_version_target_repo_joins_version_path_only() {
        let (db, repo_root) = temp_db("vt_repo");
        let (_, _, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        // `game_versions.relative_path` 已含游戏目录，正确落点是 <root>/G0001/v1
        let expected = repo_root.join("G0001").join("v1");
        std::fs::create_dir_all(&expected).unwrap();

        let got = db
            .with(|c| resolve_version_target(c, Some(&repo_root), None, version_id, "repo"))
            .expect("repo 目标应解析成功");
        assert_eq!(got, expected, "不得再拼接 game.relative_path");
    }

    #[test]
    fn resolve_version_target_repo_offline_reports_unreachable() {
        let (db, _dir) = temp_db("vt_offline");
        let (_, _, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let err = db
            .with(|c| resolve_version_target(c, None, None, version_id, "repo"))
            .unwrap_err();
        assert!(matches!(err, AppError::RepositoryUnreachable));
    }

    #[test]
    fn resolve_version_target_cache_only_accepts_ok_entries() {
        let (db, dir) = temp_db("vt_cache");
        let (repo_id, game_id, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let pool = dir.join("pool");
        insert_cache(&db, repo_id, game_id, version_id, "01/G0001/v1", "missing");

        // missing 记录不算「已缓存」
        let err = db
            .with(|c| resolve_version_target(c, None, Some(&pool), version_id, "cache"))
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)), "missing 应被拒绝");

        // 改成 ok 但池内目录不存在 → 仍报错
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE cache_entries SET status='ok' WHERE version_id=?1",
                params![version_id],
            )?;
            Ok(())
        })
        .unwrap();
        let err = db
            .with(|c| resolve_version_target(c, None, Some(&pool), version_id, "cache"))
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)), "目录缺失应被拒绝");

        // 目录就位 → 成功
        let expected = pool.join("01").join("G0001").join("v1");
        std::fs::create_dir_all(&expected).unwrap();
        let got = db
            .with(|c| resolve_version_target(c, None, Some(&pool), version_id, "cache"))
            .expect("cache 目标应解析成功");
        assert_eq!(got, expected);
    }

    #[test]
    fn resolve_version_target_cache_without_pool_config() {
        let (db, _dir) = temp_db("vt_nopool");
        let (repo_id, game_id, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        insert_cache(&db, repo_id, game_id, version_id, "01/G0001/v1", "ok");
        let err = db
            .with(|c| resolve_version_target(c, None, None, version_id, "cache"))
            .unwrap_err();
        assert!(matches!(err, AppError::CacheNotConfigured));
    }

    #[test]
    fn resolve_version_target_rejects_unknown_target() {
        let (db, dir) = temp_db("vt_unknown");
        let (_, _, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let err = db
            .with(|c| resolve_version_target(c, Some(&dir), Some(&dir), version_id, "ud"))
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)));
    }

    // ---- GameRow 查询 ----

    #[test]
    fn game_row_without_metadata_is_null_safe() {
        let (db, _dir) = temp_db("row_nometa");
        let (_, game_id, _) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let row = game_row_of(&db, game_id);
        assert!(row.meta_workno.is_none());
        assert!(row.meta_title.is_none());
        assert!(row.meta_work_type.is_none());
        assert!(row.meta_age_category.is_none());
        assert!(row.meta_release_year.is_none());
        assert!(row.meta_maker_name.is_none());
        assert!(row.meta_maker_id.is_none());
        assert!(row.meta_tag_ids.is_empty());
        assert!(row.meta_tags.is_empty());
        assert!(row.meta_creators.is_none());
        assert!(row.meta_rating.is_none());
        assert!(row.meta_cover_path.is_none());
        assert!(!row.has_cached_version);
        assert!(row.meta_series_name.is_none(), "无元数据时 series_name 为空");
    }

    #[test]
    fn game_row_exposes_metadata_fields() {
        let (db, _dir) = temp_db("row_meta");
        let (_, game_id, _) = seed_game_with_version(&db, "G0001", "G0001/v1");
        db.with(|c| -> AppResult<()> {
            c.execute(
                "INSERT INTO game_metadata(
                    game_id, workno, title, work_type, age_category, release_date,
                    series_name, maker_name, maker_id, tags_json, creators_json, updated_at)
                 VALUES(?1, 'RJ0001', '标题', 'ADV', 'R18', 'Dec 8, 2024',
                        '系列乙', '社团A', 'maker-1', '[\"326\"]',
                        '{\"illust_by\":[\"原画A\"],\"scenario_by\":[],\"voice_by\":[],\"music_by\":[]}',
                        'now')",
                params![game_id],
            )?;
            Ok(())
        })
        .unwrap();

        let row = game_row_of(&db, game_id);
        assert_eq!(row.meta_workno.as_deref(), Some("RJ0001"));
        assert_eq!(row.meta_title.as_deref(), Some("标题"));
        assert_eq!(row.meta_work_type.as_deref(), Some("ADV"));
        assert_eq!(row.meta_age_category.as_deref(), Some("R18"));
        assert_eq!(row.meta_release_year, Some(2024));
        assert_eq!(row.meta_series_name.as_deref(), Some("系列乙"));
        assert_eq!(row.meta_maker_name.as_deref(), Some("社团A"));
        assert_eq!(row.meta_maker_id.as_deref(), Some("maker-1"));
        assert_eq!(row.meta_tag_ids, vec!["326".to_string()]);
        let creators = row.meta_creators.expect("creators 应反序列化成功");
        assert_eq!(creators.illust_by, vec!["原画A".to_string()]);
        assert!(creators.scenario_by.is_empty());
        // v0.6.0：详情页标签项与 `get_game` 同口径解析（`326` 属扩展插件词表，内置词表未收录 → 不展示）
        assert!(
            crate::catalog::catalog()
                .display_tag_items(&row.meta_tag_ids)
                .is_empty(),
            "内置词表未收录的插件标签不应出现在展示标签里"
        );
    }

    /// v0.5.0：GameRow 同时携带档案时间（版本层锚点最新值）与发售日标准化键
    #[test]
    fn game_row_carries_archive_time_and_release_key() {
        let (db, _dir) = temp_db("row_archive");
        let (_, game_id, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE game_versions SET anchor_created_at=1750000000 WHERE id=?1",
                params![version_id],
            )?;
            c.execute(
                "INSERT INTO game_metadata(game_id, release_date, updated_at)
                 VALUES(?1, 'Dec 8, 2024', 'now')",
                params![game_id],
            )?;
            Ok(())
        })
        .expect("seed archive/release");

        let row = game_row_of(&db, game_id);
        assert_eq!(row.archive_time_secs, Some(1_750_000_000));
        assert_eq!(row.meta_release_date_key, Some(20241208));
        assert_eq!(row.meta_release_year, Some(2024), "既有年份字段保持可用");
    }

    #[test]
    fn has_cached_version_counts_only_ok_cache() {
        let (db, _dir) = temp_db("row_cached");
        let (repo_id, game_id, version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");
        insert_cache(&db, repo_id, game_id, version_id, "01/G0001/v1", "missing");
        assert!(
            !game_row_of(&db, game_id).has_cached_version,
            "missing 记录不得算作已缓存"
        );

        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE cache_entries SET status='ok' WHERE version_id=?1",
                params![version_id],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(game_row_of(&db, game_id).has_cached_version);
    }

    // ---- v0.5.0：收藏架（多收藏夹） ----

    #[test]
    fn collection_create_rejects_blank_and_duplicate_names() {
        let (db, _dir) = temp_db("col_create");
        let created = db
            .with(|c| create_collection_impl(c, "  动作  "))
            .expect("create");
        assert_eq!(created.name, "动作", "名称应 trim 后入库");
        assert_eq!(created.sort_order, 0, "首个收藏夹 sort_order = 0");

        // 大小写差异视为重名（COLLATE NOCASE）
        let dup = db.with(|c| create_collection_impl(c, "动作"));
        assert!(matches!(dup, Err(AppError::InvalidInput(_))));
        db.with(|c| create_collection_impl(c, "Action"))
            .expect("首个 Action");
        let dup_case = db.with(|c| create_collection_impl(c, " action "));
        assert!(matches!(dup_case, Err(AppError::InvalidInput(_))));

        // 空名 / 超长名
        assert!(matches!(
            db.with(|c| create_collection_impl(c, "   ")),
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            db.with(|c| create_collection_impl(c, &"长".repeat(33))),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn collection_reorder_keeps_unlisted_relative_order() {
        let (db, _dir) = temp_db("col_order");
        let ids: Vec<i64> = ["甲", "乙", "丙", "丁"]
            .iter()
            .map(|n| {
                db.with(|c| create_collection_impl(c, n))
                    .expect("create")
                    .id
            })
            .collect();

        // 只把丁提到最前：未列出的甲 / 乙 / 丙按原相对序接在后面
        db.with(|c| reorder_collections_impl(c, &[ids[3]]))
            .expect("reorder");
        let names: Vec<String> = db
            .with(|c| list_collections_impl(c))
            .expect("list")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            names,
            vec!["丁", "甲", "乙", "丙"],
            "未列出项按原 (sort_order, id) 相对序排到末尾"
        );

        // 重复 id 去重、不存在的 id 忽略
        db.with(|c| reorder_collections_impl(c, &[ids[1], 9999, ids[1], ids[0]]))
            .expect("reorder2");
        let names2: Vec<String> = db
            .with(|c| list_collections_impl(c))
            .expect("list")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names2, vec!["乙", "甲", "丁", "丙"]);
    }

    #[test]
    fn collection_membership_is_idempotent_and_missing_filtered() {
        let (db, _dir) = temp_db("col_membership");
        let (_, game_a, _) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let (_, game_b, _) = seed_game_with_version(&db, "G0002", "G0002/v1");
        let c1 = db
            .with(|c| create_collection_impl(c, "主收藏"))
            .expect("c1")
            .id;
        let c2 = db
            .with(|c| create_collection_impl(c, "二收藏"))
            .expect("c2")
            .id;

        // 批量加入幂等：重复 id 去重、重复加入不新增
        let added = db
            .with(|c| add_games_to_collection_impl(c, c1, &[game_a, game_b, game_a]))
            .expect("add");
        assert_eq!(added, 2);
        let again = db
            .with(|c| add_games_to_collection_impl(c, c1, &[game_a, game_b]))
            .expect("add again");
        assert_eq!(again, 0, "重复加入不得新增关系");

        // 多对多：同一游戏可同时属于多个收藏夹
        db.with(|c| add_games_to_collection_impl(c, c2, &[game_a]))
            .expect("add c2");
        let listed = db.with(|c| list_collections_impl(c)).expect("list");
        assert_eq!(listed[0].game_ids, vec![game_a, game_b]);
        assert_eq!(listed[1].game_ids, vec![game_a]);

        // missing 不计入但关系保留；恢复 ok 后自动重新出现
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='missing' WHERE id=?1",
                params![game_a],
            )?;
            Ok(())
        })
        .unwrap();
        let filtered = db.with(|c| list_collections_impl(c)).expect("list missing");
        assert_eq!(filtered[0].game_ids, vec![game_b], "missing 游戏不得计入");
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='ok' WHERE id=?1",
                params![game_a],
            )?;
            Ok(())
        })
        .unwrap();
        let restored = db.with(|c| list_collections_impl(c)).expect("list restored");
        assert_eq!(
            restored[0].game_ids,
            vec![game_a, game_b],
            "失效找回后应自动恢复显示"
        );

        // 批量移出：不存在的关系返回 0
        let removed = db
            .with(|c| remove_games_from_collection_impl(c, c1, &[game_a, game_b]))
            .expect("remove");
        assert_eq!(removed, 2);
        let removed_again = db
            .with(|c| remove_games_from_collection_impl(c, c1, &[game_a]))
            .expect("remove again");
        assert_eq!(removed_again, 0);

        // 单游戏覆盖设置：先删后插
        db.with(|c| set_game_collections_impl(c, game_a, &[c2]))
            .expect("set");
        let after_set = db.with(|c| list_collections_impl(c)).expect("list after set");
        assert!(after_set[0].game_ids.is_empty());
        assert_eq!(after_set[1].game_ids, vec![game_a]);
        assert!(matches!(
            db.with(|c| set_game_collections_impl(c, 999, &[])),
            Err(AppError::GameNotFound(999))
        ));
        // 加入不存在的收藏夹被静默忽略（外键守卫）
        db.with(|c| set_game_collections_impl(c, game_b, &[9999]))
            .expect("unknown collection ignored");
        let after_unknown = db.with(|c| list_collections_impl(c)).expect("list after unknown");
        assert!(after_unknown.iter().all(|c| !c.game_ids.contains(&game_b)));
    }

    #[test]
    fn collection_rename_delete_and_persistence() {
        let (db, dir) = temp_db("col_rename");
        let (_, game_a, _) = seed_game_with_version(&db, "G0001", "G0001/v1");
        let c1 = db
            .with(|c| create_collection_impl(c, "旧名"))
            .expect("c1")
            .id;
        let c2 = db
            .with(|c| create_collection_impl(c, "另一个"))
            .expect("c2")
            .id;
        db.with(|c| add_games_to_collection_impl(c, c1, &[game_a]))
            .expect("add");

        // 重命名：撞名拒绝（含大小写差异）；改自身同名允许
        assert!(matches!(
            db.with(|c| rename_collection_impl(c, c2, " 旧名 ")),
            Err(AppError::InvalidInput(_))
        ));
        db.with(|c| rename_collection_impl(c, c1, "新名"))
            .expect("rename");
        db.with(|c| rename_collection_impl(c, c1, "新名"))
            .expect("rename to self name");

        // 删除：只删收藏夹与关联，绝不动 games
        db.with(|c| delete_collection_impl(c, c1)).expect("delete");
        let (games, left): (i64, i64) = db
            .with(|c| {
                let games = c.query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))?;
                let left = c.query_row("SELECT COUNT(*) FROM collection_games", [], |r| r.get(0))?;
                Ok((games, left))
            })
            .expect("count");
        assert_eq!(games, 1, "删收藏夹不得删除游戏档案");
        assert_eq!(left, 0, "关联应被级联清空");
        assert!(matches!(
            db.with(|c| delete_collection_impl(c, c1)),
            Err(AppError::InvalidInput(_))
        ));

        // 重开库：重命名 / 删除均已持久化
        drop(db);
        let db2 = Db::open(&dir.join("test.db")).expect("reopen");
        let names: Vec<String> = db2
            .with(|c| list_collections_impl(c))
            .expect("list")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["另一个"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collection_pin_limit_and_cover_path() {
        let (db, dir) = temp_db("col_pin_cov");
        let mut ids = Vec::new();
        for i in 1..=6 {
            let id = db
                .with(|c| create_collection_impl(c, &format!("书架{i}")))
                .expect("create")
                .id;
            ids.push(id);
        }
        // 前 5 个可置顶
        for &id in &ids[..5] {
            db.with(|c| set_collection_pinned_impl(c, id, true))
                .expect("pin within limit");
        }
        // 第 6 个拒绝
        assert!(matches!(
            db.with(|c| set_collection_pinned_impl(c, ids[5], true)),
            Err(AppError::InvalidInput(_))
        ));
        // 取消一个后可再置顶第 6 个
        db.with(|c| set_collection_pinned_impl(c, ids[0], false))
            .expect("unpin");
        db.with(|c| set_collection_pinned_impl(c, ids[5], true))
            .expect("pin after unpin");

        // 设置与清空封面路径
        db.with(|c| set_collection_cover_path_impl(c, ids[0], Some("C:\\meta\\1.webp")))
            .expect("set cover");
        let list = db.with(list_collections_impl).expect("list");
        let first = list.iter().find(|c| c.id == ids[0]).unwrap();
        assert!(!first.pinned);
        assert_eq!(first.cover_path.as_deref(), Some("C:\\meta\\1.webp"));

        db.with(|c| set_collection_cover_path_impl(c, ids[0], None))
            .expect("clear cover");
        let list2 = db.with(list_collections_impl).expect("list2");
        assert!(list2.iter().find(|c| c.id == ids[0]).unwrap().cover_path.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.6.0 v2：自定义语言词表 ----

    fn version_languages(db: &Db, version_id: i64) -> String {
        db.with(|c| -> AppResult<String> {
            Ok(c.query_row(
                "SELECT languages_json FROM game_versions WHERE id=?1",
                params![version_id],
                |r| r.get(0),
            )?)
        })
        .expect("read languages")
    }

    #[test]
    fn custom_language_add_validates_and_dedupes() {
        let (db, dir) = temp_db("lang_add");
        // 空值拦截
        assert!(add_custom_language_impl(&db, "   ").is_err());
        // 与内置 6 项重名拦截（ASCII 大小写不敏感）
        assert!(add_custom_language_impl(&db, "汉化").is_err());
        assert!(add_custom_language_impl(&db, "ai").is_err());
        // 正常添加：trim 后入表
        let list = add_custom_language_impl(&db, "  粤语 ").expect("add 粤语");
        assert_eq!(list, vec!["粤语".to_string()]);
        // 重复添加拦截
        assert!(add_custom_language_impl(&db, "粤语").is_err());
        // 已落库
        assert_eq!(read_custom_languages(&db).expect("read"), vec!["粤语".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_language_delete_cascades_all_versions() {
        let (db, dir) = temp_db("lang_delete");
        let (_, _, v1) = seed_game_with_version(&db, "GameA", "GameA/Ver1");
        let (_, _, v2) = seed_game_with_version(&db, "GameB", "GameB/Ver1");
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE game_versions SET languages_json=?1 WHERE id=?2",
                params![r#"["粤语","汉化"]"#, v1],
            )?;
            c.execute(
                "UPDATE game_versions SET languages_json=?1 WHERE id=?2",
                params![r#"["粤语"]"#, v2],
            )?;
            Ok(())
        })
        .expect("seed languages");

        add_custom_language_impl(&db, "粤语").expect("add");
        assert_eq!(
            count_versions_using_language_impl(&db, "粤语").expect("count"),
            2
        );

        // 删除：词表移除 + 所有版本级联清除，其它语言保留
        let list = delete_custom_language_impl(&db, "粤语").expect("delete");
        assert!(list.is_empty());
        assert_eq!(
            count_versions_using_language_impl(&db, "粤语").expect("count after"),
            0
        );
        assert_eq!(version_languages(&db, v1), r#"["汉化"]"#);
        assert_eq!(version_languages(&db, v2), "[]");

        // 内置语言不可删除
        assert!(delete_custom_language_impl(&db, "汉化").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_languages_trims_and_dedupes_in_order() {
        assert_eq!(
            normalize_languages(vec![
                " 汉化 ".to_string(),
                "AI".to_string(),
                "汉化".to_string(),
                "".to_string(),
                "官中".to_string(),
            ]),
            vec!["汉化".to_string(), "AI".to_string(), "官中".to_string()]
        );
    }

    // ---- v0.6.0 v2：JSON 列容错与「我的随笔」隔离 ----

    #[test]
    fn parse_json_string_list_tolerates_bad_input() {
        assert!(parse_json_string_list(None).is_empty());
        assert!(parse_json_string_list(Some("not json".to_string())).is_empty());
        assert!(parse_json_string_list(Some("[]".to_string())).is_empty());
        assert_eq!(
            parse_json_string_list(Some(r#"["汉化","AI"]"#.to_string())),
            vec!["汉化".to_string(), "AI".to_string()]
        );
    }

    /// 随笔只存在 games.user_notes_json，读写不得触碰在线元数据
    #[test]
    fn user_notes_parse_and_keep_metadata_untouched() {
        let (db, dir) = temp_db("user_notes");
        let (_, game_id, _) = seed_game_with_version(&db, "GameA", "GameA/Ver1");
        let notes = r#"[{"heading":"攻略","body":"第一段落","images":[{"url":"","local_path":"C:/x/1.png"}]}]"#;
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET user_notes_json=?1 WHERE id=?2",
                params![notes, game_id],
            )?;
            c.execute(
                "INSERT INTO game_metadata(game_id, source, title, updated_at)
                 VALUES(?1, 'manual', '在线标题', 'now')",
                params![game_id],
            )?;
            Ok(())
        })
        .expect("seed notes");

        let parsed = db.with(|c| load_user_notes(c, game_id)).expect("load notes");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].heading.as_deref(), Some("攻略"));
        assert_eq!(parsed[0].body, "第一段落");
        assert_eq!(parsed[0].images.len(), 1);
        assert_eq!(parsed[0].images[0].local_path.as_deref(), Some("C:/x/1.png"));

        // 元数据行原样保留
        let title: String = db
            .with(|c| -> AppResult<String> {
                Ok(c.query_row(
                    "SELECT title FROM game_metadata WHERE game_id=?1",
                    params![game_id],
                    |r| r.get(0),
                )?)
            })
            .expect("read metadata");
        assert_eq!(title, "在线标题");

        // 未配置随笔的游戏读到空数组而非报错
        let (_, other_id, _) = seed_game_with_version(&db, "GameB", "GameB/Ver1");
        let empty = db
            .with(|c| load_user_notes(c, other_id))
            .expect("load empty notes");
        assert!(empty.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.6.0 v3：元数据状态 / 版本语言汇总 / Markdown 字段序列化 ----

    /// `meta_fetched`：无记录与 `source='manual'` 为未获取，在线来源为已获取
    #[test]
    fn meta_fetched_reflects_online_source() {
        let (db, dir) = temp_db("meta_fetched");
        let (_, game_id, _) = seed_game_with_version(&db, "GameA", "GameA/Ver1");

        // 无 game_metadata 记录 → 未获取
        assert!(!game_row_of(&db, game_id).meta_fetched);

        // 手动来源 → 仍未获取
        db.with(|c| {
            metadata::save_game_metadata(
                c,
                &crate::models::GameMetadata {
                    game_id,
                    source: "manual".into(),
                    title: Some("手填标题".into()),
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .expect("save manual");
        assert!(!game_row_of(&db, game_id).meta_fetched);

        // 在线来源 → 已获取
        db.with(|c| {
            metadata::save_game_metadata(
                c,
                &crate::models::GameMetadata {
                    game_id,
                    source: "steam".into(),
                    title: Some("在线标题".into()),
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .expect("save steam");
        assert!(game_row_of(&db, game_id).meta_fetched);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 语言汇总只统计 `status='ok'` 版本，词表内按固定顺序、词表外按出现顺序追加
    #[test]
    fn version_languages_aggregate_only_ok_versions_in_order() {
        let (db, dir) = temp_db("version_languages");
        let (_, game_id, v1) = seed_game_with_version(&db, "GameA", "GameA/Ver1");
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE game_versions SET languages_json=?1 WHERE id=?2",
                params![r#"["官中","英文","自定义补丁"]"#, v1],
            )?;
            c.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                    game_type, status, languages_json, created_at, updated_at)
                 VALUES(?1, 'GameA/Ver2', 'v2', 'v2', 'folder', 'ok', '[\"机翻\",\"官中\"]', 'now', 'now')",
                params![game_id],
            )?;
            // 缺失版本不参与汇总
            c.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                    game_type, status, languages_json, created_at, updated_at)
                 VALUES(?1, 'GameA/Ver3', 'v3', 'v3', 'folder', 'missing', '[\"日文\"]', 'now', 'now')",
                params![game_id],
            )?;
            Ok(())
        })
        .expect("seed languages");

        let expected = vec![
            "机翻".to_string(),
            "官中".to_string(),
            "英文".to_string(),
            "自定义补丁".to_string(),
        ];
        let single = db
            .with(|c| load_game_languages(c, game_id))
            .expect("single game languages");
        assert_eq!(single, expected);
        let all = db
            .with(|c| load_all_game_languages(c))
            .expect("all game languages");
        assert_eq!(all.get(&game_id), Some(&expected));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn order_languages_prefers_vocab_order() {
        assert_eq!(
            order_languages(vec![
                "英文".to_string(),
                "自定义A".to_string(),
                "官中".to_string(),
                "英文".to_string(),
                "  ".to_string(),
                "机翻".to_string(),
            ]),
            vec![
                "机翻".to_string(),
                "官中".to_string(),
                "英文".to_string(),
                "自定义A".to_string(),
            ]
        );
    }

    /// 缺省 markdown 反序列化为 false；false 不落库；true 正常序列化
    #[test]
    fn metadata_detail_section_markdown_serde() {
        let sec: MetadataDetailSection =
            serde_json::from_str(r#"{"heading":null,"body":"b","images":[]}"#).expect("parse");
        assert!(!sec.markdown);
        let json = serde_json::to_string(&sec).expect("serialize");
        assert!(!json.contains("markdown"), "关闭时不应写出该键: {json}");

        let on = MetadataDetailSection {
            markdown: true,
            ..sec
        };
        let json = serde_json::to_string(&on).expect("serialize on");
        assert!(
            json.contains(r#""markdown":true"#),
            "开启时应写出该键: {json}"
        );
    }

    #[test]
    fn parse_bool_setting_accepts_history_forms() {
        assert!(parse_bool_setting("true"));
        assert!(parse_bool_setting("TRUE"));
        assert!(parse_bool_setting("1"));
        assert!(!parse_bool_setting("false"));
        assert!(!parse_bool_setting("0"));
        assert!(!parse_bool_setting(""));
    }
}