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
    AlterRef, AlterSummary, AppPathsInfo, AppUpdateInfo, ArchivePlacement, ArchivePreflightResult,
    ArchiveVersionBrief, ArchiveVersionPlacement, BlocklistRow, CacheConfig, CacheUsage,
    CollectionRow, DeleteCachePreview, DrawRecommendRequest, DrawRecommendResult,
    EvictionFeedbackPayload, EvictionPlanResult, ExecutableRow, ExeCandidate, GameDetail,
    GameMetadata, GameMetadataPatch, GameRow, GameVersionRow, GlobalNotePatch, GlobalNoteRow,
    LocatorKind, MetaImageKind,
    MetadataConflictChoice, MetadataCreators, MetadataDetailSection, MetadataFetchOutcome,
    MetadataSearchItem, MissingGameRow, NetworkConfig, NewRepository, RecommendFilter,
    RecommendPoolCount, RepositoryDeletePreview, RepositoryLocator, RepositoryRow, ScanPhase,
    ScanProgress, ScanScope, ScanSummary, SearchHint, TransferPreflight, TransferTaskView,
    UserPathProbeResult, VersionDetectedUserPaths,
    UnblockOutcome, VersionState, VideoAvailability, WritebackCandidates,
};
use crate::play_monitor;
use crate::play_monitor::PlayMonitor;
use crate::recommend;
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
/// `28` repo_storage_type（v0.7.0，所属仓库类型 hdd / ssd）→ `29` user_rating（用户评分）。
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
        r.storage_type,
        g.user_rating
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

pub(crate) fn update_game_user_rating_in_conn(
    conn: &rusqlite::Connection,
    game_id: i64,
    user_rating: Option<f64>,
) -> AppResult<()> {
    if let Some(r) = user_rating {
        if !r.is_finite() || !(0.0..=5.0).contains(&r) {
            return Err(AppError::InvalidInput("用户评分需在 0 ~ 5 之间".into()));
        }
    }
    let affected = conn.execute(
        "UPDATE games SET user_rating=?1, updated_at=?2 WHERE id=?3",
        params![user_rating, Db::now(), game_id],
    )?;
    if affected == 0 {
        return Err(AppError::GameNotFound(game_id));
    }
    Ok(())
}

#[tauri::command]
pub fn set_game_user_rating(
    state: State<'_, AppState>,
    game_id: i64,
    user_rating: Option<f64>,
) -> AppResult<()> {
    state
        .db
        .with(|conn| update_game_user_rating_in_conn(conn, game_id, user_rating))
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
    delete_version_impl(&state.db, &state.play, version_id)
}

/// 删版本主流程（纯 `Db` + `PlayMonitor` 入参，便于单测覆盖缓存联动与拦截）。
fn delete_version_impl(db: &Db, play: &PlayMonitor, version_id: i64) -> AppResult<()> {
    // v0.7.0：运行中 / 有在途任务时直接拦截，避免删掉正在写盘的版本
    let blocked: &str = "当前游戏正在运行或存在搬运/回写任务，请先停止后再删除";
    if play.busy(version_id) {
        return Err(AppError::InvalidInput(blocked.into()));
    }
    let active: i64 = db.with(|conn| {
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
    db.with_mut(|conn| {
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
    cleanup_cached_dirs(db, &cached_dirs)?;
    Ok(())
}

#[tauri::command]
pub fn delete_game(state: State<'_, AppState>, game_id: i64) -> AppResult<()> {
    delete_game_impl(&state.db, &state.play, game_id)
}

/// 删档案主流程（纯 `Db` + `PlayMonitor` 入参，便于单测覆盖缓存联动与拦截）。
fn delete_game_impl(db: &Db, play: &PlayMonitor, game_id: i64) -> AppResult<()> {
    // v0.7.0：档案下任一版本运行中 / 有在途任务时直接拦截
    let blocked: &str = "当前游戏正在运行或存在搬运/回写任务，请先停止后再删除";
    let version_ids = db.with(|conn| game_version_ids(conn, game_id))?;
    if version_ids.iter().any(|vid| play.busy(*vid)) {
        return Err(AppError::InvalidInput(blocked.into()));
    }
    let active: i64 = db.with(|conn| {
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
    let meta_target: Option<(i64, Option<String>)> = db.with_mut(|conn| {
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
    cleanup_cached_dirs(db, &cached_dirs)?;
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
    crate::logger::info(
        "scan",
        &format!("开始扫描 repo_id={repository_id} job_id={job_id} start_index={start_index} root={root}"),
    );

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
pub fn start_scan_all(app: AppHandle, state: State<'_, AppState>) -> AppResult<usize> {
    let db = state.db.clone();
    let slot = state.scan.clone();
    let repos: Vec<(i64, String)> = db.with(|conn| {
        let mut stmt = conn.prepare("SELECT id, name FROM repositories ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    if repos.is_empty() {
        return Err(AppError::InvalidInput("还没有配置仓库路径".into()));
    }

    {
        let mut guard = slot.lock().map_err(|e| AppError::Internal(e.to_string()))?;
        if guard.active.is_some() || guard.batch_running {
            return Err(AppError::ScanBusy);
        }
        guard.batch_running = true;
        guard.batch_cancelled = false;
    }

    let total = repos.len();
    crate::logger::info("scan", &format!("开始串行扫描全部 {total} 个仓库"));

    let app2 = app.clone();
    let db2 = db.clone();
    let slot2 = slot.clone();
    std::thread::spawn(move || {
        struct BatchGuard(Arc<Mutex<ScanSlot>>);
        impl Drop for BatchGuard {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.lock() {
                    g.batch_running = false;
                    g.batch_cancelled = false;
                }
            }
        }
        let _batch_guard = BatchGuard(slot2.clone());

        for (repo_id, repo_name) in repos {
            let cancelled = slot2
                .lock()
                .map(|g| g.batch_cancelled)
                .unwrap_or(true);
            if cancelled {
                break;
            }

            let root = match resolve_repository(&db2, repo_id) {
                Ok(r) => r,
                Err(e) => {
                    crate::logger::warn(
                        "scan",
                        &format!("串行扫描跳过不可达仓库 repo_id={repo_id} ({repo_name})：{e}"),
                    );
                    let _ = app2.emit(
                        "scan://failed",
                        serde_json::json!({
                            "job_id": 0,
                            "message": format!("已跳过不可达仓库「{repo_name}」：{e}")
                        }),
                    );
                    continue;
                }
            };

            let start_index: u32 = db2
                .with(|conn| {
                    let v: Option<i64> = conn
                        .query_row(
                            "SELECT next_index FROM scan_checkpoints WHERE repository_id=?1",
                            params![repo_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    Ok(v.unwrap_or(0).max(0) as u32)
                })
                .unwrap_or(0);

            let (job_id, control, last) = match begin_batch_item_job(&slot2, repo_id) {
                Ok(v) => v,
                Err(_) => break,
            };
            if let Err(e) = insert_job_row(&db2, repo_id) {
                crate::logger::warn("scan", &format!("insert_job_row 失败：{e}"));
                release_job(&slot2, job_id);
                continue;
            }

            crate::logger::info(
                "scan",
                &format!("串行扫描仓库 repo_id={repo_id} ({repo_name}) job_id={job_id} start_index={start_index}"),
            );
            run_full_scan(
                app2.clone(),
                db2.clone(),
                slot2.clone(),
                repo_id,
                job_id,
                control.clone(),
                last,
                start_index,
                root,
            );

            if control.signal() == scanner::ControlSignal::Cancelled {
                break;
            }
        }
    });

    Ok(total)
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
    crate::logger::info(
        "scan",
        &format!("单档案重扫 repo_id={repository_id} game_id={game_id} job_id={job_id}"),
    );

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
    let mut guard = state.scan.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    if guard.batch_running {
        guard.batch_cancelled = true;
    }
    if let Some(active) = guard.active.as_ref() {
        active.control.cancel();
        let repo_id = active.repository_id;
        drop(guard);
        // 清除断点（D10：取消 = 从头再来）
        state.db.with(|conn| {
            conn.execute(
                "DELETE FROM scan_checkpoints WHERE repository_id=?1",
                params![repo_id],
            )?;
            Ok(())
        })?;
        return Ok(());
    }
    if guard.batch_running {
        return Ok(());
    }
    Err(AppError::NoActiveScan)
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
    if guard.active.is_some() || guard.batch_running {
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

fn begin_batch_item_job(
    slot: &Arc<Mutex<ScanSlot>>,
    repository_id: i64,
) -> AppResult<(u64, ScanControl, Arc<Mutex<Option<ScanProgress>>>)> {
    let mut guard = slot.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    if guard.active.is_some() || !guard.batch_running || guard.batch_cancelled {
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
        // 索引 29：用户评分（0.0 ~ 5.0）
        user_rating: r.get(29)?,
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
                play_count, play_duration_secs, languages_json,
                launch_mode, launcher_ids_json, steam_appid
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
                // v0.7.0 v2：版本级启动配置（索引 15 / 16 / 17；旧库由 v15 迁移补列）
                launch_mode: r.get(15)?,
                launcher_ids: parse_json_string_list(r.get(16)?),
                steam_appid: r.get(17)?,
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
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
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
        .map(|g| g.active.is_some() || g.batch_running)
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

// ---------------------------------------------------------------------------
// v0.9.0：缓存不足智能淘汰推荐
// ---------------------------------------------------------------------------

/// 缓存池剩余可用：与 `cache::pool_capacity_reason` 拦截口径一致，
/// 取 `quota - used` 与扣除 10% 安全线后的卷可用空间的较小值（可为负）。
fn eviction_available_bytes(usage: &CacheUsage) -> i64 {
    (usage.quota_bytes - usage.used_bytes).min(usage.available_bytes)
}

fn build_eviction_plan_impl(
    db: &Db,
    play: &PlayMonitor,
    target_game_name: &str,
    target_version_label: &str,
    need_bytes: i64,
) -> AppResult<EvictionPlanResult> {
    let cfg = cache::load_config(db)?;
    if cfg.root.is_none() {
        return Err(AppError::CacheNotConfigured);
    }
    let usage = cache::usage_with(db, &cfg)?;
    let avail = eviction_available_bytes(&usage);
    let active: HashSet<i64> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT version_id FROM transfer_tasks
             WHERE version_id IS NOT NULL
               AND status IN ('queued','running','paused','waiting_confirm')",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })?;
    let busy = |vid: i64| -> Option<String> {
        if play.busy(vid) {
            Some("运行中".to_string())
        } else if active.contains(&vid) {
            Some("有活跃搬运任务".to_string())
        } else {
            None
        }
    };
    let now_ts = recommend::now_ts();
    db.with(|conn| {
        recommend::build_eviction_plan(
            conn,
            &recommend::EvictionPlanInput {
                target_game_name,
                target_version_label,
                need_bytes,
                avail_bytes: avail,
                cache_cap_bytes: cfg.quota_bytes,
                disk_free_bytes: usage.disk_free_bytes,
                now_ts,
                busy_reason: &busy,
            },
        )
    })
}

/// 「搬运到缓存池」配额不足时调用：按目标版本实际体积算缺口并返回淘汰计划
#[tauri::command]
pub async fn get_eviction_plan(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<EvictionPlanResult> {
    let db = state.db.clone();
    let play = state.play.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let meta = cache::load_version_meta(&db, version_id)?;
        if meta.storage_type == "ssd" {
            return Err(AppError::InvalidInput(
                "SSD 仓库直接原地启动，无需缓存池操作".into(),
            ));
        }
        let src = anchor::resolve_version_root(&db, version_id)?;
        let need_bytes = cache::sum_tree(&src)?.0;
        build_eviction_plan_impl(&db, &play, &meta.game_name, &meta.version_label, need_bytes)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 「SSD 入库并移入缓存池」复用：按给定的目标名 / 版本 / 缺口字节直接出计划
#[tauri::command]
pub fn get_eviction_plan_for_bytes(
    state: State<'_, AppState>,
    target_game_name: String,
    target_version_label: String,
    need_bytes: i64,
) -> AppResult<EvictionPlanResult> {
    if need_bytes < 0 {
        return Err(AppError::InvalidInput("need_bytes 不能为负数".into()));
    }
    build_eviction_plan_impl(
        &state.db,
        &state.play,
        &target_game_name,
        &target_version_label,
        need_bytes,
    )
}

/// 上报淘汰 Pairwise 反馈（仅用户确认移出时调用）；返回更新后的 `eviction` 权重
#[tauri::command]
pub fn submit_eviction_feedback(
    state: State<'_, AppState>,
    payload: EvictionFeedbackPayload,
) -> AppResult<Vec<f64>> {
    let now_ts = recommend::now_ts();
    let weights = state
        .db
        .with(|conn| recommend::submit_eviction_feedback(conn, &payload, now_ts))?;
    Ok(weights.to_vec())
}

// ---------------------------------------------------------------------------
// v0.9.0 Phase 3：智能抽卡推荐
// ---------------------------------------------------------------------------

/// 抽卡推荐（即时 / 沉浸 + 贝叶斯先验 + UCB + MMR + 7 天冷却 + 6 维筛选）
#[tauri::command]
pub fn draw_recommendations(
    state: State<'_, AppState>,
    req: DrawRecommendRequest,
) -> AppResult<DrawRecommendResult> {
    let now_ts = recommend::now_ts();
    state
        .db
        .with(|conn| recommend::draw_recommendations(conn, &req, now_ts, recommend::DrawOptions::default()))
}

/// 候选池计数：只做过滤与冷却统计，不写 shown 曝光
#[tauri::command]
pub fn count_recommend_pool(
    state: State<'_, AppState>,
    filter: RecommendFilter,
) -> AppResult<RecommendPoolCount> {
    let now_ts = recommend::now_ts();
    state
        .db
        .with(|conn| recommend::count_recommend_pool(conn, &filter, now_ts))
}

/// 记录推荐反馈（shown / clicked / launched / dismissed）；仅 dismissed 写 7 天冷却
#[tauri::command]
pub fn record_recommend_feedback(
    state: State<'_, AppState>,
    game_id: i64,
    mode: String,
    action: String,
) -> AppResult<()> {
    let now_ts = recommend::now_ts();
    state
        .db
        .with(|conn| recommend::record_recommend_feedback(conn, game_id, &mode, &action, now_ts))
}

/// 清空全部推荐冷却，返回被清除的记录数
#[tauri::command]
pub fn clear_recommend_cooldown(state: State<'_, AppState>) -> AppResult<usize> {
    state
        .db
        .with(|conn| recommend::clear_recommend_cooldown(conn))
}

/// 版本所属仓库的存储类型（`hdd` / `ssd`）
fn version_storage_type(db: &Db, version_id: i64) -> AppResult<String> {
    db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT r.storage_type FROM game_versions v
                 JOIN games g ON g.id = v.game_id
                 JOIN repositories r ON r.id = g.repository_id
                 WHERE v.id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?)
    })?
    .ok_or(AppError::VersionNotFound(version_id))
}

/// SSD 仓库原地直玩：搬运 / 回写 / 移出缓存 / 预检一律拒绝（v0.7.0）。
fn ensure_cache_ops_allowed(db: &Db, version_id: i64) -> AppResult<()> {
    if version_storage_type(db, version_id)? == "ssd" {
        return Err(AppError::InvalidInput(
            "SSD 仓库直接原地启动，无需缓存池操作".into(),
        ));
    }
    Ok(())
}

/// 点搬运前的即时判（纯读，不预留）。v2.1：源路径由锚点定位。
#[tauri::command]
pub async fn preflight_transfer(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<TransferPreflight> {
    ensure_cache_ops_allowed(&state.db, version_id)?;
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
    ensure_cache_ops_allowed(&state.db, version_id)?;
    let engine = state.transfer.clone();
    let res = tauri::async_runtime::spawn_blocking(move || transfer::start_transfer(&engine, version_id))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    match &res {
        Ok(task_id) => crate::logger::info("transfer", &format!("发起搬运 version_id={version_id} task_id={task_id}")),
        Err(e) => crate::logger::warn("transfer", &format!("发起搬运失败 version_id={version_id}: {e}")),
    }
    res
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

// ---------------------------------------------------------------------------
// v0.8.0：SSD → HDD 入库（archive）命令
// ---------------------------------------------------------------------------

/// 入库前置预检（纯读，不预留）：供 Phase 4 弹窗在选择目标仓库 / 版本时调用
#[tauri::command]
pub async fn preflight_archive_game(
    state: State<'_, AppState>,
    game_id: i64,
    target_repo_id: i64,
    keep_version_id: Option<i64>,
) -> AppResult<ArchivePreflightResult> {
    let db = state.db.clone();
    let play = state.play.clone();
    tauri::async_runtime::spawn_blocking(move || {
        preflight_archive_game_impl(&db, &play, game_id, target_repo_id, keep_version_id)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 发起整游戏入库（再次预检 → 写 archive 任务 → 通知调度器）
#[tauri::command]
pub async fn start_archive_game(
    state: State<'_, AppState>,
    game_id: i64,
    target_repo_id: i64,
    cleanup_mode: String,
    keep_version_id: Option<i64>,
) -> AppResult<i64> {
    let engine = state.transfer.clone();
    let play = state.play.clone();
    let mode_log = cleanup_mode.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        transfer::start_archive_game(
            &engine,
            &play,
            game_id,
            target_repo_id,
            &cleanup_mode,
            keep_version_id,
        )
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?;
    match &res {
        Ok(task_id) => crate::logger::info(
            "archive",
            &format!("发起入库 game_id={game_id} target_repo_id={target_repo_id} mode={mode_log} task_id={task_id}"),
        ),
        Err(e) => crate::logger::warn(
            "archive",
            &format!("发起入库失败 game_id={game_id} target_repo_id={target_repo_id}: {e}"),
        ),
    }
    res
}

/// 入库任务重试（校验失败仅重传失败文件；其余失败阶段从原阶段继续）
#[tauri::command]
pub fn retry_archive_failed_files(state: State<'_, AppState>, task_id: i64) -> AppResult<i64> {
    transfer::retry_archive_failed_files(&state.transfer, task_id)
}

/// 从缓存池移除（只删池内副本）
///
/// v2.1 起「移出缓存」走 `start_writeback`（先检测变更组再确认）；
/// 本命令保留给无变更组需求的强制清理，前端不再默认调用。
#[tauri::command]
pub fn remove_cache(app: AppHandle, state: State<'_, AppState>, version_id: i64) -> AppResult<()> {
    ensure_cache_ops_allowed(&state.db, version_id)?;
    cache::remove_cache(&state.db, version_id)?;
    let _ = app.emit("transfer://state", Option::<TransferTaskView>::None);
    Ok(())
}

// ---------------------------------------------------------------------------
// v2.1：变更组 / 回写 / 用户路径
// ---------------------------------------------------------------------------

/// 启动回写流程：建 writeback 任务 → 调度器执行检测 → 停在 `waiting_confirm`（keep_cache=true 时 0 变更直接完成）
#[tauri::command]
pub fn start_writeback(
    state: State<'_, AppState>,
    version_id: i64,
    keep_cache: Option<bool>,
    allow_missing_cache: Option<bool>,
) -> AppResult<i64> {
    let keep_cache = keep_cache.unwrap_or(false);
    let allow_missing_cache = allow_missing_cache.unwrap_or(false);
    // v0.7.0：SSD 仓库没有缓存副本，移出缓存 / 回写均不适用
    ensure_cache_ops_allowed(&state.db, version_id)?;
    // v0.5.0：游玩中（starting / playing）不允移出缓存或同步存档，避免边玩边删缓存或拷到写一半的存档
    state.play.ensure_cache_removable(version_id)?;
    let mode_label = if keep_cache { "同步存档" } else { "移出回写" };
    let res = transfer::start_writeback(&state.transfer, version_id, keep_cache, allow_missing_cache);
    match &res {
        Ok(task_id) => crate::logger::info("writeback", &format!("开始{mode_label}检测 version_id={version_id} task_id={task_id}")),
        Err(e) => crate::logger::warn("writeback", &format!("开始{mode_label}检测失败 version_id={version_id}: {e}")),
    }
    res
}

/// 读取已落盘的检测候选（不重扫；`waiting_confirm` 时前端用它渲染勾选树）
#[tauri::command]
pub fn get_writeback_plan(
    state: State<'_, AppState>,
    task_id: i64,
) -> AppResult<WritebackCandidates> {
    alter::plan_view(&state.db, task_id)
}

/// v0.9.0：移出缓存前预检是否存在需要回写的存档变更（封装 `alter::detect`，纯读不落任务）
#[tauri::command]
pub fn detect_cache_changes(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<WritebackCandidates> {
    alter::detect(&state.db, version_id)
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
    crate::logger::info("writeback", &format!("确认回写 task_id={task_id} items={}", selection.len()));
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
    if cleaned.is_some() {
        let _ = crate::save_watch::clear_version_detected(db, version_id);
    }

    // v2.1：路径变化后，该版本若停在「待确认 / 已中止」的回写任务，重新入队做一次检测，
    // 让刚配好的用户目录按「全量新增」重新出现在候选里（方案：未配置→配置必定全失配）
    let requeued = db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks
             SET status='queued',
                 stage = CASE WHEN EXISTS (
                     SELECT 1 FROM writeback_packages wp
                     WHERE wp.task_id = transfer_tasks.id AND wp.manifest LIKE '%\"bg_missing\":true%'
                 ) THEN 'detect_missing' ELSE 'detect' END,
                 updated_at=?1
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

/// v22：读取版本最近游玩期间捕获到的疑似用户存档目录（按当前黑名单与磁盘存在性过滤）
#[tauri::command]
pub fn get_version_detected_user_paths(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<VersionDetectedUserPaths> {
    crate::save_watch::load_version_detected(&state.db, version_id)
}

/// v22：触发版本用户路径自动探测（当前仅汇总游玩期监听候选，预留引擎指纹插件聚合）
#[tauri::command]
pub fn probe_version_user_paths(
    state: State<'_, AppState>,
    version_id: i64,
) -> AppResult<UserPathProbeResult> {
    crate::save_watch::probe_version_user_paths(&state.db, version_id)
}

/// v22：从指定版本的待选记录中忽略单个候选路径
#[tauri::command]
pub fn dismiss_detected_user_path(
    state: State<'_, AppState>,
    version_id: i64,
    full_path: String,
) -> AppResult<()> {
    crate::save_watch::dismiss_candidate(&state.db, version_id, &full_path)
}

/// v22：读取游玩期用户目录监听的顶层目录忽略名单
#[tauri::command]
pub fn get_save_watch_blacklist(
    state: State<'_, AppState>,
) -> AppResult<Vec<crate::models::SaveWatchBlacklistEntry>> {
    crate::save_watch::load_blacklist_entries(&state.db)
}

/// 新增游玩期用户目录监听的顶层目录忽略规则（归为 user）
#[tauri::command]
pub fn add_save_watch_blacklist_pattern(
    state: State<'_, AppState>,
    pattern: String,
) -> AppResult<Vec<crate::models::SaveWatchBlacklistEntry>> {
    crate::save_watch::add_blacklist_pattern(&state.db, &pattern)
}

/// 移除游玩期用户目录监听的顶层目录忽略规则
#[tauri::command]
pub fn remove_save_watch_blacklist_pattern(
    state: State<'_, AppState>,
    pattern: String,
) -> AppResult<Vec<crate::models::SaveWatchBlacklistEntry>> {
    crate::save_watch::remove_blacklist_pattern(&state.db, &pattern)
}

/// v22：恢复游玩期用户目录监听默认忽略名单
#[tauri::command]
pub fn reset_save_watch_blacklist(
    state: State<'_, AppState>,
) -> AppResult<Vec<crate::models::SaveWatchBlacklistEntry>> {
    crate::save_watch::reset_blacklist_entries(&state.db)
}

/// v22：将指定顶层目录加入黑名单，并可选从指定版本的待选记录中移除
#[tauri::command]
pub fn ignore_save_watch_top_dir(
    state: State<'_, AppState>,
    top_dir: String,
    version_id: Option<i64>,
) -> AppResult<Vec<crate::models::SaveWatchBlacklistEntry>> {
    let trimmed = top_dir.trim();
    let updated = crate::save_watch::ensure_blacklist_pattern_user(&state.db, trimmed)?;
    if let (Some(vid), false) = (version_id, trimmed.is_empty()) {
        let _ = crate::save_watch::remove_top_dir_from_version(&state.db, vid, trimmed);
    }
    Ok(updated)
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
// 启动（v2 / v0.7.0）
// ---------------------------------------------------------------------------

/// 启动解析所需的版本 + 仓库元信息（v0.7.0：按仓库 `storage_type` 分流 HDD / SSD；
/// v0.7.0 v2：追加版本级启动配置 `launch_mode` / `launcher_ids` / `steam_appid`）
#[derive(Debug, Clone)]
pub(crate) struct LaunchMeta {
    pub game_id: i64,
    pub game_type: String,
    pub version_status: String,
    pub version_rel: String,
    pub repository_id: i64,
    /// `hdd`（缓存池搬运后启动）或 `ssd`（仓库内原地直玩）
    pub storage_type: String,
    pub is_offline: bool,
    /// `direct`（原生直启）/ `steam`（内置 Steam）/ `plugins`（插件启动器链）
    pub launch_mode: String,
    pub launcher_ids: Vec<String>,
    pub steam_appid: Option<String>,
}

/// 启动目标：版本层根（游玩进程判活前缀）与启动项绝对路径
#[derive(Debug, Clone)]
pub(crate) struct LaunchTarget {
    pub version_root: PathBuf,
    pub exe_abs: PathBuf,
}

/// v0.7.0 v2：Steam 协议启动的 `starting` 超时（Steam 客户端冷启动 + 反作弊初始化较慢）
const STEAM_START_TIMEOUT_SECS: i64 = 120;

fn load_launch_meta(conn: &Connection, version_id: i64) -> AppResult<LaunchMeta> {
    conn.query_row(
        "SELECT v.game_id, v.game_type, v.status, v.relative_path, g.repository_id,
                r.storage_type, r.is_offline, v.launch_mode, v.launcher_ids_json, v.steam_appid
         FROM game_versions v
         JOIN games g ON g.id = v.game_id
         JOIN repositories r ON r.id = g.repository_id
         WHERE v.id=?1",
        params![version_id],
        |r| {
            Ok(LaunchMeta {
                game_id: r.get(0)?,
                game_type: r.get(1)?,
                version_status: r.get(2)?,
                version_rel: r.get(3)?,
                repository_id: r.get(4)?,
                storage_type: r.get(5)?,
                is_offline: r.get::<_, i64>(6)? != 0,
                // v0.7.0 v2：版本级启动配置（旧库由 v15 迁移补 launch_mode='direct'）
                launch_mode: r.get(7)?,
                launcher_ids: parse_json_string_list(r.get(8)?),
                steam_appid: r.get(9)?,
            })
        },
    )
    .optional()?
    .ok_or(AppError::VersionNotFound(version_id))
}

/// v0.7.0 v2：解析版本层根目录（不含启动项），供 Steam 启动与插件启动链复用。
///
/// - `ssd`：仓库内原地版本目录（离线 / 版本缺失先拦截，**不**读缓存池配置）；
/// - `hdd`：缓存池内 `cache_entries(status='ok')` 落点（支持锚点自愈；彻底丢失按 1C 策略处理）。
pub(crate) fn resolve_version_root(
    db: &Db,
    version_id: i64,
    meta: &LaunchMeta,
    app: Option<&AppHandle>,
) -> AppResult<PathBuf> {
    if meta.storage_type == "ssd" {
        if meta.version_status != "ok" {
            return Err(AppError::LaunchFailed("版本目录已缺失".into()));
        }
        let repo_root = if meta.is_offline {
            None
        } else {
            match resolve_repository(db, meta.repository_id) {
                Ok(root) => Some(PathBuf::from(root)),
                Err(AppError::RepositoryUnreachable) => None,
                Err(err) => return Err(err),
            }
        };
        let root = repo_root.ok_or_else(|| AppError::LaunchFailed("仓库未连接".into()))?;
        return Ok(join_rel(&root, &meta.version_rel));
    }
    match cache::resolve_cache_version_root(db, version_id)? {
        cache::CacheDirResolution::NotCached => {
            Err(AppError::LaunchFailed("该版本尚未缓存，请先搬运".into()))
        }
        cache::CacheDirResolution::Found { root, .. } => Ok(root),
        cache::CacheDirResolution::Missing { .. } => {
            Err(handle_hdd_cache_dir_missing(app, db, version_id))
        }
    }
}

/// 1C 策略：点「启动」发现缓存目录彻底丢失（锚点也找不到）时：
/// - 未配置用户路径：直接重置为未缓存（删除 `cache_entries`），返回 `(true, err)`；
/// - 已配置用户路径：不自动重置，引导点「移出」回写或清除，返回 `(false, err)`。
pub(crate) fn handle_hdd_cache_dir_missing_db(db: &Db, version_id: i64) -> (bool, AppError) {
    let user_path = alter::load_user_path(db, version_id).ok().flatten();
    if user_path.is_none() {
        let _ = db.with(|conn| {
            conn.execute(
                "DELETE FROM cache_entries WHERE version_id=?1",
                params![version_id],
            )?;
            Ok(())
        });
        (
            true,
            AppError::LaunchFailed(
                "缓存池内目录已丢失，已重置为未缓存状态，请重新搬运".into(),
            ),
        )
    } else {
        (
            false,
            AppError::LaunchFailed(
                "缓存池内目录已丢失，该版本已配置用户目录，请点击「移出」以回写存档或重置状态"
                    .into(),
            ),
        )
    }
}

fn handle_hdd_cache_dir_missing(
    app: Option<&AppHandle>,
    db: &Db,
    version_id: i64,
) -> AppError {
    let (reset, err) = handle_hdd_cache_dir_missing_db(db, version_id);
    if reset {
        if let Some(a) = app {
            let _ = a.emit("transfer://state", Option::<TransferTaskView>::None);
        }
    }
    err
}

/// v0.7.0 v2：Steam AppID 解析（纯函数）：版本覆写 > 元数据 `workno` > 缺失报错。
///
/// 口径复用 `metadata::is_steam_appid`（4~7 位纯数字或 `store.steampowered.com/app/<id>` 链接），
/// 与在线元数据抓取时的 AppID 识别保持一致；版本覆写填写非法时直接拦截，**不**静默回退元数据。
pub(crate) fn pick_steam_appid(
    version_appid: Option<&str>,
    metadata_workno: Option<&str>,
) -> AppResult<String> {
    if let Some(raw) = version_appid.map(str::trim).filter(|v| !v.is_empty()) {
        return metadata::is_steam_appid(raw).ok_or_else(|| {
            AppError::InvalidInput(format!(
                "Steam AppID 必须为纯数字或 Steam 商店链接：{raw}"
            ))
        });
    }
    if let Some(appid) = metadata_workno.and_then(metadata::is_steam_appid) {
        return Ok(appid);
    }
    Err(AppError::LaunchFailed(
        "未配置 Steam AppID，请先在插件配置中填写或抓取 Steam 元数据".into(),
    ))
}

/// 读库取元数据 `workno`（`source = 'steam'`）后按优先级解析 AppID。
fn resolve_steam_appid(db: &Db, meta: &LaunchMeta) -> AppResult<String> {
    let workno: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT workno FROM game_metadata WHERE game_id=?1 AND source='steam'",
                params![meta.game_id],
                |r| r.get(0),
            )
            .optional()?)
    })?;
    pick_steam_appid(meta.steam_appid.as_deref(), workno.as_deref())
}

/// 启动前置拦截：压缩包形态一律「未就绪」（HDD / SSD 同口径）
fn ensure_launchable_meta(meta: &LaunchMeta) -> AppResult<()> {
    if meta.game_type == "archive" {
        return Err(AppError::ArchiveUnsupported);
    }
    Ok(())
}

/// 启动项相对路径 → 版本层根下的绝对路径（`exe_rel` 已含版本相对路径前缀时先剥掉）
fn exe_abs_of(version_root: &Path, version_rel: &str, exe_rel: &str) -> PathBuf {
    let prefix = format!("{}/", version_rel.trim_end_matches('/'));
    let suffix = exe_rel.strip_prefix(&prefix).unwrap_or(exe_rel);
    version_root.join(suffix.replace('/', "\\"))
}

/// HDD 分支：按缓存池内 `cache_entries(status='ok')` 的落点拼启动项路径。
///
/// 行为与 v0.7.0 之前完全一致（未缓存时报「请先搬运」）。
pub(crate) fn resolve_hdd_launch_target(
    conn: &Connection,
    version_id: i64,
    exe_rel: &str,
    pool: &Path,
) -> AppResult<LaunchTarget> {
    let meta = load_launch_meta(conn, version_id)?;
    ensure_launchable_meta(&meta)?;
    let dest_rel: Option<String> = conn
        .query_row(
            "SELECT dest_rel FROM cache_entries WHERE version_id=?1 AND status='ok'",
            params![version_id],
            |r| r.get(0),
        )
        .optional()?;
    let dest_rel =
        dest_rel.ok_or_else(|| AppError::LaunchFailed("该版本尚未缓存，请先搬运".into()))?;
    let version_root = cache::join_rel(pool, &dest_rel);
    let exe_abs = exe_abs_of(&version_root, &meta.version_rel, exe_rel);
    Ok(LaunchTarget {
        version_root,
        exe_abs,
    })
}

/// SSD 分支：直接在仓库内原地解析启动项路径。
///
/// **严禁**在本分支查询 `cache_entries` 或调用 `cache::pool_root()`——纯 SSD 用户可以完全不配缓存池。
/// `repo_root = None` 表示仓库离线 / 不可达。
pub(crate) fn resolve_ssd_launch_target(
    conn: &Connection,
    version_id: i64,
    exe_rel: &str,
    repo_root: Option<&Path>,
) -> AppResult<LaunchTarget> {
    let meta = load_launch_meta(conn, version_id)?;
    ensure_launchable_meta(&meta)?;
    let root = repo_root.ok_or_else(|| AppError::LaunchFailed("仓库未连接".into()))?;
    if meta.version_status != "ok" {
        return Err(AppError::LaunchFailed("版本目录已缺失".into()));
    }
    let version_root = join_rel(root, &meta.version_rel);
    let exe_abs = exe_abs_of(&version_root, &meta.version_rel, exe_rel);
    Ok(LaunchTarget {
        version_root,
        exe_abs,
    })
}

/// 当前版本的选中启动项（相对仓库根；`None` = 未选定 / 已失效）
fn selected_executable_opt(db: &Db, version_id: i64) -> AppResult<Option<String>> {
    db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT relative_path FROM game_version_executables
                 WHERE version_id=?1 AND is_selected=1 AND invalid=0",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?)
    })
}

/// 当前版本的选中启动项（相对仓库根），未选定即报错
fn selected_executable(db: &Db, version_id: i64) -> AppResult<String> {
    selected_executable_opt(db, version_id)?.ok_or(AppError::LaunchNoExecutable)
}

/// 按扩展名分派启动方式：`.exe` 直接执行；`.bat` / `.cmd` 走 `cmd /C`；其余交给系统默认程序。
fn spawn_launch_item(exe_abs: &Path, abs_str: &str) -> AppResult<()> {
    let ext = exe_abs
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let dir = exe_abs
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    // 0.3.0：按扩展名分派启动方式
    // - .exe            直接执行（工作目录 = 启动项所在目录）
    // - .bat / .cmd     走 cmd /C，照常弹控制台窗口（不隐藏）
    // - 其余（.lnk/.html/.jar/.swf…）交给系统默认程序，等同双击
    let spawned = match ext.as_str() {
        "exe" => std::process::Command::new(exe_abs)
            .current_dir(&dir)
            .spawn(),
        "bat" | "cmd" => std::process::Command::new("cmd")
            .arg("/C")
            .arg(abs_str)
            .current_dir(&dir)
            .spawn(),
        _ => std::process::Command::new("explorer").arg(abs_str).spawn(),
    };
    spawned.map_err(|e| AppError::LaunchFailed(e.to_string()))?;
    Ok(())
}

/// 启动当前版本的启动项。启动项可以是 `.exe` / `.bat` / `.cmd`（扫描或手动指定），
/// 也可以是手动指定的非常规文件（由系统默认程序打开）。见 `spawn_launch_item` 的分派。
///
/// v0.7.0：按所属仓库 `storage_type` 分流——
/// - `hdd`：从缓存池 `cache_entries(status='ok')` 落点启动（先搬运后游玩）；
/// - `ssd`：直接在仓库内原地启动，全程不读缓存池配置。
///
/// v0.7.0 v2：按版本 `launch_mode` 分派——
/// - `direct`：沿用 HDD / SSD 分流直接拉起启动项（与旧版行为完全一致）；
/// - `steam`：`explorer steam://rungameid/<AppID>`（AppID：版本覆写 > 元数据 `workno`）；
/// - `plugins`：`plugins::resolve_launcher_chain` 求值后按 `env → hook → exe` 串联拉起，
///   监控口径（是否计时 / `starting` 超时）由启动链声明决定。
#[tauri::command]
pub fn launch_game(app: AppHandle, state: State<'_, AppState>, game_id: i64) -> AppResult<()> {
    let res = launch_game_impl(&app, &state, game_id);
    if let Err(e) = &res {
        crate::logger::warn("launch", &format!("启动失败 game_id={game_id}: {e}"));
    }
    res
}

fn launch_game_impl(app: &AppHandle, state: &State<'_, AppState>, game_id: i64) -> AppResult<()> {
    let db = &state.db;
    let version_id = launch_guard(db, &state.play, game_id)?;

    // v0.7.0 v2：先解析版本元信息与启动配置；压缩包形态一律拦截（各分支同口径）
    let meta = db.with(|conn| load_launch_meta(conn, version_id))?;
    ensure_launchable_meta(&meta)?;

    // ---- 内置 Steam 启动 ----
    if meta.launch_mode == "steam" {
        let appid = resolve_steam_appid(db, &meta)?;
        let version_root = resolve_version_root(db, version_id, &meta, Some(app))?;
        std::process::Command::new("explorer")
            .arg(format!("steam://rungameid/{appid}"))
            .spawn()
            .map_err(|e| AppError::LaunchFailed(format!("拉起 Steam 客户端失败：{e}")))?;
        crate::logger::info(
            "launch",
            &format!("启动游戏 game_id={game_id} version_id={version_id} mode=steam appid={appid}"),
        );
        // Steam 客户端冷启动 / 反作弊初始化较慢，统一放宽 `starting` 超时到 120s
        state
            .play
            .start_with_timeout(version_id, &version_root, STEAM_START_TIMEOUT_SECS);
        return Ok(());
    }

    // ---- 插件启动器链（env → hook → exe） ----
    if meta.launch_mode == "plugins" {
        let version_root = resolve_version_root(db, version_id, &meta, Some(app))?;
        // 启动项可为空（如「仅打开 MTool 主页」）：是否强制要求由启动链的 require_game_exe 决定
        let exe_rel = selected_executable_opt(db, version_id)?;
        let exe_abs = exe_rel
            .as_deref()
            .map(|rel| exe_abs_of(&version_root, &meta.version_rel, rel));
        let cmd = plugins::resolve_launcher_chain(
            db,
            &meta.launcher_ids,
            exe_abs.as_deref(),
            &version_root,
        )?;
        // 直接创建进程（绝不拼 `cmd /C` 命令行字符串）
        std::process::Command::new(&cmd.program)
            .args(&cmd.args)
            .current_dir(&cmd.cwd)
            .spawn()
            .map_err(|e| {
                AppError::LaunchFailed(format!("启动失败（{}）：{e}", cmd.program.display()))
            })?;
        crate::logger::info(
            "launch",
            &format!(
                "启动游戏 game_id={game_id} version_id={version_id} mode=plugins launchers={}",
                meta.launcher_ids.join(",")
            ),
        );
        if cmd.monitor_mode != "none" {
            state
                .play
                .start_with_timeout(version_id, &version_root, cmd.start_timeout_secs);
        }
        return Ok(());
    }

    // ---- 原生直启（direct，以及老库缺省值） ----
    let exe_rel = selected_executable(db, version_id)?;
    let is_ssd = meta.storage_type == "ssd";
    let target = if is_ssd {
        // 只读内存态 is_offline；离线时不再探测，直接报「仓库未连接」
        let repo_root = if meta.is_offline {
            None
        } else {
            match resolve_repository(db, meta.repository_id) {
                Ok(root) => Some(PathBuf::from(root)),
                Err(AppError::RepositoryUnreachable) => None,
                Err(err) => return Err(err),
            }
        };
        db.with(|conn| resolve_ssd_launch_target(conn, version_id, &exe_rel, repo_root.as_deref()))?
    } else {
        match cache::resolve_cache_version_root(db, version_id)? {
            cache::CacheDirResolution::NotCached => {
                return Err(AppError::LaunchFailed("该版本尚未缓存，请先搬运".into()));
            }
            cache::CacheDirResolution::Missing { .. } => {
                return Err(handle_hdd_cache_dir_missing(Some(app), db, version_id));
            }
            cache::CacheDirResolution::Found { .. } => {}
        }
        let pool = cache::pool_root(db)?;
        db.with(|conn| resolve_hdd_launch_target(conn, version_id, &exe_rel, &pool))?
    };

    let abs_str = target.exe_abs.to_string_lossy().to_string();
    if abs_str.chars().count() > 260 {
        return Err(AppError::LaunchFailed(
            "启动项路径超过系统 260 字符限制，游戏可能无法启动".into(),
        ));
    }
    if !target.exe_abs.exists() {
        return Err(AppError::LaunchFailed(if is_ssd {
            "启动项文件不存在，请检查仓库内文件是否完整".into()
        } else {
            "启动项文件不存在，缓存可能已被清理".into()
        }));
    }

    spawn_launch_item(&target.exe_abs, &abs_str)?;
    crate::logger::info(
        "launch",
        &format!(
            "启动游戏 game_id={game_id} version_id={version_id} mode=direct storage={}",
            meta.storage_type
        ),
    );
    // 拉起成功 → 注册游玩会话（starting 态，前端按钮立刻变「启动中...」）
    // SSD 用仓库内版本层根，HDD 用缓存池版本层根：两者都是进程判活的前缀基准
    state.play.start(version_id, &target.version_root);
    Ok(())
}

/// 该游戏是否存在活跃的整游戏入库（archive）任务（排队 / 运行 / 暂停 / 待确认）
fn ensure_no_active_archive_task(db: &Db, game_id: i64) -> AppResult<()> {
    let active: bool = db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1 AND direction='archive'
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![game_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    })?;
    if active {
        return Err(AppError::InvalidInput(
            "该游戏正在移入 HDD 仓库，完成后再启动".into(),
        ));
    }
    Ok(())
}

/// 启动前守卫（可单测）：活跃入库任务按 game_id 整游戏粒度拦截 → 选中版本 → 重复启动拦截。
fn launch_guard(db: &Db, play: &PlayMonitor, game_id: i64) -> AppResult<i64> {
    ensure_no_active_archive_task(db, game_id)?;
    let version_id = selected_version_id(db, game_id)?.ok_or(AppError::LaunchNoExecutable)?;
    // v0.5.0：同一版本处于 starting / playing 时拦截重复启动
    play.ensure_launchable(version_id)?;
    Ok(version_id)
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
const CHANGELOG_DISPLAY_STYLE_KEY: &str = "changelog_display_style";
const STEAM_CHANGELOG_TYPES_KEY: &str = "steam_changelog_types";

fn normalize_changelog_display_style(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some("auto"),
        "compact" => Some("compact"),
        "article" => Some("article"),
        _ => None,
    }
}

fn normalize_steam_changelog_types(raw: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = raw
        .iter()
        .copied()
        .filter(|t| matches!(t, 12 | 13 | 14 | 28))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn load_steam_changelog_types(db: &Db) -> AppResult<Vec<u32>> {
    match db.get_setting(STEAM_CHANGELOG_TYPES_KEY)? {
        Some(raw) => {
            if let Ok(parsed) = serde_json::from_str::<Vec<u32>>(&raw) {
                Ok(normalize_steam_changelog_types(&parsed))
            } else {
                Ok(vec![12, 13, 14])
            }
        }
        None => Ok(vec![12, 13, 14]),
    }
}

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

/// 「更新说明展示样式」：`"auto"`（智能，默认） | `"compact"`（简明） | `"article"`（公告）
#[tauri::command]
pub fn get_changelog_display_style(state: State<'_, AppState>) -> AppResult<String> {
    Ok(state
        .db
        .get_setting(CHANGELOG_DISPLAY_STYLE_KEY)?
        .and_then(|raw| normalize_changelog_display_style(&raw).map(str::to_string))
        .unwrap_or_else(|| "auto".to_string()))
}

#[tauri::command]
pub fn set_changelog_display_style(state: State<'_, AppState>, style: String) -> AppResult<String> {
    let norm = normalize_changelog_display_style(&style)
        .ok_or_else(|| AppError::InvalidInput("更新说明展示样式仅支持 auto / compact / article".into()))?;
    state.db.set_setting(CHANGELOG_DISPLAY_STYLE_KEY, norm)?;
    Ok(norm.to_string())
}

/// 「Steam 更新日志抓取范围」：默认 `[12, 13, 14]`（28 不选中），允许空数组
#[tauri::command]
pub fn get_steam_changelog_types(state: State<'_, AppState>) -> AppResult<Vec<u32>> {
    load_steam_changelog_types(&state.db)
}

#[tauri::command]
pub fn set_steam_changelog_types(
    state: State<'_, AppState>,
    types: Vec<u32>,
) -> AppResult<Vec<u32>> {
    let norm = normalize_steam_changelog_types(&types);
    let json = serde_json::to_string(&norm).unwrap_or_else(|_| "[12,13,14]".to_string());
    state.db.set_setting(STEAM_CHANGELOG_TYPES_KEY, &json)?;
    Ok(norm)
}

/// 关闭窗口时是否最小化到系统托盘（缺省开启）
#[tauri::command]
pub fn get_close_to_tray(state: State<'_, AppState>) -> AppResult<bool> {
    crate::tray::get_close_to_tray(&state.db)
}

#[tauri::command]
pub fn set_close_to_tray(state: State<'_, AppState>, enabled: bool) -> AppResult<bool> {
    crate::tray::set_close_to_tray(&state.db, enabled)
}

/// 确认退出应用（绕过活跃搬运任务退出拦截）
#[tauri::command]
pub fn confirm_exit_app(app: AppHandle, state: State<'_, AppState>) {
    state
        .allow_exit
        .store(true, std::sync::atomic::Ordering::SeqCst);
    app.exit(0);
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
    steam_changelog_types: Option<Vec<u32>>,
) -> AppResult<MetadataFetchOutcome> {
    let db = state.db.clone();
    let cancel = state.meta_cancel.clone();
    let sessions = state.meta_sessions.clone();
    let force = force_overwrite.unwrap_or(false);

    let (outcome, pending) = tauri::async_runtime::spawn_blocking(move || {
        let cl_types = match steam_changelog_types {
            Some(v) => normalize_steam_changelog_types(&v),
            None => load_steam_changelog_types(&db)?,
        };
        metadata::fetch_and_prepare(
            &app,
            &db,
            game_id,
            &source,
            &workno,
            force,
            &cl_types,
            &cancel,
        )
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

#[tauri::command]
pub async fn import_game_meta_image_from_url(
    state: State<'_, AppState>,
    game_id: i64,
    url: String,
    kind: MetaImageKind,
) -> AppResult<String> {
    let (repository_id, game_uuid) = game_meta_identity(&state, game_id)?;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        metadata::import_meta_image_from_url(&db, repository_id, &game_uuid, &url, kind)
    })
    .await
    .map_err(|e| AppError::Internal(format!("下载任务异常: {e}")))?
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

/// 从在线 URL 导入随笔配图到 `SakuMeta/<repo_id>/user_notes/<game_uuid>/images/`，返回落盘路径。
#[tauri::command]
pub async fn import_user_note_image_from_url(
    state: State<'_, AppState>,
    game_id: i64,
    url: String,
) -> AppResult<String> {
    let (repository_id, game_uuid) = game_meta_identity(&state, game_id)?;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        metadata::import_user_note_image_from_url(&db, repository_id, &game_uuid, &url)
    })
    .await
    .map_err(|e| AppError::Internal(format!("下载任务异常: {e}")))?
}

// ---------------------------------------------------------------------------
// v1.0.0：全局便签 CRUD 与 SakuMeta\Notes 配图管理
// ---------------------------------------------------------------------------

fn row_to_global_note(r: &rusqlite::Row<'_>) -> rusqlite::Result<GlobalNoteRow> {
    Ok(GlobalNoteRow {
        id: r.get(0)?,
        title: r.get(1)?,
        body: r.get(2)?,
        markdown: r.get::<_, i64>(3)? != 0,
        pinned: r.get::<_, i64>(4)? != 0,
        image_path: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn load_global_note_by_id(conn: &Connection, note_id: i64) -> AppResult<GlobalNoteRow> {
    conn.query_row(
        "SELECT id, title, body, markdown, pinned, image_path, created_at, updated_at
         FROM global_notes WHERE id=?1",
        params![note_id],
        row_to_global_note,
    )
    .map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => {
            AppError::InvalidInput(format!("便签 #{note_id} 不存在"))
        }
        other => AppError::Db(other),
    })
}

fn collect_global_note_image_keep(conn: &Connection) -> AppResult<HashSet<String>> {
    let mut stmt =
        conn.prepare("SELECT image_path FROM global_notes WHERE image_path IS NOT NULL")?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .filter(|p| !p.trim().is_empty())
        .collect();
    Ok(rows)
}

fn cleanup_global_note_images_from_db(conn: &Connection) {
    if let Ok(keep) = collect_global_note_image_keep(conn) {
        metadata::cleanup_unused_global_note_images(&keep);
    }
}

fn validate_global_note_patch(patch: &GlobalNotePatch) -> AppResult<(String, Option<String>)> {
    let title = patch.title.trim().to_string();
    let image_path = patch
        .image_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if title.is_empty() && patch.body.trim().is_empty() && image_path.is_none() {
        return Err(AppError::InvalidInput(
            "标题、正文和配图不能同时为空".to_string(),
        ));
    }
    Ok((title, image_path))
}

fn list_global_notes_impl(conn: &Connection) -> AppResult<Vec<GlobalNoteRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, body, markdown, pinned, image_path, created_at, updated_at
         FROM global_notes
         ORDER BY pinned DESC, updated_at DESC, id DESC",
    )?;
    let rows = stmt
        .query_map([], row_to_global_note)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn create_global_note_impl(conn: &Connection, patch: GlobalNotePatch) -> AppResult<GlobalNoteRow> {
    let (title, image_path) = validate_global_note_patch(&patch)?;
    let now = Db::now();
    conn.execute(
        "INSERT INTO global_notes(title, body, markdown, pinned, image_path, created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            title,
            patch.body,
            if patch.markdown { 1 } else { 0 },
            if patch.pinned { 1 } else { 0 },
            image_path,
            now,
            now,
        ],
    )?;
    let id = conn.last_insert_rowid();
    load_global_note_by_id(conn, id)
}

fn update_global_note_impl(
    conn: &Connection,
    note_id: i64,
    patch: GlobalNotePatch,
) -> AppResult<GlobalNoteRow> {
    let (title, image_path) = validate_global_note_patch(&patch)?;
    let now = Db::now();
    let affected = conn.execute(
        "UPDATE global_notes
         SET title=?1, body=?2, markdown=?3, pinned=?4, image_path=?5, updated_at=?6
         WHERE id=?7",
        params![
            title,
            patch.body,
            if patch.markdown { 1 } else { 0 },
            if patch.pinned { 1 } else { 0 },
            image_path,
            now,
            note_id,
        ],
    )?;
    if affected == 0 {
        return Err(AppError::InvalidInput(format!("便签 #{note_id} 不存在")));
    }
    load_global_note_by_id(conn, note_id)
}

fn toggle_global_note_pin_impl(
    conn: &Connection,
    note_id: i64,
    pinned: bool,
) -> AppResult<GlobalNoteRow> {
    let affected = conn.execute(
        "UPDATE global_notes SET pinned=?1 WHERE id=?2",
        params![if pinned { 1 } else { 0 }, note_id],
    )?;
    if affected == 0 {
        return Err(AppError::InvalidInput(format!("便签 #{note_id} 不存在")));
    }
    load_global_note_by_id(conn, note_id)
}

fn delete_global_note_impl(conn: &Connection, note_id: i64) -> AppResult<()> {
    let affected = conn.execute("DELETE FROM global_notes WHERE id=?1", params![note_id])?;
    if affected == 0 {
        return Err(AppError::InvalidInput(format!("便签 #{note_id} 不存在")));
    }
    Ok(())
}

/// 读取全部全局便签（置顶优先，按更新时间倒序）。
#[tauri::command]
pub fn list_global_notes(state: State<'_, AppState>) -> AppResult<Vec<GlobalNoteRow>> {
    state.db.with(list_global_notes_impl)
}

/// 新建全局便签。
#[tauri::command]
pub fn create_global_note(
    state: State<'_, AppState>,
    patch: GlobalNotePatch,
) -> AppResult<GlobalNoteRow> {
    state.db.with(|conn| {
        let row = create_global_note_impl(conn, patch)?;
        cleanup_global_note_images_from_db(conn);
        Ok(row)
    })
}

/// 更新全局便签并清理被替换/移除的孤立配图。
#[tauri::command]
pub fn update_global_note(
    state: State<'_, AppState>,
    note_id: i64,
    patch: GlobalNotePatch,
) -> AppResult<GlobalNoteRow> {
    state.db.with(|conn| {
        let row = update_global_note_impl(conn, note_id, patch)?;
        cleanup_global_note_images_from_db(conn);
        Ok(row)
    })
}

/// 切换全局便签置顶状态（保留原更新时间）。
#[tauri::command]
pub fn toggle_global_note_pin(
    state: State<'_, AppState>,
    note_id: i64,
    pinned: bool,
) -> AppResult<GlobalNoteRow> {
    state
        .db
        .with(|conn| toggle_global_note_pin_impl(conn, note_id, pinned))
}

/// 删除全局便签并清理关联配图。
#[tauri::command]
pub fn delete_global_note(state: State<'_, AppState>, note_id: i64) -> AppResult<()> {
    state.db.with(|conn| {
        delete_global_note_impl(conn, note_id)?;
        cleanup_global_note_images_from_db(conn);
        Ok(())
    })
}

/// 导入全局便签配图到 `SakuMeta\Notes\`，返回落盘绝对路径。
#[tauri::command]
pub fn import_global_note_image(source_path: String) -> AppResult<String> {
    metadata::import_global_note_image(Path::new(&source_path))
}

/// 从在线 URL 导入全局便签配图到 `SakuMeta\Notes\`，返回落盘绝对路径。
#[tauri::command]
pub async fn import_global_note_image_from_url(
    state: State<'_, AppState>,
    url: String,
) -> AppResult<String> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || metadata::import_global_note_image_from_url(&db, &url))
        .await
        .map_err(|e| AppError::Internal(format!("下载任务异常: {e}")))?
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
// v0.7.0 v2：启动器插件（协议 §2 / §5）
// ---------------------------------------------------------------------------

/// 已启用插件提供的启动器清单（含 `required_config` 就绪状态与缺失键）。
#[tauri::command]
pub fn list_active_launchers(state: State<'_, AppState>) -> AppResult<Vec<plugins::LauncherInfo>> {
    plugins::list_active_launchers(&state.db)
}

/// 保存版本级启动配置（协议 §5.4）：`launch_mode` ∈ `direct` / `steam` / `plugins`。
///
/// - `direct`：清空启动器组合（原生直启），`steam_appid` 保持原值不动；
/// - `steam`：清空启动器组合，`steam_appid` trim 后为空即存 `NULL`（启动时回退元数据 `workno`）；
/// - `plugins`：启动器组合不可为空，按「`standalone` 不可与任何其他项共存、`hook` 最多 1 个」
///   校验后去重（保留用户顺序）落库为 JSON 数组。
#[tauri::command]
pub fn set_version_launch_config(
    state: State<'_, AppState>,
    version_id: i64,
    launch_mode: String,
    launcher_ids: Vec<String>,
    steam_appid: Option<String>,
) -> AppResult<()> {
    let mode = launch_mode.trim().to_lowercase();
    if !matches!(mode.as_str(), "direct" | "steam" | "plugins") {
        return Err(AppError::InvalidInput(format!(
            "未知的启动方式：{launch_mode}（可选 direct / steam / plugins）"
        )));
    }

    // 启动器组合规范化：丢弃空串、按首次出现去重（保留勾选顺序）；非 plugins 模式一律清空
    let mut keys: Vec<String> = Vec::new();
    if mode == "plugins" {
        for raw in &launcher_ids {
            let key = raw.trim();
            if key.is_empty() || keys.iter().any(|existing| existing == key) {
                continue;
            }
            keys.push(key.to_string());
        }
    }

    let appid = steam_appid
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string());

    if mode == "plugins" {
        if keys.is_empty() {
            return Err(AppError::InvalidInput(
                "插件启动方式至少需要选择一个启动器".into(),
            ));
        }
        let launchers = plugins::list_active_launchers(&state.db)?;
        let mut hook_count = 0usize;
        let mut standalone_count = 0usize;
        for key in &keys {
            let Some(info) = launchers.iter().find(|l| &l.key == key) else {
                return Err(AppError::InvalidInput(format!(
                    "启动器不存在或所属插件未启用：{key}"
                )));
            };
            match info.layer.as_str() {
                "standalone" => standalone_count += 1,
                "hook" => hook_count += 1,
                _ => {}
            }
        }
        if standalone_count > 0 && keys.len() > 1 {
            return Err(AppError::InvalidInput(
                "独立模式启动器不可与其他启动器组合，请只保留 1 项".into(),
            ));
        }
        if hook_count > 1 {
            return Err(AppError::InvalidInput(
                "注入层（hook）启动器同一版本最多勾选 1 个".into(),
            ));
        }
    }

    let launcher_json = serde_json::to_string(&keys).unwrap_or_else(|_| "[]".to_string());
    state.db.with(|conn| {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM game_versions WHERE id=?1",
            params![version_id],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(AppError::VersionNotFound(version_id));
        }
        match mode.as_str() {
            "direct" => {
                conn.execute(
                    "UPDATE game_versions SET launch_mode='direct', launcher_ids_json=NULL
                     WHERE id=?1",
                    params![version_id],
                )?;
            }
            "steam" => {
                conn.execute(
                    "UPDATE game_versions SET launch_mode='steam', launcher_ids_json=NULL,
                        steam_appid=?2
                     WHERE id=?1",
                    params![version_id, appid],
                )?;
            }
            _ => {
                conn.execute(
                    "UPDATE game_versions SET launch_mode='plugins', launcher_ids_json=?2
                     WHERE id=?1",
                    params![version_id, launcher_json],
                )?;
            }
        }
        Ok(())
    })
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
    let log_dir = crate::logger::saku_log_root()?;
    // 首次使用时这些目录可能尚未创建；先补齐，保证「关于」里的点击直达不因目录缺失而失败
    let _ = std::fs::create_dir_all(&plugin_dir);
    let _ = std::fs::create_dir_all(&meta_dir);
    let _ = std::fs::create_dir_all(&log_dir);
    Ok(AppPathsInfo {
        db_path: data_dir.join("sakugame.db").to_string_lossy().to_string(),
        plugin_dir: plugin_dir.to_string_lossy().to_string(),
        meta_dir: meta_dir.to_string_lossy().to_string(),
        log_dir: log_dir.to_string_lossy().to_string(),
    })
}

fn backup_database_impl(db: &Db, current_db_path: &Path, dest_path: &Path) -> AppResult<u64> {
    if dest_path.as_os_str().is_empty() || !dest_path.is_absolute() {
        return Err(AppError::InvalidInput("备份目标必须是有效的绝对路径".into()));
    }
    let Some(parent) = dest_path.parent() else {
        return Err(AppError::InvalidInput("无效的备份目标路径".into()));
    };
    if !parent.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "备份目标目录不存在：{}",
            parent.display()
        )));
    }
    let cur_norm = current_db_path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let dst_norm = dest_path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if cur_norm == dst_norm {
        return Err(AppError::InvalidInput(
            "不能覆盖当前正在使用的数据库文件，请另选路径或文件名".into(),
        ));
    }
    if scanner::extend_path(dest_path).exists() {
        std::fs::remove_file(scanner::extend_path(dest_path))?;
    }
    let dest_str = dest_path.to_string_lossy().to_string();
    db.with(|conn| {
        conn.execute("VACUUM INTO ?1", params![dest_str])?;
        Ok(())
    })?;
    let bytes = std::fs::metadata(scanner::extend_path(dest_path))?.len();
    Ok(bytes)
}

/// 安全导出数据库热备（基于 SQLite `VACUUM INTO`，自动合并 WAL，运行中可用）。
#[tauri::command]
pub fn backup_database(
    app: AppHandle,
    state: State<'_, AppState>,
    dest_path: String,
) -> AppResult<u64> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| AppError::Internal(format!("无法获取应用数据目录: {e}")))?;
    let current_db = data_dir.join("sakugame.db");
    let target = PathBuf::from(dest_path.trim());
    let bytes = backup_database_impl(&state.db, &current_db, &target)?;
    crate::logger::info(
        "backup",
        &format!("已导出数据库安全备份：{} ({bytes} bytes)", target.display()),
    );
    Ok(bytes)
}

/// 前端未捕获异常 / 关键错误转发至 `SakuLog/`。
#[tauri::command]
pub fn log_frontend_error(level: String, source: String, message: String) {
    let normalized_level = match level.trim().to_ascii_uppercase().as_str() {
        "INFO" => "INFO",
        "WARN" => "WARN",
        _ => "ERROR",
    };
    let clean_source = source.trim();
    let target = if clean_source.is_empty() {
        "frontend".to_string()
    } else {
        format!("frontend:{clean_source}")
    };
    let clipped: String = message.chars().take(4000).collect();
    crate::logger::log_line(normalized_level, &target, &clipped);
}

// ---------------------------------------------------------------------------
// v0.7.0 v2：Git 版本更新检测（GitHub Releases）
// ---------------------------------------------------------------------------

/// GitHub Releases 最新发布接口（SakuGame 仓库）
const UPDATE_API_URL: &str = "https://api.github.com/repos/yeonalbus/SakuGame/releases/latest";
/// 更新检查超时（秒）
const UPDATE_TIMEOUT_SECS: u64 = 10;
/// Release 正文长度上限（避免超大 Issue 正文撑爆 IPC 载荷）
const UPDATE_NOTES_MAX_CHARS: usize = 4000;

/// 版本号比较：`latest` 是否比 `current` 新。
///
/// 口径：剥离 `v` / `V` 前缀与 `-` / `+` 之后的预发布 / 构建后缀，按 `major.minor.patch`
/// 数值元组比较（缺失段按 0 处理）。任一侧无法解析时返回 `false`——宁可漏报也不误报更新。
pub(crate) fn is_newer_version(current: &str, latest: &str) -> bool {
    fn parse(raw: &str) -> Option<(u64, u64, u64)> {
        let text = raw.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let core = text.split(['-', '+']).next().unwrap_or(text);
        if core.trim().is_empty() {
            return None;
        }
        let mut nums = [0u64; 3];
        for (idx, seg) in core.split('.').take(3).enumerate() {
            let digits: String = seg.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                return None;
            }
            nums[idx] = digits.parse().ok()?;
        }
        Some((nums[0], nums[1], nums[2]))
    }
    match (parse(current), parse(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// 解析 GitHub `releases/latest` 响应（纯函数，便于单测）。
pub(crate) fn parse_latest_release(raw: &str, current: &str) -> AppResult<AppUpdateInfo> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| AppError::Network(format!("GitHub Releases 响应解析失败：{e}")))?;
    let tag = value
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if tag.is_empty() {
        return Err(AppError::Network(
            "GitHub Releases 响应缺少 tag_name（该仓库可能还没有正式发布）".into(),
        ));
    }
    let latest_version = tag
        .strip_prefix(['v', 'V'])
        .unwrap_or(tag)
        .to_string();
    let notes = value
        .get("body")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > UPDATE_NOTES_MAX_CHARS {
                s.chars().take(UPDATE_NOTES_MAX_CHARS).collect::<String>()
            } else {
                s.to_string()
            }
        });
    Ok(AppUpdateInfo {
        current_version: current.to_string(),
        latest_version,
        has_update: is_newer_version(current, tag),
        release_url: value
            .get("html_url")
            .and_then(|v| v.as_str())
            .unwrap_or(UPDATE_API_URL)
            .to_string(),
        notes,
        published_at: value
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

/// 请求 GitHub Releases 最新发布并与当前版本比对（阻塞实现，命令层走 `spawn_blocking`）。
fn fetch_latest_release(db: &Db, current: &str) -> AppResult<AppUpdateInfo> {
    let cfg = metadata::get_network_config(db)?;
    let client = metadata::build_client(&cfg, UPDATE_TIMEOUT_SECS)?;
    let resp = client
        .get(UPDATE_API_URL)
        .header(reqwest::header::USER_AGENT, format!("SakuGame/{current}"))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .map_err(|e| AppError::Network(format!("请求 GitHub Releases 失败：{e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .map_err(|e| AppError::Network(format!("读取 GitHub Releases 响应失败：{e}")))?;
    // GitHub 对未认证请求限流（403）时给出可读原因，避免前端只看到一句 HTTP 状态码
    if status.as_u16() == 403 {
        return Err(AppError::Network(
            "GitHub 拒绝了本次请求（可能触发访问频率限制或代理异常），请稍后再试".into(),
        ));
    }
    if !status.is_success() {
        return Err(AppError::Network(format!(
            "GitHub Releases 返回 HTTP {}",
            status.as_u16()
        )));
    }
    parse_latest_release(&body, current)
}

/// 检查应用是否有新版本（启动静默检查与「设置 → 关于」手动检查共用）。
#[tauri::command]
pub async fn check_app_update(
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<AppUpdateInfo> {
    let db = state.db.clone();
    // 当前版本取 Tauri 运行时版本，与前端 getVersion() 同源，避免两处版本号口径不一致
    let current = app.package_info().version.to_string();
    let res = tauri::async_runtime::spawn_blocking(move || fetch_latest_release(&db, &current))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if let Err(e) = &res {
        crate::logger::warn("update", &format!("检查更新失败：{e}"));
    }
    res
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
        // 打开缓存目录前先走统一锚点解析，若用户重命名过缓存池目录可自动找回并更新 dest_rel
        if target == "cache" {
            let _ = cache::resolve_cache_version_root(db, version_id);
        }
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
// 详情页「直达链接」Tab（本地目录 + 元数据来源 + 自定义网址）
// ---------------------------------------------------------------------------

fn get_game_direct_links_impl(
    db: &Db,
    game_id: i64,
    meta_root: Option<&Path>,
) -> AppResult<crate::models::GameDirectLinks> {
    let (repo_id, game_rel, game_uuid, custom_links_json): (i64, String, Option<String>, String) =
        db.with(|conn| {
            conn.query_row(
                "SELECT repository_id, relative_path, game_uuid, custom_links_json
                 FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or(AppError::GameNotFound(game_id))
        })?;

    let meta_dir = game_uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|uuid| {
            let p = match meta_root {
                Some(root) => root.join(repo_id.to_string()).join(uuid),
                None => metadata::game_meta_dir(repo_id, uuid).ok()?,
            };
            if scanner::extend_path(&p).is_dir() {
                Some(p.to_string_lossy().to_string())
            } else {
                None
            }
        });

    let resolved_root = resolve_repository(db, repo_id).ok();
    let repo_online = resolved_root
        .as_deref()
        .map(|r| scanner::extend_path(Path::new(r)).is_dir())
        .unwrap_or(false);
    let repo_root = if repo_online {
        resolved_root.as_deref().and_then(|r| {
            let p = join_rel(Path::new(r), &game_rel);
            if scanner::extend_path(&p).is_dir() {
                Some(p.to_string_lossy().to_string())
            } else {
                None
            }
        })
    } else {
        None
    };

    let pool_root = cache::pool_root(db).ok();
    let ver_rows: Vec<(i64, String, String, Option<String>)> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT gv.id, gv.display_name, gv.relative_path, ce.dest_rel
             FROM game_versions gv
             LEFT JOIN cache_entries ce ON ce.version_id = gv.id AND ce.status = 'ok'
             WHERE gv.game_id = ?1 AND gv.status = 'ok'
             ORDER BY gv.created_at ASC, gv.id ASC",
        )?;
        let rows = stmt.query_map(params![game_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })?;

    let versions = ver_rows
        .into_iter()
        .map(|(vid, display_name, vrel, dest_rel)| {
            let repo_path = if repo_online {
                resolved_root.as_deref().and_then(|r| {
                    let p = join_rel(Path::new(r), &vrel);
                    if scanner::extend_path(&p).exists() {
                        Some(p.to_string_lossy().to_string())
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            let cache_path = dest_rel.and_then(|drel| {
                let pool = pool_root.as_deref()?;
                let p = join_rel(pool, &drel);
                if scanner::extend_path(&p).exists() {
                    Some(p.to_string_lossy().to_string())
                } else {
                    None
                }
            });
            crate::models::GameVersionLinkInfo {
                version_id: vid,
                display_name,
                repo_path,
                cache_path,
            }
        })
        .collect();

    let auto_source_url = db
        .with(|conn| metadata::load_game_metadata(conn, game_id))?
        .and_then(|m| metadata::effective_source_url(&m));

    let custom_links: Vec<crate::models::GameCustomLink> =
        serde_json::from_str(&custom_links_json).unwrap_or_default();

    Ok(crate::models::GameDirectLinks {
        meta_dir,
        repo_root,
        repo_online,
        versions,
        auto_source_url,
        custom_links,
    })
}

fn update_game_custom_links_impl(
    conn: &rusqlite::Connection,
    game_id: i64,
    links: Vec<crate::models::GameCustomLink>,
) -> AppResult<Vec<crate::models::GameCustomLink>> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM games WHERE id=?1",
        params![game_id],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Err(AppError::GameNotFound(game_id));
    }
    let mut cleaned: Vec<crate::models::GameCustomLink> = Vec::with_capacity(links.len());
    for item in links {
        let name = item.name.trim().to_string();
        let url = item.url.trim().to_string();
        if name.is_empty() && url.is_empty() {
            continue;
        }
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(AppError::InvalidInput(format!(
                "网址必须以 http:// 或 https:// 开头：{}",
                if url.is_empty() { &name } else { &url }
            )));
        }
        cleaned.push(crate::models::GameCustomLink {
            name: if name.is_empty() {
                "自定义网址".to_string()
            } else {
                name
            },
            url,
        });
    }
    let json = serde_json::to_string(&cleaned)
        .map_err(|e| AppError::Internal(format!("序列化自定义网址失败: {e}")))?;
    conn.execute(
        "UPDATE games SET custom_links_json=?1, updated_at=?2 WHERE id=?3",
        params![json, Db::now(), game_id],
    )?;
    Ok(cleaned)
}

#[tauri::command]
pub fn get_game_direct_links(
    state: State<'_, AppState>,
    game_id: i64,
) -> AppResult<crate::models::GameDirectLinks> {
    get_game_direct_links_impl(&state.db, game_id, None)
}

#[tauri::command]
pub fn update_game_custom_links(
    state: State<'_, AppState>,
    game_id: i64,
    links: Vec<crate::models::GameCustomLink>,
) -> AppResult<Vec<crate::models::GameCustomLink>> {
    state
        .db
        .with(|conn| update_game_custom_links_impl(conn, game_id, links))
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
pub async fn set_collection_cover_from_url(
    state: State<'_, AppState>,
    collection_id: i64,
    url: String,
) -> AppResult<String> {
    state
        .db
        .with(|conn| ensure_collection_exists(conn, collection_id))?;
    let db = state.db.clone();
    let saved = tauri::async_runtime::spawn_blocking(move || {
        metadata::import_bookshelf_cover_from_url(&db, collection_id, &url)
    })
    .await
    .map_err(|e| AppError::Internal(format!("下载任务异常: {e}")))??;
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

// ---------------------------------------------------------------------------
// v0.8.0：SSD → HDD 入库（预检 / SakuCompact 升格 / 落位规划 / DB 与 SakuMeta 提交）
// ---------------------------------------------------------------------------

/// 静态容量检查的安全余量（100 MiB）
const ARCHIVE_SAFETY_MARGIN_BYTES: i64 = 100 * 1024 * 1024;
const ARCHIVE_GAME_COLUMNS: &str = "SELECT id, repository_id, relative_path, layout, \
    COALESCE(game_uuid,''), cover_path, selected_version_id FROM games";

#[derive(Debug, Clone)]
struct ArchiveGameRow {
    id: i64,
    repository_id: i64,
    relative_path: String,
    layout: String,
    game_uuid: String,
    cover_path: Option<String>,
    selected_version_id: Option<i64>,
}

fn map_archive_game_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArchiveGameRow> {
    Ok(ArchiveGameRow {
        id: r.get(0)?,
        repository_id: r.get(1)?,
        relative_path: r.get(2)?,
        layout: r.get(3)?,
        game_uuid: r.get(4)?,
        cover_path: r.get(5)?,
        selected_version_id: r.get(6)?,
    })
}

fn load_archive_game_row(conn: &Connection, game_id: i64) -> AppResult<ArchiveGameRow> {
    let sql = format!("{ARCHIVE_GAME_COLUMNS} WHERE id=?1");
    conn.query_row(&sql, params![game_id], map_archive_game_row)
        .optional()?
        .ok_or(AppError::GameNotFound(game_id))
}

fn last_path_segment(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn archive_names_equal(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// 目标仓库中与源游戏同名（忽略大小写）的**有效档案**（仅 `status='ok'`）。
/// 失效（`missing`）的同名记录由 [`find_missing_target_games_by_name`] 单独判定，不混入归并目标。
fn find_target_game_by_name(
    conn: &Connection,
    target_repo_id: i64,
    game_dir_name: &str,
) -> AppResult<Option<ArchiveGameRow>> {
    let sql = format!("{ARCHIVE_GAME_COLUMNS} WHERE repository_id=?1 AND status='ok'");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![target_repo_id], map_archive_game_row)?;
    for row in rows {
        let g = row?;
        if archive_names_equal(last_path_segment(&g.relative_path), game_dir_name) {
            return Ok(Some(g));
        }
    }
    Ok(None)
}

fn find_missing_target_games_by_name(
    conn: &Connection,
    target_repo_id: i64,
    game_dir_name: &str,
) -> AppResult<Vec<ArchiveGameRow>> {
    let sql = format!("{ARCHIVE_GAME_COLUMNS} WHERE repository_id=?1 AND status='missing'");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![target_repo_id], map_archive_game_row)?;
    let mut out = Vec::new();
    for row in rows {
        let g = row?;
        if archive_names_equal(last_path_segment(&g.relative_path), game_dir_name) {
            out.push(g);
        }
    }
    Ok(out)
}

/// 失效同行档案带用户数据时的统一拦截文案
fn stale_target_protected_msg(game_dir_name: &str) -> String {
    format!(
        "目标仓库存在失效的同名档案「{game_dir_name}」且带有用户数据；请先到「缺失档案」中恢复或删除后再入库"
    )
}

/// 判定一条 `status='missing'` 的同名档案是否只是可自动清理的空壳。
///
/// 可清理 = 无任何用户痕迹：无元数据 / 随笔 / 收藏归属 / 封面 / 编号 / 自定义显示名，
/// 无 `missing_resolved` 标记，所有版本均为缺失的非手动版本（未配置用户路径、无游玩统计），
/// 且无任何任务记录或缓存记录（避免级联删除历史与池内副本）。
fn missing_game_is_cleanable(conn: &Connection, game: &ArchiveGameRow) -> AppResult<bool> {
    let row: Option<(String, Option<String>, Option<String>, Option<String>, i64)> = conn
        .query_row(
            "SELECT display_name, game_code, cover_path, user_notes_json, missing_resolved
             FROM games WHERE id=?1",
            params![game.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((display_name, game_code, cover_path, notes_json, missing_resolved)) = row else {
        return Ok(false);
    };
    if missing_resolved != 0 {
        return Ok(false);
    }
    if display_name != last_path_segment(&game.relative_path) {
        return Ok(false);
    }
    if game_code
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(false);
    }
    if cover_path
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(false);
    }
    if let Some(raw) = notes_json {
        let t = raw.trim();
        if !t.is_empty() {
            let empty = serde_json::from_str::<Vec<serde_json::Value>>(t)
                .map(|v| v.is_empty())
                .unwrap_or(false);
            if !empty {
                return Ok(false);
            }
        }
    }
    let meta_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM game_metadata WHERE game_id=?1",
        params![game.id],
        |r| r.get(0),
    )?;
    if meta_rows > 0 {
        return Ok(false);
    }
    let collection_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM collection_games WHERE game_id=?1",
        params![game.id],
        |r| r.get(0),
    )?;
    if collection_rows > 0 {
        return Ok(false);
    }
    let version_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM game_versions WHERE game_id=?1 AND (
            status != 'missing' OR source = 'manual'
            OR COALESCE(TRIM(user_path), '') != ''
            OR play_count > 0 OR play_duration_secs > 0
         )",
        params![game.id],
        |r| r.get(0),
    )?;
    if version_rows > 0 {
        return Ok(false);
    }
    let task_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1",
        params![game.id],
        |r| r.get(0),
    )?;
    if task_rows > 0 {
        return Ok(false);
    }
    let cache_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cache_entries WHERE game_id=?1",
        params![game.id],
        |r| r.get(0),
    )?;
    if cache_rows > 0 {
        return Ok(false);
    }
    Ok(true)
}

/// 提交前清理目标仓库中可自动清理的失效同名空壳档案（删除 `games` 行并级联清理其缺失版本），
/// 返回被删档案的 `game_uuid` 供提交成功后清理残留 `SakuMeta`。
/// 若发现带用户数据的同名失效档案则报错中止，绝不静默删除。
fn delete_cleanable_stale_target_games(
    conn: &Connection,
    target_repo_id: i64,
    game_dir_name: &str,
) -> AppResult<Vec<String>> {
    let stale = find_missing_target_games_by_name(conn, target_repo_id, game_dir_name)?;
    let mut uuids = Vec::new();
    for g in stale {
        if !missing_game_is_cleanable(conn, &g)? {
            return Err(AppError::InvalidInput(stale_target_protected_msg(
                game_dir_name,
            )));
        }
        conn.execute("DELETE FROM games WHERE id=?1", params![g.id])?;
        if !g.game_uuid.trim().is_empty() {
            uuids.push(g.game_uuid.clone());
        }
    }
    Ok(uuids)
}

fn push_block(slot: &mut Option<String>, msg: impl Into<String>) {
    if slot.is_none() {
        *slot = Some(msg.into());
    }
}

fn reachable_repo_root(db: &Db, repository_id: i64) -> AppResult<Option<String>> {
    let locators = db.with(|conn| load_locators(conn, repository_id))?;
    Ok(locator::resolve(&locators).map(|(_, path)| path))
}

fn repo_archive_info(db: &Db, repository_id: i64) -> AppResult<Option<(String, bool)>> {
    db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT storage_type, is_offline FROM repositories WHERE id=?1",
                params![repository_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()?)
    })
}

fn find_child_entry_ci(dir: &Path, name: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(scanner::extend_path(dir)).ok()?;
    for entry in rd.flatten() {
        let n = entry.file_name().to_string_lossy().to_string();
        if archive_names_equal(&n, name) {
            return Some(entry.path());
        }
    }
    None
}

fn archive_versions_brief(db: &Db, game_id: i64) -> AppResult<Vec<ArchiveVersionBrief>> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, version_label, size_bytes, relative_path FROM game_versions
             WHERE game_id=?1 ORDER BY relative_path COLLATE NOCASE, id",
        )?;
        let rows = stmt.query_map(params![game_id], |r| {
            Ok(ArchiveVersionBrief {
                version_id: r.get(0)?,
                version_label: r.get(1)?,
                size_bytes: r.get(2)?,
                relative_path: r.get(3)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })
}

fn archive_version_ids(db: &Db, game_id: i64) -> AppResult<Vec<i64>> {
    db.with(|conn| {
        let mut stmt = conn.prepare("SELECT id FROM game_versions WHERE game_id=?1")?;
        let rows = stmt.query_map(params![game_id], |r| r.get::<_, i64>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })
}

fn archive_has_active_task(db: &Db, game_id: i64) -> AppResult<bool> {
    db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1
             AND status IN ('queued','running','paused','waiting_confirm')",
            params![game_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    })
}

fn opt_non_empty<'a>(v: &'a Option<String>) -> Option<&'a str> {
    v.as_deref().filter(|s| !s.trim().is_empty())
}

/// 一次性静态前置预检（纯读，不预留空间）。
pub fn preflight_archive_game_impl(
    db: &Db,
    play: &PlayMonitor,
    game_id: i64,
    target_repo_id: i64,
    keep_version_id: Option<i64>,
) -> AppResult<ArchivePreflightResult> {
    let src_game = db.with(|conn| load_archive_game_row(conn, game_id))?;
    let src_repo_id = src_game.repository_id;
    let src_storage = repo_archive_info(db, src_repo_id)?;
    let versions = archive_versions_brief(db, game_id)?;
    let version_ids = archive_version_ids(db, game_id)?;
    let game_dir_name = last_path_segment(&src_game.relative_path).to_string();
    let source_is_compact = src_game.layout == "compact";

    let mut block_reason: Option<String> = None;

    // ---- 源侧 ----
    match &src_storage {
        None => push_block(&mut block_reason, "源仓库不存在"),
        Some((storage, offline)) => {
            if storage != "ssd" {
                push_block(&mut block_reason, "源游戏不在 SSD 仓库，仅支持 SSD → HDD 入库");
            }
            if *offline {
                push_block(&mut block_reason, "源仓库当前离线");
            }
        }
    }
    if source_is_compact && versions.len() != 1 {
        push_block(&mut block_reason, "紧凑型档案版本数据异常（应仅有一个版本）");
    }

    let mut game_bytes = 0i64;
    match (reachable_repo_root(db, src_repo_id)?, src_storage.as_ref()) {
        (Some(root), Some((storage, false))) if storage == "ssd" => {
            let dir = join_rel(Path::new(&root), &src_game.relative_path);
            if dir.is_dir() {
                match cache::sum_tree(&dir) {
                    Ok((bytes, _)) => game_bytes = bytes,
                    Err(e) => push_block(&mut block_reason, format!("无法统计源游戏体积：{e}")),
                }
            } else {
                push_block(&mut block_reason, "源游戏目录不存在或不可达");
            }
        }
        (None, Some((storage, false))) if storage == "ssd" => {
            push_block(&mut block_reason, "源仓库不可达");
        }
        _ => {}
    }

    if version_ids.iter().any(|vid| play.busy(*vid)) {
        push_block(&mut block_reason, "游戏正在运行，请先退出后再入库");
    }
    if archive_has_active_task(db, game_id)? {
        push_block(&mut block_reason, "该游戏存在排队中 / 进行中的搬运或回写任务");
    }

    // ---- 目标侧 ----
    if target_repo_id == src_repo_id {
        push_block(&mut block_reason, "目标仓库不能与源仓库相同");
    }
    let mut target_free_bytes = 0i64;
    let mut pending_target_bytes = 0i64;
    let mut has_name_conflict = false;
    let mut target_is_compact = false;

    let target_repo = repo_archive_info(db, target_repo_id)?;
    let target_root = reachable_repo_root(db, target_repo_id)?;
    match &target_repo {
        None => push_block(&mut block_reason, "目标仓库不存在"),
        Some((storage, offline)) => {
            if storage != "hdd" {
                push_block(&mut block_reason, "目标仓库不是 HDD 存储类型");
            }
            if *offline {
                push_block(&mut block_reason, "目标仓库当前离线");
            }
        }
    }
    if let Some(root) = target_root.as_deref() {
        match cache::disk_space(Path::new(root)) {
            Ok((_, free)) => target_free_bytes = free,
            Err(e) => push_block(&mut block_reason, format!("无法读取目标仓库可用空间：{e}")),
        }
        pending_target_bytes = cache::pending_write_bytes(db, target_repo_id)?;

        let db_target = db.with(|conn| {
            find_target_game_by_name(conn, target_repo_id, &game_dir_name)
        })?;
        let (has_stale_missing, has_protected_stale) =
            db.with(|conn| -> AppResult<(bool, bool)> {
                let missing =
                    find_missing_target_games_by_name(conn, target_repo_id, &game_dir_name)?;
                let mut protected = false;
                for g in &missing {
                    if !missing_game_is_cleanable(conn, g)? {
                        protected = true;
                        break;
                    }
                }
                Ok((!missing.is_empty(), protected))
            })?;
        if has_protected_stale {
            push_block(&mut block_reason, stale_target_protected_msg(&game_dir_name));
        }
        let disk_target = find_child_entry_ci(Path::new(root), &game_dir_name);
        match (&db_target, &disk_target) {
            (Some(t), Some(dir)) => {
                has_name_conflict = true;
                target_is_compact = t.layout == "compact";
                if !dir.is_dir() {
                    push_block(&mut block_reason, "目标仓库同名路径不是目录");
                }
                let t_versions = archive_version_ids(db, t.id)?;
                if t_versions.iter().any(|vid| play.busy(*vid)) {
                    push_block(&mut block_reason, "目标同名游戏正在运行，无法入库");
                }
                if archive_has_active_task(db, t.id)? {
                    push_block(
                        &mut block_reason,
                        "目标同名游戏存在活跃的搬运 / 回写任务，请稍后再试",
                    );
                }
            }
            (Some(_), None) => {
                has_name_conflict = true;
                push_block(
                    &mut block_reason,
                    "目标同名游戏目录不可达（数据库有记录但磁盘不存在）",
                );
            }
            (None, Some(_)) => {
                has_name_conflict = true;
                if has_stale_missing {
                    push_block(
                        &mut block_reason,
                        "目标仓库存在同名目录，档案记录仍处于失效状态；请先扫描该仓库刷新档案后再入库",
                    );
                } else {
                    push_block(
                        &mut block_reason,
                        "目标仓库存在同名目录但尚未建入档案，请先扫描或处理后再入库",
                    );
                }
            }
            (None, None) => {
                // 可清理的失效同名空壳不阻塞：提交时自动清理后按整游戏迁入
            }
        }
    } else if target_repo.is_some() {
        push_block(&mut block_reason, "目标仓库不可达");
    }

    if block_reason.is_none() {
        let required = game_bytes
            .saturating_add(pending_target_bytes)
            .saturating_add(ARCHIVE_SAFETY_MARGIN_BYTES);
        if target_free_bytes < required {
            let short = required - target_free_bytes;
            push_block(
                &mut block_reason,
                format!(
                    "目标仓库可用空间不足：需要 {required} 字节，可用 {target_free_bytes} 字节，差 {short} 字节"
                ),
            );
        }
    }

    // ---- 入池条件 ----
    let mut can_move_to_cache = false;
    let mut cache_disabled_reason: Option<String> = None;
    if versions.is_empty() {
        cache_disabled_reason = Some("该游戏没有可入池的版本".to_string());
    } else {
        let selected_size = match keep_version_id {
            Some(kid) => versions.iter().find(|v| v.version_id == kid).map(|v| v.size_bytes),
            None => Some(versions.iter().map(|v| v.size_bytes).max().unwrap_or(0)),
        };
        match selected_size {
            None => cache_disabled_reason = Some("所选入池版本不属于该游戏".to_string()),
            Some(need) => match cache::pool_capacity_reason(db, need)? {
                None => can_move_to_cache = true,
                Some(reason) => cache_disabled_reason = Some(reason),
            },
        }
    }

    Ok(ArchivePreflightResult {
        can_start: block_reason.is_none(),
        block_reason,
        game_bytes,
        target_free_bytes,
        pending_target_bytes,
        has_name_conflict,
        target_is_compact,
        source_is_compact,
        can_move_to_cache,
        cache_disabled_reason,
        versions,
    })
}

fn unique_archive_dir_name(base: &str, occupied: &mut HashSet<String>) -> String {
    let mut candidate = base.to_string();
    let mut n = 2usize;
    while occupied.contains(&candidate.to_lowercase()) {
        candidate = format!("{base}_{n}");
        n += 1;
    }
    occupied.insert(candidate.to_lowercase());
    candidate
}

/// 计算入库落位计划（含重名后缀；紧凑型目标按「升格后 SakuCompact 已占用」投影）。
pub fn plan_archive_placement(
    db: &Db,
    source_game_id: i64,
    target_repo_id: i64,
) -> AppResult<ArchivePlacement> {
    let src = db.with(|conn| load_archive_game_row(conn, source_game_id))?;
    if src.repository_id == target_repo_id {
        return Err(AppError::InvalidInput(
            "源仓库与目标仓库相同，无法规划入库".into(),
        ));
    }
    let src_compact = src.layout == "compact";
    let target_root = reachable_repo_root(db, target_repo_id)?
        .ok_or(AppError::RepositoryUnreachable)?;
    let target_root_path = PathBuf::from(&target_root);
    let game_dir_name = last_path_segment(&src.relative_path).to_string();
    let target_game =
        db.with(|conn| find_target_game_by_name(conn, target_repo_id, &game_dir_name))?;
    if target_game.is_none() {
        let protected = db.with(|conn| -> AppResult<bool> {
            let missing =
                find_missing_target_games_by_name(conn, target_repo_id, &game_dir_name)?;
            for g in &missing {
                if !missing_game_is_cleanable(conn, g)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        if protected {
            return Err(AppError::InvalidInput(stale_target_protected_msg(
                &game_dir_name,
            )));
        }
    }

    let src_versions: Vec<(i64, String, String)> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, relative_path, version_label FROM game_versions
             WHERE game_id=?1 ORDER BY relative_path COLLATE NOCASE, id",
        )?;
        let rows = stmt.query_map(params![source_game_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })?;
    if src_compact && src_versions.len() != 1 {
        return Err(AppError::InvalidInput(
            "紧凑型档案版本数据异常（应仅有一个版本）".into(),
        ));
    }

    let (is_merge, target_game_id, target_game_rel, mut occupied) = match &target_game {
        Some(t) => {
            let game_dir = join_rel(&target_root_path, &t.relative_path);
            if !game_dir.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "目标同名游戏目录不可达：{}",
                    game_dir.display()
                )));
            }
            let mut occupied: HashSet<String> = HashSet::new();
            let t_versions: Vec<String> = db.with(|conn| {
                let mut stmt =
                    conn.prepare("SELECT relative_path FROM game_versions WHERE game_id=?1")?;
                let rows = stmt.query_map(params![t.id], |r| r.get::<_, String>(0))?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })?;
            for rel in t_versions {
                let projected = if t.layout == "compact" {
                    "SakuCompact".to_string()
                } else {
                    last_path_segment(&rel).to_string()
                };
                occupied.insert(projected.to_lowercase());
            }
            if t.layout == "compact" {
                occupied.insert("sakucompact".to_string());
            }
            if let Ok(rd) = std::fs::read_dir(scanner::extend_path(&game_dir)) {
                for entry in rd.flatten() {
                    let n = entry.file_name().to_string_lossy().to_string();
                    if scanner::is_archive_staging_dir(&n) {
                        continue;
                    }
                    occupied.insert(n.to_lowercase());
                }
            }
            (true, Some(t.id), t.relative_path.clone(), occupied)
        }
        None => (false, None, game_dir_name.clone(), HashSet::new()),
    };

    let mut versions = Vec::with_capacity(src_versions.len());
    for (vid, old_rel, old_label) in src_versions {
        let old_dir = last_path_segment(&old_rel).to_string();
        let base = if src_compact {
            "SakuCompact".to_string()
        } else {
            old_dir.clone()
        };
        let new_dir = if is_merge {
            unique_archive_dir_name(&base, &mut occupied)
        } else {
            base
        };
        let new_version_rel = format!("{target_game_rel}/{new_dir}");
        let renamed = src_compact || new_dir != old_dir;
        let new_version_label = if renamed {
            new_dir.clone()
        } else {
            old_label
        };
        versions.push(ArchiveVersionPlacement {
            version_id: vid,
            new_version_rel,
            new_dir_name: new_dir,
            new_version_label,
            source_staging_subdir: if src_compact { None } else { Some(old_dir) },
        });
    }

    Ok(ArchivePlacement {
        target_repo_id,
        source_is_compact: src_compact,
        target_game_id,
        target_game_rel,
        is_merge,
        versions,
    })
}

/// v0.8.0：把目标 HDD 仓库中的紧凑型游戏就地升格为 `standard` + `SakuCompact/`。
/// 已是标准型则幂等返回。
pub fn promote_compact_target_game(db: &Db, target_game_id: i64) -> AppResult<()> {
    let game = db.with(|conn| load_archive_game_row(conn, target_game_id))?;
    if game.layout != "compact" {
        return Ok(());
    }
    let repo_root = reachable_repo_root(db, game.repository_id)?
        .ok_or(AppError::RepositoryUnreachable)?;
    let repo_root_path = PathBuf::from(&repo_root);
    let game_dir = join_rel(&repo_root_path, &game.relative_path);
    if !game_dir.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "目标游戏目录不存在，无法升格：{}",
            game_dir.display()
        )));
    }
    let new_dir = game_dir.join("SakuCompact");
    if scanner::extend_path(&new_dir).exists() {
        return Err(AppError::InvalidInput(
            "目标紧凑型档案已存在 SakuCompact 目录，无法自动升格".into(),
        ));
    }

    let mut entries: Vec<(PathBuf, String)> = Vec::new();
    for entry in std::fs::read_dir(scanner::extend_path(&game_dir))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if scanner::is_archive_staging_dir(&name) || archive_names_equal(&name, "SakuCompact") {
            continue;
        }
        entries.push((entry.path(), name));
    }
    std::fs::create_dir_all(scanner::extend_path(&new_dir))?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut move_err: Option<std::io::Error> = None;
    for (src, name) in &entries {
        let dst = new_dir.join(name);
        match std::fs::rename(scanner::extend_path(src), scanner::extend_path(&dst)) {
            Ok(()) => moved.push((src.clone(), dst)),
            Err(e) => {
                move_err = Some(e);
                break;
            }
        }
    }
    if let Some(e) = move_err {
        for (src, dst) in moved.iter().rev() {
            let _ = std::fs::rename(scanner::extend_path(dst), scanner::extend_path(src));
        }
        let _ = std::fs::remove_dir(scanner::extend_path(&new_dir));
        return Err(AppError::Io(e));
    }

    let new_version_abs = new_dir.to_string_lossy().to_string();
    let new_rel = format!("{}/SakuCompact", game.relative_path);
    let db_res = db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let now = Db::now();
        let mut ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM game_versions WHERE game_id=?1 AND relative_path=?2",
            )?;
            let it = stmt.query_map(params![target_game_id, game.relative_path], |r| {
                r.get::<_, i64>(0)
            })?;
            it.filter_map(|r| r.ok()).collect()
        };
        if ids.is_empty() {
            let mut stmt = tx.prepare("SELECT id FROM game_versions WHERE game_id=?1")?;
            let it = stmt.query_map(params![target_game_id], |r| r.get::<_, i64>(0))?;
            let all: Vec<i64> = it.filter_map(|r| r.ok()).collect();
            if all.len() == 1 {
                ids = all;
            }
        }
        for vid in ids {
            tx.execute(
                "UPDATE game_versions SET relative_path=?1, version_label='SakuCompact',
                    last_known_path=?2, updated_at=?3 WHERE id=?4",
                params![new_rel, new_version_abs, now, vid],
            )?;
        }
        tx.execute(
            "UPDATE games SET layout='standard', updated_at=?1 WHERE id=?2",
            params![now, target_game_id],
        )?;
        tx.commit()?;
        Ok(())
    });
    if let Err(e) = db_res {
        for (src, dst) in moved.iter().rev() {
            let _ = std::fs::rename(scanner::extend_path(dst), scanner::extend_path(src));
        }
        let _ = std::fs::remove_dir(scanner::extend_path(&new_dir));
        return Err(e);
    }
    Ok(())
}

struct AnchorRewriteUndo {
    path: PathBuf,
    old_bytes: Vec<u8>,
}

fn rewrite_merged_anchors(
    target_root: &Path,
    target_game_uuid: &str,
    placement: &ArchivePlacement,
) -> AppResult<(HashMap<i64, String>, Vec<AnchorRewriteUndo>)> {
    let mut hashes = HashMap::new();
    let mut undo = Vec::new();
    for pv in &placement.versions {
        let vroot = join_rel(target_root, &pv.new_version_rel);
        let apath = anchor::anchor_path(&vroot);
        let Some(mut a) = anchor::read_anchor(&apath) else {
            continue;
        };
        let old_bytes = std::fs::read(scanner::extend_path(&apath))?;
        let changed = a.game_uuid != target_game_uuid;
        if changed {
            a.game_uuid = target_game_uuid.to_string();
            anchor::write_anchor(&apath, &a)?;
        }
        let new_bytes = std::fs::read(scanner::extend_path(&apath)).unwrap_or_default();
        hashes.insert(pv.version_id, anchor::hash_bytes(&new_bytes));
        if changed {
            undo.push(AnchorRewriteUndo {
                path: apath,
                old_bytes,
            });
        }
    }
    Ok((hashes, undo))
}

fn restore_anchor_undo(undo: &[AnchorRewriteUndo]) {
    for u in undo.iter().rev() {
        if let Some(parent) = u.path.parent() {
            let _ = std::fs::create_dir_all(scanner::extend_path(parent));
        }
        let _ = std::fs::write(scanner::extend_path(&u.path), &u.old_bytes);
    }
}

fn archive_move_map(moves: &[(String, String)]) -> HashMap<String, String> {
    moves
        .iter()
        .map(|(old, new)| (metadata::normalize_media_path_key(old), new.clone()))
        .collect()
}

fn archive_rewrite_path(
    path: &str,
    moves: &HashMap<String, String>,
    src_repo_id: i64,
    dst_repo_id: i64,
    uuid_map: Option<(&str, &str)>,
) -> String {
    if let Some(new) = moves.get(&metadata::normalize_media_path_key(path)) {
        return new.clone();
    }
    metadata::rewrite_saku_meta_path_prefix(path, src_repo_id, dst_repo_id, uuid_map)
}

/// 入库提交：迁移 SakuMeta（含重名归并的数据合并）并在单事务内切换 DB 归属。
/// 返回最终的游戏档案 ID（无冲突 = 原源游戏 ID；重名归并 = 目标游戏 ID）。
pub fn commit_archive_to_db_and_meta(
    db: &Db,
    source_game_id: i64,
    target_repo_id: i64,
    placement: &ArchivePlacement,
) -> AppResult<i64> {
    let meta_root = metadata::saku_meta_root()?;
    commit_archive_to_db_and_meta_in(db, source_game_id, target_repo_id, placement, &meta_root)
}

pub(crate) fn commit_archive_to_db_and_meta_in(
    db: &Db,
    source_game_id: i64,
    target_repo_id: i64,
    placement: &ArchivePlacement,
    meta_root: &Path,
) -> AppResult<i64> {
    if placement.target_repo_id != target_repo_id {
        return Err(AppError::InvalidInput(
            "入库落位计划与目标仓库不一致".into(),
        ));
    }
    let src = db.with(|conn| load_archive_game_row(conn, source_game_id))?;
    let src_repo_id = src.repository_id;
    if src_repo_id == target_repo_id {
        return Err(AppError::InvalidInput(
            "源仓库与目标仓库相同，无法入库".into(),
        ));
    }
    if placement.source_is_compact != (src.layout == "compact") {
        return Err(AppError::InvalidInput(
            "入库落位计划与源游戏布局不一致".into(),
        ));
    }
    let target_root = reachable_repo_root(db, target_repo_id)?
        .ok_or(AppError::RepositoryUnreachable)?;
    let target_root_path = PathBuf::from(&target_root);

    // 计划必须覆盖源游戏全部版本
    let src_version_ids: HashSet<i64> = archive_version_ids(db, source_game_id)?
        .into_iter()
        .collect();
    let planned_ids: HashSet<i64> = placement.versions.iter().map(|v| v.version_id).collect();
    if src_version_ids != planned_ids {
        return Err(AppError::InvalidInput(
            "入库落位计划未覆盖全部源版本".into(),
        ));
    }

    let target_game = match placement.target_game_id {
        Some(tid) => {
            let t = db.with(|conn| load_archive_game_row(conn, tid))?;
            if t.repository_id != target_repo_id {
                return Err(AppError::InvalidInput("目标游戏不属于目标仓库".into()));
            }
            if t.layout != "standard" {
                return Err(AppError::InvalidInput(
                    "目标同名游戏尚未完成紧凑型升格，无法归并".into(),
                ));
            }
            if t.relative_path != placement.target_game_rel {
                return Err(AppError::InvalidInput(
                    "入库落位计划与目标游戏路径不一致".into(),
                ));
            }
            Some(t)
        }
        None => None,
    };
    if placement.is_merge != target_game.is_some() {
        return Err(AppError::InvalidInput("入库落位计划的重名标记不一致".into()));
    }
    let target_is_merge = target_game.is_some();
    let final_game_id = target_game.as_ref().map(|t| t.id).unwrap_or(source_game_id);
    let target_game_rel = placement.target_game_rel.clone();

    let src_meta = db.with(|conn| metadata::load_game_metadata(conn, source_game_id))?;
    let mut src_notes = db.with(|conn| load_user_notes(conn, source_game_id))?;
    let target_meta = match &target_game {
        Some(t) => db.with(|conn| metadata::load_game_metadata(conn, t.id))?,
        None => None,
    };
    let target_notes = match &target_game {
        Some(t) => db.with(|conn| load_user_notes(conn, t.id))?,
        None => Vec::new(),
    };

    let mut moved_files: Vec<(String, String)> = Vec::new();
    let mut anchor_undo: Vec<AnchorRewriteUndo> = Vec::new();
    let mut anchor_hashes: HashMap<i64, String> = HashMap::new();
    let mut metadata_to_save: Option<GameMetadata> = None;
    let final_cover_path: Option<String>;
    let final_user_notes_json: String;

    if target_game.is_none() {
        // ---------- 无重名冲突：整游戏换仓库（game_uuid 不变） ----------
        let moves = metadata::migrate_game_meta_repo_in(
            meta_root,
            src_repo_id,
            target_repo_id,
            &src.game_uuid,
        )?;
        moved_files.extend(moves);
        let move_map = archive_move_map(&moved_files);
        let rewrite = |p: &str| {
            archive_rewrite_path(p, &move_map, src_repo_id, target_repo_id, None)
        };
        if let Some(mut meta) = src_meta.clone() {
            metadata::rewrite_game_metadata_paths(&mut meta, &rewrite);
            metadata_to_save = Some(meta);
        }
        final_cover_path = opt_non_empty(&src.cover_path).map(rewrite);
        metadata::rewrite_detail_section_paths(&mut src_notes, &rewrite);
        final_user_notes_json = serde_json::to_string(&src_notes).unwrap_or_else(|_| "[]".into());
    } else {
        // ---------- 重名归并：合并到目标游戏（珱垣拍板选 A） ----------
        let target = target_game.as_ref().expect("target exists");
        let src_uuid = src.game_uuid.clone();
        let target_uuid = target.game_uuid.clone();
        let uuid_map = Some((src_uuid.as_str(), target_uuid.as_str()));

        let carry_meta = target_meta.is_none() && src_meta.is_some();
        let carry_cover = opt_non_empty(&target.cover_path).is_none()
            && opt_non_empty(&src.cover_path).is_some();

        let mut online_moves: Vec<(String, String)> = Vec::new();
        if carry_meta || carry_cover {
            online_moves = metadata::migrate_game_meta_between_in(
                meta_root,
                src_repo_id,
                src_uuid.as_str(),
                target_repo_id,
                target_uuid.as_str(),
            )?;
            moved_files.extend(online_moves.iter().cloned());
        }
        let online_map = archive_move_map(&online_moves);
        if carry_meta {
            if let Some(mut meta) = src_meta.clone() {
                meta.game_id = final_game_id;
                let rewrite = |p: &str| {
                    archive_rewrite_path(p, &online_map, src_repo_id, target_repo_id, uuid_map)
                };
                metadata::rewrite_game_metadata_paths(&mut meta, &rewrite);
                metadata_to_save = Some(meta);
            }
        } else if let (Some(mut t_meta), Some(s_meta)) = (target_meta.clone(), src_meta.clone()) {
            // 双方都有元数据时，去重合并更新日志（并把新条目引用的本地配图迁入目标目录）
            let added_indices =
                metadata::merge_changelog_dedup(&mut t_meta.changelog, &s_meta.changelog);
            if !added_indices.is_empty() {
                let target_chg_dir = meta_root
                    .join(target_repo_id.to_string())
                    .join(&target_uuid)
                    .join("changelog_images");
                for idx in added_indices {
                    if let Some(ch) = t_meta.changelog.get_mut(idx) {
                        for im in &mut ch.images {
                            let Some(src_local) = im.local_path.clone() else {
                                continue;
                            };
                            let src_p = PathBuf::from(&src_local);
                            if !src_p.exists() {
                                im.local_path = None;
                                continue;
                            }
                            let file_name = src_p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| format!("m_{}_{}", uuid::Uuid::new_v4(), n))
                                .unwrap_or_else(|| format!("m_{}.jpg", uuid::Uuid::new_v4()));
                            let dst_p = target_chg_dir.join(file_name);
                            if let Some(parent) = dst_p.parent() {
                                std::fs::create_dir_all(crate::scanner::extend_path(parent))?;
                            }
                            if std::fs::rename(
                                crate::scanner::extend_path(&src_p),
                                crate::scanner::extend_path(&dst_p),
                            )
                            .is_err()
                            {
                                std::fs::copy(
                                    crate::scanner::extend_path(&src_p),
                                    crate::scanner::extend_path(&dst_p),
                                )?;
                                let _ = std::fs::remove_file(crate::scanner::extend_path(&src_p));
                            }
                            let dst_str = dst_p.to_string_lossy().to_string();
                            moved_files.push((src_local, dst_str.clone()));
                            im.local_path = Some(dst_str);
                        }
                    }
                }
                t_meta.updated_at = Db::now();
                metadata_to_save = Some(t_meta);
            }
        }
        final_cover_path = match (
            opt_non_empty(&target.cover_path),
            opt_non_empty(&src.cover_path),
        ) {
            (Some(p), _) => Some(p.to_string()),
            (None, Some(p)) => Some(archive_rewrite_path(
                p,
                &online_map,
                src_repo_id,
                target_repo_id,
                uuid_map,
            )),
            (None, None) => None,
        };

        let mut note_moves: Vec<(String, String)> = Vec::new();
        if !src_notes.is_empty() {
            note_moves = metadata::migrate_user_notes_between_in(
                meta_root,
                src_repo_id,
                src_uuid.as_str(),
                target_repo_id,
                target_uuid.as_str(),
            )?;
            moved_files.extend(note_moves.iter().cloned());
        }
        let note_map = archive_move_map(&note_moves);
        let note_rewrite = |p: &str| {
            archive_rewrite_path(p, &note_map, src_repo_id, target_repo_id, uuid_map)
        };
        metadata::rewrite_detail_section_paths(&mut src_notes, &note_rewrite);
        let mut merged_notes = target_notes.clone();
        if merged_notes.is_empty() {
            merged_notes = src_notes;
        } else {
            merged_notes.extend(src_notes);
        }
        final_user_notes_json =
            serde_json::to_string(&merged_notes).unwrap_or_else(|_| "[]".into());

        let (hashes, undo) =
            rewrite_merged_anchors(&target_root_path, &target_uuid, placement)?;
        anchor_hashes = hashes;
        anchor_undo = undo;
    }

    let mut stale_meta_uuids: Vec<String> = Vec::new();
    let db_res = db.with_mut(|conn| {
        let tx = conn.transaction()?;
        let now = Db::now();
        if !target_is_merge {
            // 无冲突迁入：清掉目标仓库里可自动清理的失效同名空壳（含其 missing 版本），
            // 避免 `UNIQUE(repository_id, relative_path)` 冲突；带用户数据时返回 Err 中止事务。
            stale_meta_uuids =
                delete_cleanable_stale_target_games(&tx, target_repo_id, &target_game_rel)?;
        }
        for pv in &placement.versions {
            let last_known = join_rel(&target_root_path, &pv.new_version_rel)
                .to_string_lossy()
                .to_string();
            match anchor_hashes.get(&pv.version_id) {
                Some(hash) => {
                    tx.execute(
                        "UPDATE game_versions SET game_id=?1, relative_path=?2, version_label=?3,
                            last_known_path=?4, anchor_hash=?5, updated_at=?6 WHERE id=?7",
                        params![
                            final_game_id,
                            pv.new_version_rel,
                            pv.new_version_label,
                            last_known,
                            hash,
                            now,
                            pv.version_id
                        ],
                    )?;
                }
                None => {
                    tx.execute(
                        "UPDATE game_versions SET game_id=?1, relative_path=?2, version_label=?3,
                            last_known_path=?4, updated_at=?5 WHERE id=?6",
                        params![
                            final_game_id,
                            pv.new_version_rel,
                            pv.new_version_label,
                            last_known,
                            now,
                            pv.version_id
                        ],
                    )?;
                }
            }
        }
        if let Some(meta) = &metadata_to_save {
            metadata::save_game_metadata_row(&tx, meta)?;
        }
        let notes_json = final_user_notes_json.clone();
        if !target_is_merge {
            tx.execute(
                "UPDATE games SET repository_id=?1, relative_path=?2, layout='standard',
                    cover_path=?3, user_notes_json=?4, updated_at=?5,
                    size_bytes=COALESCE((SELECT SUM(size_bytes) FROM game_versions WHERE game_id=?6), 0)
                 WHERE id=?6",
                params![
                    target_repo_id,
                    target_game_rel,
                    final_cover_path,
                    notes_json,
                    now,
                    source_game_id
                ],
            )?;
        } else {
            let target_id = final_game_id;
            tx.execute(
                "INSERT OR IGNORE INTO collection_games(collection_id, game_id, added_at)
                 SELECT collection_id, ?1, added_at FROM collection_games WHERE game_id=?2",
                params![target_id, source_game_id],
            )?;
            tx.execute(
                "DELETE FROM collection_games WHERE game_id=?1",
                params![source_game_id],
            )?;
            tx.execute(
                "UPDATE transfer_tasks SET game_id=?1 WHERE game_id=?2",
                params![target_id, source_game_id],
            )?;
            let selected = target_game
                .as_ref()
                .and_then(|t| t.selected_version_id)
                .or(src.selected_version_id)
                .or_else(|| placement.versions.first().map(|v| v.version_id));
            tx.execute(
                "UPDATE games SET layout='standard', cover_path=?1, user_notes_json=?2,
                    selected_version_id=?3, updated_at=?4,
                    size_bytes=COALESCE((SELECT SUM(size_bytes) FROM game_versions WHERE game_id=?5), 0)
                 WHERE id=?5",
                params![final_cover_path, notes_json, selected, now, target_id],
            )?;
            tx.execute("DELETE FROM games WHERE id=?1", params![source_game_id])?;
        }
        tx.commit()?;
        Ok(())
    });

    match db_res {
        Ok(()) => {
            if target_is_merge {
                metadata::cleanup_game_meta_in(meta_root, src_repo_id, &src.game_uuid);
                metadata::cleanup_game_user_notes_in(meta_root, src_repo_id, &src.game_uuid);
            } else {
                for uuid in &stale_meta_uuids {
                    metadata::cleanup_game_meta_in(meta_root, target_repo_id, uuid);
                    metadata::cleanup_game_user_notes_in(meta_root, target_repo_id, uuid);
                }
            }
            Ok(final_game_id)
        }
        Err(e) => {
            metadata::rollback_tree_moves(&moved_files);
            restore_anchor_undo(&anchor_undo);
            Err(e)
        }
    }
}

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

    #[test]
    fn handle_hdd_cache_dir_missing_1c_branches() {
        let (db, dir) = temp_db("1c_missing");
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO repositories(id,name,relative_root,created_at,cache_slot)
                   VALUES(1,'R','',datetime('now'),1);
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                     status,created_at,updated_at)
                   VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                     game_type,size_bytes,source,status,created_at,updated_at)
                   VALUES(1,1,'G/V1','V1','V1','folder',0,'scan','ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                     game_type,size_bytes,source,status,created_at,updated_at,user_path)
                   VALUES(2,1,'G/V2','V2','V2','folder',0,'scan','ok','x','x','C:/Saves/G');
                 INSERT INTO cache_entries(repository_id,game_id,version_id,repo_no,dest_rel,
                     size_bytes,file_count,status,created_at)
                   VALUES(1,1,1,'R01','R01/G/V1',0,0,'ok','x'),
                         (1,1,2,'R01','R01/G/V2',0,0,'ok','x');",
            )?;
            Ok(())
        })
        .unwrap();

        // 版本 1 未配置 user_path → 重置为未缓存（删除 cache_entries）
        let (reset1, err1) = handle_hdd_cache_dir_missing_db(&db, 1);
        assert!(reset1);
        assert!(matches!(err1, AppError::LaunchFailed(ref m) if m.contains("已重置为未缓存状态")));
        assert!(!cache::is_cached(&db, 1).unwrap());

        // 版本 2 已配置 user_path → 不自动重置，引导点「移出」
        let (reset2, err2) = handle_hdd_cache_dir_missing_db(&db, 2);
        assert!(!reset2);
        assert!(matches!(err2, AppError::LaunchFailed(ref m) if m.contains("移出")));
        assert!(cache::is_cached(&db, 2).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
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

    // ---- v0.7.0 夹具：按仓库存储类型 / 缓存池目录搭建可测场景 ----

    /// 共享 `Arc<Db>`（`PlayMonitor` 需要持有同一份库），返回 `(db, 临时目录)`
    fn temp_db_shared(tag: &str) -> (Arc<Db>, PathBuf) {
        let (db, dir) = temp_db(tag);
        (Arc::new(db), dir)
    }

    /// 建一个仓库（可指定 `storage_type` 与盘符定位项），返回 `repository_id`
    fn seed_repository(db: &Db, storage_type: &str, drive_path: &str) -> i64 {
        db.with(|c| -> AppResult<i64> {
            c.execute(
                "INSERT INTO repositories(name, relative_root, created_at, storage_type, is_offline)
                 VALUES('r', 'Game', 'now', ?1, 0)",
                params![storage_type],
            )?;
            let repo_id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO repository_locators(repository_id, kind, path_template)
                 VALUES(?1, 'drive', ?2)",
                params![repo_id, drive_path],
            )?;
            Ok(repo_id)
        })
        .expect("seed repository")
    }

    /// 在指定仓库下建「档案 + 版本 + 选中启动项」，返回 `(game_id, version_id)`
    fn seed_game_in_repo(
        db: &Db,
        repo_id: i64,
        game_rel: &str,
        version_rel: &str,
        game_type: &str,
        version_status: &str,
    ) -> (i64, i64) {
        db.with(|c| -> AppResult<(i64, i64)> {
            c.execute(
                "INSERT INTO games(repository_id, relative_path, layout, display_name, created_at, updated_at)
                 VALUES(?1, ?2, 'standard', '示例档案', 'now', 'now')",
                params![repo_id, game_rel],
            )?;
            let game_id = c.last_insert_rowid();
            let version_id = insert_version_row(c, game_id, version_rel, game_type, version_status)?;
            c.execute(
                "UPDATE games SET selected_version_id=?1 WHERE id=?2",
                params![version_id, game_id],
            )?;
            c.execute(
                "INSERT INTO game_version_executables(
                    version_id, relative_path, file_name, size_bytes, is_selected, source, created_at)
                 VALUES(?1, ?2, ?3, 0, 1, 'scan', 'now')",
                params![version_id, format!("{version_rel}/game.exe"), "game.exe"],
            )?;
            Ok((game_id, version_id))
        })
        .expect("seed game in repo")
    }

    /// 往已有档案下再塞一个版本（返回 `version_id`）
    fn seed_version(db: &Db, game_id: i64, version_rel: &str, version_status: &str) -> i64 {
        db.with(|c| insert_version_row(c, game_id, version_rel, "folder", version_status))
            .expect("seed version")
    }

    fn insert_version_row(
        c: &Connection,
        game_id: i64,
        version_rel: &str,
        game_type: &str,
        version_status: &str,
    ) -> AppResult<i64> {
        c.execute(
            "INSERT INTO game_versions(
                game_id, relative_path, version_label, display_name, game_type, status,
                created_at, updated_at)
             VALUES(?1, ?2, 'v1', 'v1', ?3, ?4, 'now', 'now')",
            params![game_id, version_rel, game_type, version_status],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// 插一条活跃搬运任务（用于「在途任务」拦截口径）
    fn insert_active_task(db: &Db, repo_id: i64, game_id: i64, version_id: i64, status: &str) {
        db.with(|c| -> AppResult<()> {
            c.execute(
                "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                    dest_rel, total_bytes, total_files, concurrency, direction, stage, status,
                    created_at, updated_at)
                 VALUES(?1,?2,?3,'R01','GameA/v1','R01/GameA/v1',1,1,4,'pull',NULL,?4,'now','now')",
                params![repo_id, game_id, version_id, status],
            )?;
            Ok(())
        })
        .expect("insert active task");
    }

    /// 在缓存池里造出该版本的目录与文件（模拟已缓存落盘）
    fn write_pool_copy(pool: &Path, dest_rel: &str) {
        let dir = cache::join_rel(pool, dest_rel);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("game.exe"), b"pool").unwrap();
    }

    // ---- v0.7.0：SSD 仓库原地启动（无缓存池） ----

    #[test]
    fn ssd_launch_target_resolves_without_cache_pool() {
        let (db, dir) = temp_db("ssd_launch");
        let repo_root = dir.join("repo");
        let version_dir = repo_root.join("GameA").join("v1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(version_dir.join("game.exe"), b"src").unwrap();

        let repo_id = seed_repository(&db, "ssd", &repo_root.to_string_lossy());
        let (_game_id, version_id) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");

        // 纯 SSD：库里完全没有缓存池配置，且相关读取不报错
        assert!(cache::load_config(&db).unwrap().root.is_none());
        assert!(matches!(
            cache::pool_root(&db),
            Err(AppError::CacheNotConfigured)
        ));
        assert!(cache::usage(&db).is_ok(), "无缓存池时容量读取不得报错");
        assert!(
            cache::reconcile(&db).is_ok(),
            "无缓存池时启动对账不得报错"
        );

        let target = db
            .with(|conn| {
                resolve_ssd_launch_target(
                    conn,
                    version_id,
                    "GameA/v1/game.exe",
                    Some(repo_root.as_path()),
                )
            })
            .expect("SSD 原地解析不得依赖缓存池");
        assert_eq!(target.version_root, version_dir);
        assert_eq!(target.exe_abs, version_dir.join("game.exe"));
        assert!(target.exe_abs.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssd_launch_rejects_offline_missing_and_archive() {
        let (db, dir) = temp_db("ssd_guard");
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let repo_id = seed_repository(&db, "ssd", &repo_root.to_string_lossy());

        let (_g1, vid_ok) = seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");
        let (_g2, vid_missing) =
            seed_game_in_repo(&db, repo_id, "GameB", "GameB/v1", "folder", "missing");
        let (_g3, vid_archive) =
            seed_game_in_repo(&db, repo_id, "GameC", "GameC/v1", "archive", "ok");

        // 仓库离线 / 不可达 → 仓库未连接
        let err = db
            .with(|conn| resolve_ssd_launch_target(conn, vid_ok, "GameA/v1/game.exe", None))
            .unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m) if m == "仓库未连接"),
            "离线应报「仓库未连接」，实际: {err}"
        );

        // 版本目录缺失 → 版本目录已缺失
        let err = db
            .with(|conn| {
                resolve_ssd_launch_target(
                    conn,
                    vid_missing,
                    "GameB/v1/game.exe",
                    Some(repo_root.as_path()),
                )
            })
            .unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m) if m == "版本目录已缺失"),
            "缺失版本应报「版本目录已缺失」，实际: {err}"
        );

        // 压缩包形态 → 未就绪
        let err = db
            .with(|conn| {
                resolve_ssd_launch_target(
                    conn,
                    vid_archive,
                    "GameC/v1/game.exe",
                    Some(repo_root.as_path()),
                )
            })
            .unwrap_err();
        assert!(matches!(err, AppError::ArchiveUnsupported));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.7.0 v2：Steam 启动 AppID 解析（版本覆写 > 元数据 workno > 缺失报错） ----

    #[test]
    fn steam_appid_priority_version_then_metadata_then_error() {
        // 版本覆写优先（trim 后使用）
        assert_eq!(
            pick_steam_appid(Some(" 1234567 "), Some("7654321")).unwrap(),
            "1234567"
        );
        // 版本未填 → 元数据 workno 兜底
        assert_eq!(pick_steam_appid(Some("   "), Some("7654321")).unwrap(), "7654321");
        assert_eq!(pick_steam_appid(None, Some("7654321")).unwrap(), "7654321");
        // 元数据 workno 非纯数字（如同人站编号 RJ123456）→ 视为缺失
        let err = pick_steam_appid(None, Some("RJ123456")).unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m) if m.contains("未配置 Steam AppID")),
            "非数字 workno 不得当作 AppID：{err}"
        );
        // 全都缺 → 明确提示去填写或抓取元数据
        let err = pick_steam_appid(None, None).unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m)
                if m == "未配置 Steam AppID，请先在插件配置中填写或抓取 Steam 元数据"),
            "{err}"
        );
        // 版本覆写非纯数字 → 直接报填写错误，不静默回退元数据
        let err = pick_steam_appid(Some("app-42"), Some("7654321")).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("必须为纯数字")),
            "{err}"
        );
        // 版本覆写支持直接粘贴 Steam 商店链接（与元数据抓取口径一致）
        assert_eq!(
            pick_steam_appid(Some("https://store.steampowered.com/app/1950450/"), None).unwrap(),
            "1950450"
        );
        // 3 位数字不算 AppID
        let err = pick_steam_appid(None, Some("123")).unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m) if m.contains("未配置 Steam AppID")),
            "{err}"
        );
    }

    #[test]
    fn hdd_launch_target_requires_cached_entry() {
        let (db, dir) = temp_db("hdd_launch");
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let pool = dir.join("pool");
        std::fs::create_dir_all(&pool).unwrap();
        let repo_id = seed_repository(&db, "hdd", &repo_root.to_string_lossy());
        let (game_id, version_id) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");

        // 未缓存 → 保持既有「请先搬运」提示
        let err = db
            .with(|conn| resolve_hdd_launch_target(conn, version_id, "GameA/v1/game.exe", &pool))
            .unwrap_err();
        assert!(
            matches!(err, AppError::LaunchFailed(ref m) if m == "该版本尚未缓存，请先搬运"),
            "未缓存提示应保持原样，实际: {err}"
        );

        // 已缓存 → 从池内落点解析
        let dest_rel = "R01/GameA/v1";
        insert_cache(&db, repo_id, game_id, version_id, dest_rel, "ok");
        write_pool_copy(&pool, dest_rel);
        let target = db
            .with(|conn| resolve_hdd_launch_target(conn, version_id, "GameA/v1/game.exe", &pool))
            .unwrap();
        assert_eq!(target.version_root, cache::join_rel(&pool, dest_rel));
        assert_eq!(
            target.exe_abs,
            cache::join_rel(&pool, dest_rel).join("game.exe")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssd_scan_archive_and_anchor_work_without_cache_pool() {
        // v0.7.0 步骤 3：纯 SSD 无缓存池时，扫描 → 建档 → 锚点写入 → 列表读取全链路可用
        let (db, dir) = temp_db("ssd_scan");
        let repo_root = dir.join("repo");
        let game_dir = repo_root.join("G001");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(game_dir.join("game.exe"), b"x").unwrap();

        assert!(
            cache::load_config(&db).unwrap().root.is_none(),
            "本用例不得配置缓存池"
        );
        let repo_id = seed_repository(&db, "ssd", &repo_root.to_string_lossy());

        let cfg = ScanConfig::default();
        let ctl = ScanControl::new();
        let report = scanner::scan_repository(&repo_root, &cfg, &ctl, 0, |_| {}).report;
        assert_eq!(report.games.len(), 1);
        store::apply_report(&db, repo_id, &report.games, true).expect("建档不得依赖缓存池");
        let anchor_report =
            anchor::sync_repository(&db, &repo_root, repo_id).expect("锚点同步不得依赖缓存池");
        assert_eq!(anchor_report.failed, 0);

        // 锚点目录已落盘（SakuAlter/.SakuAnchor.json）
        assert!(
            anchor::anchor_path(&game_dir).exists(),
            "纯 SSD 扫描后应写入 .SakuAnchor.json"
        );

        // 档案列表读取（GAME_ROW_SQL 不涉及缓存池）且能读到仓库类型
        let games: Vec<GameRow> = db
            .with(|conn| {
                let sql = format!("{GAME_ROW_SQL} WHERE g.status='ok'");
                let mut stmt = conn.prepare(&sql)?;
                let rows: Vec<GameRow> = stmt
                    .query_map([], map_game_row)?
                    .filter_map(|r| r.ok())
                    .collect();
                Ok(rows)
            })
            .unwrap();
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].repo_storage_type, "ssd");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.7.0：SSD 仓库的缓存池操作防御 ----

    #[test]
    fn cache_ops_rejected_for_ssd_repository() {
        let (db, dir) = temp_db("ssd_cacheops");
        let repo_ssd = seed_repository(&db, "ssd", r"Q:\not-exists\ssd");
        let (_g1, ssd_vid) = seed_game_in_repo(&db, repo_ssd, "GameA", "GameA/v1", "folder", "ok");
        let repo_hdd = seed_repository(&db, "hdd", r"Q:\not-exists\hdd");
        let (_g2, hdd_vid) = seed_game_in_repo(&db, repo_hdd, "GameB", "GameB/v1", "folder", "ok");

        // VersionMeta 同步读取仓库类型
        assert_eq!(
            cache::load_version_meta(&db, ssd_vid).unwrap().storage_type,
            "ssd"
        );
        assert_eq!(
            cache::load_version_meta(&db, hdd_vid).unwrap().storage_type,
            "hdd"
        );

        assert!(
            ensure_cache_ops_allowed(&db, hdd_vid).is_ok(),
            "HDD 仓库照常允许"
        );
        let err = ensure_cache_ops_allowed(&db, ssd_vid).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m == "SSD 仓库直接原地启动，无需缓存池操作"),
            "SSD 仓库应拒绝缓存池操作，实际: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.7.0：仓库类型切换硬约束 ----

    #[test]
    fn storage_type_switch_blocked_by_cache_task_or_play() {
        let (db, dir) = temp_db("switch_guard");
        let repo_id = seed_repository(&db, "hdd", r"Q:\not-exists\repo");
        let (game_id, version_id) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");

        // 干净仓库 → 允许切换
        assert!(ensure_storage_type_switchable(&db, repo_id, |_| false).is_ok());

        // 存在已缓存版本 → 拒绝
        insert_cache(&db, repo_id, game_id, version_id, "R01/GameA/v1", "ok");
        let err = ensure_storage_type_switchable(&db, repo_id, |_| false).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("已缓存版本")),
            "已缓存版本应拒绝切换，实际: {err}"
        );
        db.with(|c| {
            c.execute("DELETE FROM cache_entries", [])?;
            Ok(())
        })
        .unwrap();

        // 存在在途任务 → 拒绝
        insert_active_task(&db, repo_id, game_id, version_id, "queued");
        let err = ensure_storage_type_switchable(&db, repo_id, |_| false).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("进行中的任务")),
            "在途任务应拒绝切换，实际: {err}"
        );
        db.with(|c| {
            c.execute("DELETE FROM transfer_tasks", [])?;
            Ok(())
        })
        .unwrap();

        // 运行中游戏 → 拒绝（回调注入判活）
        let err =
            ensure_storage_type_switchable(&db, repo_id, |vid| vid == version_id).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("运行中的游戏")),
            "运行中游戏应拒绝切换，实际: {err}"
        );
        assert!(ensure_storage_type_switchable(&db, repo_id, |_| false).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.7.0：删档 / 删版本的缓存联动与拦截 ----

    #[test]
    fn delete_version_cleans_pool_copy_and_keeps_source() {
        let (db, dir) = temp_db_shared("del_version_cache");
        let play = PlayMonitor::new(Arc::clone(&db));
        let repo_root = dir.join("repo");
        let source_dir = repo_root.join("GameA").join("v1");
        std::fs::create_dir_all(source_dir.join("SakuAlter")).unwrap();
        std::fs::write(source_dir.join("game.exe"), b"src").unwrap();
        std::fs::write(source_dir.join("SakuAlter").join("anchor.json"), b"{}").unwrap();

        let repo_id = seed_repository(&db, "hdd", &repo_root.to_string_lossy());
        let (game_id, version_id) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");

        let pool = dir.join("pool");
        std::fs::create_dir_all(&pool).unwrap();
        db.set_setting("cache_pool_root", &pool.to_string_lossy())
            .unwrap();
        let dest_rel = "R01/GameA/v1";
        insert_cache(&db, repo_id, game_id, version_id, dest_rel, "ok");
        write_pool_copy(&pool, dest_rel);

        delete_version_impl(&db, &play, version_id).expect("删版本应成功");

        assert!(
            !cache::join_rel(&pool, dest_rel).exists(),
            "缓存池内副本应被联动清理"
        );
        assert!(source_dir.join("game.exe").exists(), "源文件不得被删除");
        assert!(
            source_dir.join("SakuAlter").join("anchor.json").exists(),
            "SakuAlter 不得被删除"
        );
        let left: i64 = db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 0, "版本行应被删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_game_cleans_all_pool_copies_and_keeps_sources() {
        let (db, dir) = temp_db_shared("del_game_cache");
        let play = PlayMonitor::new(Arc::clone(&db));
        let repo_root = dir.join("repo");
        let v1_dir = repo_root.join("GameA").join("v1");
        let v2_dir = repo_root.join("GameA").join("v2");
        for d in [&v1_dir, &v2_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("game.exe"), b"src").unwrap();
        }

        let repo_id = seed_repository(&db, "hdd", &repo_root.to_string_lossy());
        let (game_id, version1) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");
        let version2 = seed_version(&db, game_id, "GameA/v2", "ok");

        let pool = dir.join("pool");
        std::fs::create_dir_all(&pool).unwrap();
        db.set_setting("cache_pool_root", &pool.to_string_lossy())
            .unwrap();
        insert_cache(&db, repo_id, game_id, version1, "R01/GameA/v1", "ok");
        insert_cache(&db, repo_id, game_id, version2, "R01/GameA/v2", "ok");
        write_pool_copy(&pool, "R01/GameA/v1");
        write_pool_copy(&pool, "R01/GameA/v2");

        delete_game_impl(&db, &play, game_id).expect("删档案应成功");

        assert!(!cache::join_rel(&pool, "R01/GameA/v1").exists());
        assert!(!cache::join_rel(&pool, "R01/GameA/v2").exists());
        assert!(v1_dir.join("game.exe").exists(), "源文件不得被删除");
        assert!(v2_dir.join("game.exe").exists(), "源文件不得被删除");
        let left: i64 = db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 0, "档案行应被删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_blocked_while_playing_or_task_active() {
        let (db, dir) = temp_db_shared("del_block");
        let play = PlayMonitor::new(Arc::clone(&db));
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let repo_id = seed_repository(&db, "hdd", &repo_root.to_string_lossy());
        let (game_id, playing_vid) =
            seed_game_in_repo(&db, repo_id, "GameA", "GameA/v1", "folder", "ok");
        let task_vid = seed_version(&db, game_id, "GameA/v2", "ok");

        // 运行中 → 删版本 / 删档案都拒绝
        play.start(playing_vid, &repo_root);
        let err = delete_version_impl(&db, &play, playing_vid).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("正在运行")),
            "运行中应拒绝删版本，实际: {err}"
        );
        let err = delete_game_impl(&db, &play, game_id).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("正在运行")),
            "运行中应拒绝删档案，实际: {err}"
        );

        // 在途任务 → 删版本拒绝（另起一个未在玩版本的 queued 任务）
        insert_active_task(&db, repo_id, game_id, task_vid, "queued");
        let err = delete_version_impl(&db, &play, task_vid).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("正在运行")),
            "在途任务应拒绝删版本，实际: {err}"
        );

        // 数据未被删除
        let versions: i64 = db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(versions, 2, "被拦截时不得删除任何版本");
        let _ = std::fs::remove_dir_all(&dir);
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

    // ---- v0.7.0 v2：Git 版本更新检测 ----

    #[test]
    fn is_newer_version_compares_semver_tuples() {
        // 常规升级
        assert!(is_newer_version("0.6.0", "v0.7.0"));
        assert!(is_newer_version("0.6.0", "V0.7.0"));
        assert!(is_newer_version("0.6.0", "0.7.0"));
        assert!(is_newer_version("0.6.9", "0.7.0"));
        assert!(!is_newer_version("0.7.0", "0.7.0"));
        assert!(!is_newer_version("0.7.0", "v0.6.9"));
        // 数值比较而非字典序
        assert!(is_newer_version("0.9.0", "0.10.0"));
        assert!(!is_newer_version("0.10.0", "0.9.0"));
        // 预发布后缀按主版本比较：预发布不高于正式版
        assert!(is_newer_version("0.7.0", "0.7.1-beta.2"));
        assert!(!is_newer_version("0.7.0", "0.7.0-rc1"));
        // 缺失段按 0 处理
        assert!(is_newer_version("0.7", "0.7.1"));
        assert!(!is_newer_version("0.7.1", "0.7"));
        // 无法解析的一律不提示更新
        assert!(!is_newer_version("0.7.0", "latest"));
        assert!(!is_newer_version("", "0.7.0"));
        assert!(!is_newer_version("0.7.0", ""));
        assert!(!is_newer_version("0.7.x", "0.8.0"));
    }

    #[test]
    fn parse_latest_release_extracts_fields() {
        let raw = r###"{
            "tag_name": "v0.8.0",
            "html_url": "https://github.com/yeonalbus/SakuGame/releases/tag/v0.8.0",
            "body": "## 更新内容\n- 新增启动器插件",
            "published_at": "2026-02-01T10:00:00Z"
        }"###;
        let info = parse_latest_release(raw, "0.7.0").expect("解析应成功");
        assert_eq!(info.current_version, "0.7.0");
        assert_eq!(info.latest_version, "0.8.0", "tag 应剥离 v 前缀");
        assert!(info.has_update);
        assert_eq!(
            info.release_url,
            "https://github.com/yeonalbus/SakuGame/releases/tag/v0.8.0"
        );
        assert!(info.notes.as_deref().unwrap_or("").contains("启动器插件"));
        assert_eq!(info.published_at.as_deref(), Some("2026-02-01T10:00:00Z"));

        // 同版本：不提示更新
        let same = parse_latest_release(raw, "0.8.0").expect("解析应成功");
        assert!(!same.has_update);
        assert_eq!(same.latest_version, "0.8.0");

        // 缺 tag_name → 明确报错
        assert!(parse_latest_release(r#"{"html_url":"x"}"#, "0.7.0").is_err());
        // 非法 JSON → 网络错误
        assert!(parse_latest_release("not json", "0.7.0").is_err());
    }

    // -----------------------------------------------------------------------
    // v0.8.0 Phase 2：SSD → HDD 入库预检 / 升格 / 落位规划 / 提交
    // -----------------------------------------------------------------------

    fn archive_env(tag: &str) -> (Arc<Db>, PathBuf, i64, i64, PathBuf, PathBuf) {
        let (db, dir) = temp_db_shared(tag);
        let ssd_root = dir.join("ssd");
        let hdd_root = dir.join("hdd");
        let pool = dir.join("pool");
        for d in [&ssd_root, &hdd_root, &pool] {
            std::fs::create_dir_all(d).unwrap();
        }
        let ssd_id = seed_repository(&db, "ssd", &ssd_root.to_string_lossy());
        let hdd_id = seed_repository(&db, "hdd", &hdd_root.to_string_lossy());
        db.set_setting("cache_pool_root", &pool.to_string_lossy())
            .unwrap();
        db.set_setting("cache_pool_quota_bytes", &(10i64 << 30).to_string())
            .unwrap();
        (db, dir, ssd_id, hdd_id, ssd_root, hdd_root)
    }

    fn archive_insert_game(
        db: &Db,
        repo_id: i64,
        game_rel: &str,
        layout: &str,
        game_uuid: &str,
        display_name: &str,
    ) -> i64 {
        db.with(|c| -> AppResult<i64> {
            c.execute(
                "INSERT INTO games(repository_id, relative_path, layout, display_name, size_bytes,
                    status, created_at, updated_at, game_uuid)
                 VALUES(?1,?2,?3,?4,0,'ok','now','now',?5)",
                params![repo_id, game_rel, layout, display_name, game_uuid],
            )?;
            Ok(c.last_insert_rowid())
        })
        .unwrap()
    }

    fn archive_insert_version(
        db: &Db,
        game_id: i64,
        version_rel: &str,
        label: &str,
        size: i64,
    ) -> i64 {
        db.with(|c| -> AppResult<i64> {
            let uuid = format!("ver-uuid-{game_id}-{label}");
            c.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at, version_uuid)
                 VALUES(?1,?2,?3,?3,'folder',?4,'scan','ok','now','now',?5)",
                params![game_id, version_rel, label, size, uuid],
            )?;
            let vid = c.last_insert_rowid();
            c.execute(
                "UPDATE games SET selected_version_id=COALESCE(selected_version_id, ?1) WHERE id=?2",
                params![vid, game_id],
            )?;
            Ok(vid)
        })
        .unwrap()
    }

    fn archive_put_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// 最小入库环境：SSD 源游戏（紧凑型默认）+ 同名 hdd 目标仓库
    fn archive_min_source(
        tag: &str,
    ) -> (Arc<Db>, PathBuf, i64, i64, i64, i64, PathBuf, PathBuf) {
        let (db, dir, ssd_id, hdd_id, ssd_root, hdd_root) = archive_env(tag);
        let gid = archive_insert_game(&db, ssd_id, "GameA", "compact", "src-uuid", "源档案");
        let vid = archive_insert_version(&db, gid, "GameA", "GameA", 100);
        archive_put_file(&ssd_root.join("GameA").join("game.exe"), b"hello");
        archive_put_file(
            &ssd_root
                .join("GameA")
                .join("SakuAlter")
                .join("BG")
                .join("save.dat"),
            b"12",
        );
        (db, dir, ssd_id, hdd_id, gid, vid, ssd_root, hdd_root)
    }

    #[test]
    fn archive_preflight_happy_and_conflict_flags() {
        let (db, dir, _ssd_id, hdd_id, gid, vid, _ssd_root, hdd_root) =
            archive_min_source("ap_ok");
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(r.can_start, "无冲突应可启动: {:?}", r.block_reason);
        assert_eq!(r.game_bytes, 7, "源目录 5+2 字节");
        assert!(r.source_is_compact);
        assert!(!r.has_name_conflict);
        assert!(!r.target_is_compact);
        assert!(r.target_free_bytes > 0);
        assert_eq!(r.pending_target_bytes, 0);
        // 入池条件与宿主卷剩余相关（安全线 = 卷容量 10%）：按实际 usage 断言预期
        let usage = cache::usage(&db).unwrap();
        let quota_room = usage.quota_bytes - usage.used_bytes;
        let expected_ok = 100 <= quota_room && 100 <= usage.available_bytes;
        assert_eq!(
            r.can_move_to_cache, expected_ok,
            "缓存判定应与 usage_with 口径一致: {:?}",
            r.cache_disabled_reason
        );
        if !expected_ok {
            assert!(r.cache_disabled_reason.is_some());
        }
        assert_eq!(r.versions.len(), 1);
        assert_eq!(r.versions[0].version_id, vid);

        // 目标仓库出现同名紧凑型游戏 → 冲突 + target_is_compact
        let hdd_gid = archive_insert_game(&db, hdd_id, "GameA", "compact", "dst-uuid", "目标档案");
        archive_insert_version(&db, hdd_gid, "GameA", "GameA", 50);
        archive_put_file(&hdd_root.join("GameA").join("game.exe"), b"h");
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(r.can_start, "同名 HDD 游戏可归并: {:?}", r.block_reason);
        assert!(r.has_name_conflict);
        assert!(r.target_is_compact);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_preflight_cache_capacity_and_selected_version() {
        let (db, dir, ssd_id, hdd_id, ssd_root, _hdd_root) = archive_env("ap_cache");
        let gid = archive_insert_game(&db, ssd_id, "GameA", "standard", "src-uuid", "源档案");
        let v1 = archive_insert_version(&db, gid, "GameA/Ver1", "Ver1", 100);
        let v2 = archive_insert_version(&db, gid, "GameA/Ver2", "Ver2", 500);
        archive_put_file(&ssd_root.join("GameA").join("Ver1").join("game.exe"), b"a");
        archive_put_file(&ssd_root.join("GameA").join("Ver2").join("game.exe"), b"b");
        db.set_setting("cache_pool_quota_bytes", "300").unwrap();
        let play = PlayMonitor::new(Arc::clone(&db));

        // 未指定入池版本 → 按最大版本 500 判定 → 配额不足
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_move_to_cache);
        assert!(
            r.cache_disabled_reason
                .as_deref()
                .map(|s| s.contains("配额不足"))
                .unwrap_or(false),
            "应按最大版本触发配额不足: {:?}",
            r.cache_disabled_reason
        );

        // 明确选中较小版本 Ver1(100) → 可入池（磁盘安全线不满足时仅允许磁盘原因）
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, Some(v1)).unwrap();
        assert!(
            r.can_move_to_cache
                || r.cache_disabled_reason
                    .as_deref()
                    .map(|s| s.contains("卷可用空间不足"))
                    .unwrap_or(false),
            "选中 Ver1 应可入池: {:?}",
            r.cache_disabled_reason
        );
        assert_eq!(r.versions.len(), 2);
        assert!(r.versions.iter().any(|v| v.version_id == v1));
        assert!(r.versions.iter().any(|v| v.version_id == v2));

        // 不存在的版本 ID → 明确原因
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, Some(999_999)).unwrap();
        assert!(!r.can_move_to_cache);
        assert!(r
            .cache_disabled_reason
            .as_deref()
            .map(|s| s.contains("不属于该游戏"))
            .unwrap_or(false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_preflight_blocks_source_and_target_states() {
        // a) 源仓库不是 SSD
        let (db, dir, ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_blk_a");
        db.with(|c| {
            c.execute("UPDATE repositories SET storage_type='hdd' WHERE id=?1", params![ssd_id])?;
            Ok(())
        })
        .unwrap();
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r.block_reason.as_deref().unwrap_or("").contains("SSD"));
        let _ = std::fs::remove_dir_all(&dir);

        // b) 目标仓库离线
        let (db, dir, _ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) = archive_min_source("ap_blk_b");
        db.with(|c| {
            c.execute("UPDATE repositories SET is_offline=1 WHERE id=?1", params![hdd_id])?;
            Ok(())
        })
        .unwrap();
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r.block_reason.as_deref().unwrap_or("").contains("离线"));
        let _ = std::fs::remove_dir_all(&dir);

        // c) 源仓库与目标仓库相同
        let (db, dir, ssd_id, _hdd_id, gid, _vid, _ssd_root, _hdd_root) = archive_min_source("ap_blk_c");
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, ssd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r
            .block_reason
            .as_deref()
            .unwrap_or("")
            .contains("不能与源仓库相同"));
        let _ = std::fs::remove_dir_all(&dir);

        // d) 源游戏目录不存在
        let (db, dir, _ssd_id, hdd_id, gid, _vid, ssd_root, _hdd_root) = archive_min_source("ap_blk_d");
        std::fs::remove_dir_all(ssd_root.join("GameA")).unwrap();
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r
            .block_reason
            .as_deref()
            .unwrap_or("")
            .contains("源游戏目录不存在"));
        let _ = std::fs::remove_dir_all(&dir);

        // e) 源游戏存在活跃搬运任务
        let (db, dir, ssd_id, hdd_id, gid, vid, _ssd_root, _hdd_root) = archive_min_source("ap_blk_e");
        insert_active_task(&db, ssd_id, gid, vid, "queued");
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r
            .block_reason
            .as_deref()
            .unwrap_or("")
            .contains("搬运或回写任务"));
        let _ = std::fs::remove_dir_all(&dir);

        // f) 源游戏正在运行
        let (db, dir, _ssd_id, hdd_id, gid, vid, ssd_root, _hdd_root) = archive_min_source("ap_blk_f");
        let play = PlayMonitor::new(Arc::clone(&db));
        play.start(vid, &ssd_root.join("GameA"));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r.block_reason.as_deref().unwrap_or("").contains("正在运行"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_preflight_blocks_name_and_space_states() {
        // g) 目标仓库存在同名目录但 DB 未建档
        let (db, dir, _ssd_id, hdd_id, gid, _vid, _ssd_root, hdd_root) =
            archive_min_source("ap_name_g");
        archive_put_file(&hdd_root.join("GameA").join("game.exe"), b"h");
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r.has_name_conflict);
        assert!(r
            .block_reason
            .as_deref()
            .unwrap_or("")
            .contains("尚未建入档案"));
        let _ = std::fs::remove_dir_all(&dir);

        // h) 目标同名游戏有 DB 记录但目录不可达
        let (db, dir, _ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_name_h");
        let hdd_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "dst-uuid", "目标");
        archive_insert_version(&db, hdd_gid, "GameA/Ver1", "Ver1", 10);
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert!(r
            .block_reason
            .as_deref()
            .unwrap_or("")
            .contains("目录不可达"));
        let _ = std::fs::remove_dir_all(&dir);

        // i) 同目标仓库在途写入（writeback）导致容量不足
        let (db, dir, _ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_space");
        let hdd_gid = archive_insert_game(&db, hdd_id, "Dummy", "standard", "dummy-uuid", "Dummy");
        let dummy_vid = archive_insert_version(&db, hdd_gid, "Dummy/Ver1", "Ver1", 10);
        let huge: i64 = 1_i64 << 60;
        db.with(|c| {
            c.execute(
                "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                    dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                    direction, stage, status, created_at, updated_at)
                 VALUES(?1,?2,?3,'R02','Dummy/Ver1','R02/Dummy/Ver1',?4,1,0,0,4,'writeback',
                    'detect','queued','now','now')",
                params![hdd_id, hdd_gid, dummy_vid, huge],
            )?;
            Ok(())
        })
        .unwrap();
        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        assert_eq!(r.pending_target_bytes, huge, "应计入同目标仓库的 writeback 任务");
        assert!(r.block_reason.as_deref().unwrap_or("").contains("可用空间不足"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.8.0 修正：目标仓库里「可自动清理的失效同名空壳」不阻塞、不算重名冲突、不加后缀
    #[test]
    fn archive_preflight_ignores_clean_missing_same_name() {
        let (db, dir, _ssd_id, hdd_id, gid, vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_missing_clean");
        let stale_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "stale-uuid", "GameA");
        let stale_vid = archive_insert_version(&db, stale_gid, "GameA", "GameA", 999);
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='missing' WHERE id=?1",
                params![stale_gid],
            )?;
            c.execute(
                "UPDATE game_versions SET status='missing' WHERE id=?1",
                params![stale_vid],
            )?;
            Ok(())
        })
        .unwrap();

        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(
            r.can_start,
            "可清理的失效同名空壳不应阻塞：{:?}",
            r.block_reason
        );
        assert!(!r.has_name_conflict, "失效空壳不应提示同名归并");
        assert!(!r.target_is_compact);
        assert_eq!(r.versions.len(), 1);
        assert_eq!(r.versions[0].version_id, vid);

        let p = plan_archive_placement(&db, gid, hdd_id).unwrap();
        assert!(!p.is_merge);
        assert_eq!(p.target_game_id, None);
        assert_eq!(
            p.versions[0].new_version_rel, "GameA/SakuCompact",
            "忽略失效空壳后紧凑型源按无冲突路径落位"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.8.0 修正：带用户数据的失效同名档案仍拦截（保护性拦截）
    #[test]
    fn archive_preflight_blocks_protected_missing_same_name() {
        let (db, dir, _ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_missing_protect");
        let stale_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "stale-uuid", "GameA");
        let stale_vid = archive_insert_version(&db, stale_gid, "GameA", "GameA", 999);
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='missing', display_name='用户自定义名称' WHERE id=?1",
                params![stale_gid],
            )?;
            c.execute(
                "UPDATE game_versions SET status='missing' WHERE id=?1",
                params![stale_vid],
            )?;
            Ok(())
        })
        .unwrap();

        let play = PlayMonitor::new(Arc::clone(&db));
        let r = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(!r.can_start);
        let reason = r.block_reason.unwrap_or_default();
        assert!(
            reason.contains("失效") && reason.contains("用户数据"),
            "应提示失效档案带用户数据：{reason}"
        );
        let err = plan_archive_placement(&db, gid, hdd_id).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("失效")),
            "落位规划也应拦截：{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.8.0 修正：提交时删除可清理的失效空壳（含其 missing 版本与 SakuMeta 残留），源档案保留自身身份迁入
    #[test]
    fn commit_archive_cleans_stale_missing_shell_and_keeps_source_identity() {
        let (db, dir, _ssd_id, hdd_id, gid, vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_stale_commit");
        let meta_root = dir.join("SakuMeta");
        let stale_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "stale-uuid", "GameA");
        let stale_vid = archive_insert_version(&db, stale_gid, "GameA", "GameA", 999);
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='missing' WHERE id=?1",
                params![stale_gid],
            )?;
            c.execute(
                "UPDATE game_versions SET status='missing' WHERE id=?1",
                params![stale_vid],
            )?;
            Ok(())
        })
        .unwrap();
        // 失效空壳遗留的 SakuMeta 目录（媒体与随笔配图）
        let stale_meta = meta_root.join(hdd_id.to_string()).join("stale-uuid");
        let stale_notes = meta_root
            .join(hdd_id.to_string())
            .join("user_notes")
            .join("stale-uuid")
            .join("images")
            .join("n.png");
        archive_put_file(&stale_meta.join("cover.jpg"), b"old");
        archive_put_file(&stale_notes, b"old");

        let placement = plan_archive_placement(&db, gid, hdd_id).unwrap();
        assert!(!placement.is_merge);
        let final_gid =
            commit_archive_to_db_and_meta_in(&db, gid, hdd_id, &placement, &meta_root).unwrap();
        assert_eq!(final_gid, gid, "无冲突迁入保留源档案 ID");

        db.with(|c| -> AppResult<()> {
            assert!(load_archive_game_row(c, stale_gid).is_err(), "失效空壳应被删除");
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM game_versions WHERE id=?1",
                params![stale_vid],
                |r| r.get(0),
            )?;
            assert_eq!(n, 0, "失效空壳的 missing 版本应随级联删除");
            let g = load_archive_game_row(c, gid)?;
            assert_eq!(g.repository_id, hdd_id);
            assert_eq!(g.relative_path, "GameA");
            let (vrel, vlabel): (String, String) = c.query_row(
                "SELECT relative_path, version_label FROM game_versions WHERE id=?1",
                params![vid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(vrel, "GameA/SakuCompact");
            assert_eq!(vlabel, "SakuCompact");
            Ok(())
        })
        .unwrap();
        assert!(!stale_meta.exists(), "失效空壳的 SakuMeta 媒体目录应清理");
        assert!(
            !meta_root
                .join(hdd_id.to_string())
                .join("user_notes")
                .join("stale-uuid")
                .exists(),
            "失效空壳的随笔配图目录应清理"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.8.0 修正：落位后失效空壳若新增了用户数据，提交中止并回滚 SakuMeta 迁移
    #[test]
    fn commit_archive_rejects_stale_shell_that_gained_user_data() {
        let (db, dir, ssd_id, hdd_id, gid, _vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_stale_race");
        let meta_root = dir.join("SakuMeta");
        let stale_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "stale-uuid", "GameA");
        let stale_vid = archive_insert_version(&db, stale_gid, "GameA", "GameA", 999);
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET status='missing' WHERE id=?1",
                params![stale_gid],
            )?;
            c.execute(
                "UPDATE game_versions SET status='missing' WHERE id=?1",
                params![stale_vid],
            )?;
            Ok(())
        })
        .unwrap();
        let src_meta_dir = meta_root.join(ssd_id.to_string()).join("src-uuid");
        archive_put_file(&src_meta_dir.join("cover.jpg"), b"src");

        let placement = plan_archive_placement(&db, gid, hdd_id).unwrap();
        // 模拟规划后竞态：用户给失效空壳补了自定义显示名
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET display_name='用户改名' WHERE id=?1",
                params![stale_gid],
            )?;
            Ok(())
        })
        .unwrap();

        let err =
            commit_archive_to_db_and_meta_in(&db, gid, hdd_id, &placement, &meta_root).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("失效") && m.contains("用户数据")),
            "应拒绝删除带用户数据的失效空壳：{err}"
        );

        db.with(|c| -> AppResult<()> {
            assert!(load_archive_game_row(c, stale_gid).is_ok(), "失效空壳不得被删除");
            let g = load_archive_game_row(c, gid)?;
            assert_eq!(g.repository_id, ssd_id, "源档案不得被迁移");
            Ok(())
        })
        .unwrap();
        assert!(
            src_meta_dir.join("cover.jpg").exists(),
            "SakuMeta 迁移应随事务失败回滚"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_archive_placement_adds_suffix_for_standard_conflicts() {
        let (db, dir, ssd_id, hdd_id, ssd_root, hdd_root) = archive_env("ap_prefix");
        let src_gid = archive_insert_game(&db, ssd_id, "GameA", "standard", "src-uuid", "源");
        let sv1 = archive_insert_version(&db, src_gid, "GameA/Ver1", "Ver1", 10);
        let sv2 = archive_insert_version(&db, src_gid, "GameA/Ver2", "Ver2", 20);

        let hdd_gid = archive_insert_game(&db, hdd_id, "GameA", "standard", "dst-uuid", "目标");
        archive_insert_version(&db, hdd_gid, "GameA/Ver1", "Ver1", 5);
        archive_put_file(&hdd_root.join("GameA").join("Ver1").join("game.exe"), b"a");
        archive_put_file(&hdd_root.join("GameA").join("Ver1_2").join("game.exe"), b"b");
        archive_put_file(&ssd_root.join("GameA").join("Ver1").join("game.exe"), b"a");
        archive_put_file(&ssd_root.join("GameA").join("Ver2").join("game.exe"), b"b");

        let p = plan_archive_placement(&db, src_gid, hdd_id).unwrap();
        assert!(p.is_merge);
        assert_eq!(p.target_game_id, Some(hdd_gid));
        assert_eq!(p.target_game_rel, "GameA");
        let p1 = p.versions.iter().find(|v| v.version_id == sv1).unwrap();
        assert_eq!(p1.new_dir_name, "Ver1_3", "Ver1 与 Ver1_2 都已被占用 → 顺延到 _3");
        assert_eq!(p1.new_version_rel, "GameA/Ver1_3");
        assert_eq!(p1.new_version_label, "Ver1_3");
        assert_eq!(p1.source_staging_subdir.as_deref(), Some("Ver1"));
        let p2 = p.versions.iter().find(|v| v.version_id == sv2).unwrap();
        assert_eq!(p2.new_dir_name, "Ver2");
        assert_eq!(p2.new_version_rel, "GameA/Ver2");
        assert_eq!(p2.new_version_label, "Ver2");
        assert_eq!(p2.source_staging_subdir.as_deref(), Some("Ver2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_archive_no_conflict_moves_meta_and_rewrites_paths() {
        let (db, dir, ssd_id, hdd_id, gid, vid, _ssd_root, _hdd_root) =
            archive_min_source("ap_commit_plain");
        let meta_root = dir.join("SakuMeta");
        let src_uuid = "src-uuid";
        let old_meta = meta_root.join(ssd_id.to_string()).join(src_uuid);
        let old_notes_images = meta_root
            .join(ssd_id.to_string())
            .join("user_notes")
            .join(src_uuid)
            .join("images");
        archive_put_file(&old_meta.join("cover.jpg"), b"cover");
        archive_put_file(&old_meta.join("samples").join("s1.jpg"), b"sample");
        archive_put_file(&old_notes_images.join("n1.png"), b"note");

        let cover_local = old_meta.join("cover.jpg").to_string_lossy().to_string();
        let sample_local = old_meta.join("samples").join("s1.jpg").to_string_lossy().to_string();
        let note_local = old_notes_images.join("n1.png").to_string_lossy().to_string();
        let notes_json = serde_json::json!([{
            "heading": null,
            "body": "随笔",
            "images": [{"url": "", "local_path": note_local}]
        }])
        .to_string();
        db.with(|c| -> AppResult<()> {
            metadata::save_game_metadata_row(
                c,
                &crate::models::GameMetadata {
                    game_id: gid,
                    source: "manual".into(),
                    title: Some("源标题".into()),
                    cover_local: Some(cover_local.clone()),
                    thumb_local: Some(cover_local.clone()),
                    details: vec![crate::models::MetadataDetailSection {
                        heading: None,
                        body: "详情".into(),
                        images: vec![crate::models::MetadataImageAsset {
                            url: String::new(),
                            local_path: Some(cover_local.clone()),
                        }],
                        markdown: false,
                    }],
                    samples: vec![crate::models::MetadataImageAsset {
                        url: String::new(),
                        local_path: Some(sample_local.clone()),
                    }],
                    videos: vec![crate::models::MetadataVideoAsset {
                        url: String::new(),
                        local_path: None,
                        title: None,
                        thumb_url: None,
                        thumb_local: Some(sample_local.clone()),
                    }],
                    updated_at: "now".into(),
                    ..Default::default()
                },
            )?;
            c.execute(
                "UPDATE games SET cover_path=?1, user_notes_json=?2 WHERE id=?3",
                params![cover_local, notes_json, gid],
            )?;
            let cid = {
                c.execute(
                    "INSERT INTO collections(name, sort_order, created_at, updated_at)
                     VALUES('C',0,'now','now')",
                    [],
                )?;
                c.last_insert_rowid()
            };
            c.execute(
                "INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(?1,?2,'now')",
                params![cid, gid],
            )?;
            Ok(())
        })
        .unwrap();

        let placement = plan_archive_placement(&db, gid, hdd_id).unwrap();
        assert!(!placement.is_merge);
        assert_eq!(placement.target_game_id, None);
        assert_eq!(placement.versions.len(), 1);
        let pv = &placement.versions[0];
        assert_eq!(pv.new_dir_name, "SakuCompact");
        assert_eq!(pv.new_version_rel, "GameA/SakuCompact");
        assert_eq!(pv.new_version_label, "SakuCompact");
        assert_eq!(pv.source_staging_subdir, None);

        let final_gid =
            commit_archive_to_db_and_meta_in(&db, gid, hdd_id, &placement, &meta_root).unwrap();
        assert_eq!(final_gid, gid, "无冲突保持源游戏 ID");

        let new_meta = meta_root.join(hdd_id.to_string()).join(src_uuid);
        let new_notes_images = meta_root
            .join(hdd_id.to_string())
            .join(src_uuid)
            .join("user_notes")
            .join("images");
        assert!(!old_meta.exists() && !old_notes_images.exists(), "源 SakuMeta 目录应迁出");
        assert_eq!(std::fs::read(new_meta.join("cover.jpg")).unwrap(), b"cover");
        assert!(new_meta.join("samples").join("s1.jpg").exists());
        assert!(new_notes_images.join("n1.png").exists());
        let new_cover_local = new_meta.join("cover.jpg").to_string_lossy().to_string();
        let new_sample_local = new_meta.join("samples").join("s1.jpg").to_string_lossy().to_string();
        let new_note_local = new_notes_images.join("n1.png").to_string_lossy().to_string();

        db.with(|c| -> AppResult<()> {
            let g = load_archive_game_row(c, gid)?;
            assert_eq!(g.repository_id, hdd_id);
            assert_eq!(g.layout, "standard", "紧凑型源 → 目标标准型");
            assert_eq!(g.cover_path.as_deref(), Some(new_cover_local.as_str()));
            let meta = metadata::load_game_metadata(c, gid)?.expect("meta exists");
            assert_eq!(meta.cover_local.as_deref(), Some(new_cover_local.as_str()));
            assert_eq!(meta.thumb_local.as_deref(), Some(new_cover_local.as_str()));
            assert_eq!(
                meta.details[0].images[0].local_path.as_deref(),
                Some(new_cover_local.as_str())
            );
            assert_eq!(meta.samples[0].local_path.as_deref(), Some(new_sample_local.as_str()));
            assert_eq!(meta.videos[0].thumb_local.as_deref(), Some(new_sample_local.as_str()));
            let notes = load_user_notes(c, gid)?;
            assert_eq!(notes[0].images[0].local_path.as_deref(), Some(new_note_local.as_str()));
            let (vrel, vlabel, last_known): (String, String, Option<String>) = c.query_row(
                "SELECT relative_path, version_label, last_known_path FROM game_versions WHERE id=?1",
                params![vid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(vrel, "GameA/SakuCompact");
            assert_eq!(vlabel, "SakuCompact");
            assert_eq!(
                last_known.as_deref(),
                Some(
                    dir.join("hdd")
                        .join("GameA")
                        .join("SakuCompact")
                        .to_string_lossy()
                        .as_ref()
                )
            );
            let coll: i64 = c.query_row(
                "SELECT COUNT(*) FROM collection_games WHERE game_id=?1",
                params![gid],
                |r| r.get(0),
            )?;
            assert_eq!(coll, 1, "收藏归属不变");
            Ok(())
        })
        .unwrap();

        // 模拟删除原 SSD 仓库（清理整个源 repo SakuMeta 目录）：已迁出媒体不得受影响
        let _ = std::fs::remove_dir_all(meta_root.join(ssd_id.to_string()));
        assert_eq!(std::fs::read(new_meta.join("cover.jpg")).unwrap(), b"cover");
        assert!(new_notes_images.join("n1.png").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 准备合并场景：SSD 紧凑型源 + HDD 紧凑型目标（先升格）；返回关键 id 与路径
    struct MergeFixture {
        db: Arc<Db>,
        dir: PathBuf,
        ssd_id: i64,
        hdd_id: i64,
        src_gid: i64,
        src_vid: i64,
        target_gid: i64,
        target_vid: i64,
        meta_root: PathBuf,
        hdd_root: PathBuf,
        placement: ArchivePlacement,
    }

    fn archive_merge_fixture(tag: &str) -> MergeFixture {
        let (db, dir, ssd_id, hdd_id, ssd_root, hdd_root) = archive_env(tag);
        let src_gid = archive_insert_game(&db, ssd_id, "GameA", "compact", "src-uuid", "源档案");
        let src_vid = archive_insert_version(&db, src_gid, "GameA", "GameA", 100);
        archive_put_file(&ssd_root.join("GameA").join("game.exe"), b"src");

        let target_gid = archive_insert_game(&db, hdd_id, "GameA", "compact", "dst-uuid", "目标档案");
        let target_vid = archive_insert_version(&db, target_gid, "GameA", "GameA", 50);
        // 目标紧凑型游戏待升格
        archive_put_file(&hdd_root.join("GameA").join("game.exe"), b"dst");
        archive_put_file(
            &hdd_root.join("GameA").join("SakuAlter").join("BG").join("keep.dat"),
            b"keep",
        );
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET anchor_created_at=222, anchor_hash='old-anchor'
                 WHERE id=?1",
                params![target_vid],
            )?;
            Ok(())
        })
        .unwrap();
        let target_uuid: String = db
            .with(|c| Ok(c.query_row("SELECT version_uuid FROM game_versions WHERE id=?1", params![target_vid], |r| r.get(0))?))
            .unwrap();
        anchor::write_anchor(
            &anchor::anchor_path(&hdd_root.join("GameA")),
            &crate::models::SakuAnchor {
                schema_version: "test".into(),
                game_uuid: "dst-uuid".into(),
                version_uuid: target_uuid,
                created_at: 222,
            },
        )
        .unwrap();

        promote_compact_target_game(&db, target_gid).unwrap();
        let placement = plan_archive_placement(&db, src_gid, hdd_id).unwrap();
        let meta_root = dir.join("SakuMeta");
        MergeFixture {
            db,
            dir,
            ssd_id,
            hdd_id,
            src_gid,
            src_vid,
            target_gid,
            target_vid,
            meta_root,
            hdd_root,
            placement,
        }
    }

    #[test]
    fn promote_compact_target_then_plan_merge_suffix() {
        let f = archive_merge_fixture("ap_promote");
        // 升格结果：文件移入 SakuCompact，DB 改为 standard + SakuCompact，锚点随移且 created_at 保留
        let saku = f.hdd_root.join("GameA").join("SakuCompact");
        assert!(saku.join("game.exe").exists());
        assert!(saku.join("SakuAlter").join("BG").join("keep.dat").exists());
        assert!(!f.hdd_root.join("GameA").join("game.exe").exists());
        assert!(anchor::anchor_path(&saku).exists(), "锚点应随 SakuAlter 移动");
        f.db.with(|c| -> AppResult<()> {
            let g = load_archive_game_row(c, f.target_gid)?;
            assert_eq!(g.layout, "standard");
            let (rel, label, last_known): (String, String, Option<String>) = c.query_row(
                "SELECT relative_path, version_label, last_known_path FROM game_versions WHERE id=?1",
                params![f.target_vid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(rel, "GameA/SakuCompact");
            assert_eq!(label, "SakuCompact");
            assert_eq!(last_known.as_deref(), Some(saku.to_string_lossy().as_ref()));
            let created: Option<i64> = c.query_row(
                "SELECT anchor_created_at FROM game_versions WHERE id=?1",
                params![f.target_vid],
                |r| r.get(0),
            )?;
            assert_eq!(created, Some(222), "升格不得改锚点创建时间");
            Ok(())
        })
        .unwrap();

        // 源紧凑型并入 → SakuCompact 已被占用 → SakuCompact_2
        assert!(f.placement.is_merge);
        assert_eq!(f.placement.target_game_id, Some(f.target_gid));
        let pv = f
            .placement
            .versions
            .iter()
            .find(|v| v.version_id == f.src_vid)
            .unwrap();
        assert_eq!(pv.new_dir_name, "SakuCompact_2");
        assert_eq!(pv.new_version_rel, "GameA/SakuCompact_2");
        assert_eq!(pv.new_version_label, "SakuCompact_2");
        assert_eq!(pv.source_staging_subdir, None);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn commit_archive_merge_carries_source_when_target_empty() {
        let f = archive_merge_fixture("ap_merge_carry");
        let src_uuid = "src-uuid";
        let target_uuid = "dst-uuid";
        // 源在线元数据 + 随笔配图 + 随笔内容；目标无元数据、无随笔（→ 承接）
        let old_src_meta = f.meta_root.join(f.ssd_id.to_string()).join(src_uuid);
        archive_put_file(&old_src_meta.join("cover.jpg"), b"src-cover");
        let old_src_notes = f
            .meta_root
            .join(f.ssd_id.to_string())
            .join("user_notes")
            .join(src_uuid)
            .join("images");
        archive_put_file(&old_src_notes.join("n1.png"), b"src-note");
        let src_cover = old_src_meta.join("cover.jpg").to_string_lossy().to_string();
        let src_note_path = old_src_notes.join("n1.png").to_string_lossy().to_string();
        let src_notes_json = serde_json::json!([{
            "heading": null, "body": "源随笔", "images": [{"url": "", "local_path": src_note_path}]
        }]).to_string();
        f.db.with(|c| -> AppResult<()> {
            metadata::save_game_metadata_row(
                c,
                &crate::models::GameMetadata {
                    game_id: f.src_gid,
                    source: "manual".into(),
                    title: Some("源标题".into()),
                    cover_local: Some(src_cover.clone()),
                    updated_at: "now".into(),
                    ..Default::default()
                },
            )?;
            c.execute(
                "UPDATE games SET cover_path=?1, user_notes_json=?2, selected_version_id=?3 WHERE id=?4",
                params![src_cover, src_notes_json, f.src_vid, f.src_gid],
            )?;
            c.execute(
                "UPDATE games SET selected_version_id=NULL, user_notes_json='[]' WHERE id=?1",
                params![f.target_gid],
            )?;
            c.execute("UPDATE game_versions SET play_count=7, play_duration_secs=420 WHERE id=?1", params![f.src_vid])?;
            Ok(())
        })
        .unwrap();

        // 收藏架：目标在 C1；源在 C1 + C2
        let (c1, c2) = f
            .db
            .with(|c| -> AppResult<(i64, i64)> {
                c.execute("INSERT INTO collections(name, sort_order, created_at, updated_at) VALUES('C1',0,'now','now')", [])?;
                let c1 = c.last_insert_rowid();
                c.execute("INSERT INTO collections(name, sort_order, created_at, updated_at) VALUES('C2',1,'now','now')", [])?;
                let c2 = c.last_insert_rowid();
                c.execute("INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(?1,?2,'now')", params![c1, f.target_gid])?;
                c.execute("INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(?1,?2,'now')", params![c1, f.src_gid])?;
                c.execute("INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(?1,?2,'now')", params![c2, f.src_gid])?;
                Ok((c1, c2))
            })
            .unwrap();

        // 当前 archive 任务行（先挂源游戏）
        let task_id = f
            .db
            .with(|c| -> AppResult<i64> {
                c.execute(
                    "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                        dest_rel, total_bytes, total_files, concurrency, direction, stage, status,
                        created_at, updated_at, target_repository_id, cleanup_mode, keep_version_id)
                     VALUES(?1,?2,NULL,'R01','GameA','GameA',100,1,1,'archive','committing',
                        'running','now','now',?3,'delete',NULL)",
                    params![f.ssd_id, f.src_gid, f.hdd_id],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();

        // 模拟 Phase 3 已把源版本目录移到正式位置：建锚点供提交改写
        let pv = &f.placement.versions[0];
        let moved_vroot = cache::join_rel(&f.hdd_root, &pv.new_version_rel);
        let src_ver_uuid: String = f
            .db
            .with(|c| Ok(c.query_row("SELECT version_uuid FROM game_versions WHERE id=?1", params![f.src_vid], |r| r.get(0))?))
            .unwrap();
        anchor::write_anchor(
            &anchor::anchor_path(&moved_vroot),
            &crate::models::SakuAnchor {
                schema_version: "test".into(),
                game_uuid: src_uuid.into(),
                version_uuid: src_ver_uuid.clone(),
                created_at: 111,
            },
        )
        .unwrap();
        f.db.with(|c| {
            c.execute(
                "UPDATE game_versions SET anchor_created_at=111, anchor_hash='old-anchor' WHERE id=?1",
                params![f.src_vid],
            )?;
            Ok(())
        })
        .unwrap();

        let final_gid =
            commit_archive_to_db_and_meta_in(&f.db, f.src_gid, f.hdd_id, &f.placement, &f.meta_root)
                .unwrap();
        assert_eq!(final_gid, f.target_gid, "归并后游戏 ID 为目标游戏");

        let new_meta = f.meta_root.join(f.hdd_id.to_string()).join(target_uuid);
        let new_notes = f
            .meta_root
            .join(f.hdd_id.to_string())
            .join(target_uuid)
            .join("user_notes")
            .join("images");
        assert!(!old_src_meta.exists() && !old_src_notes.exists(), "源元数据 / 随笔目录应迁出并清理");
        assert_eq!(std::fs::read(new_meta.join("cover.jpg")).unwrap(), b"src-cover");
        assert_eq!(std::fs::read(new_notes.join("n1.png")).unwrap(), b"src-note");
        let new_cover = new_meta.join("cover.jpg").to_string_lossy().to_string();
        let new_note = new_notes.join("n1.png").to_string_lossy().to_string();

        f.db.with(|c| -> AppResult<()> {
            // 源 games 行已删除；任务行改挂目标游戏且仍存在
            let src_rows: i64 = c.query_row("SELECT COUNT(*) FROM games WHERE id=?1", params![f.src_gid], |r| r.get(0))?;
            assert_eq!(src_rows, 0);
            let (task_game, task_status): (i64, String) = c.query_row(
                "SELECT game_id, status FROM transfer_tasks WHERE id=?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(task_game, f.target_gid, "当前任务行应在删除源 games 前改挂");
            assert_eq!(task_status, "running");

            // 目标游戏：元数据 / 封面承接源并被改写；随笔承接源
            let g = load_archive_game_row(c, f.target_gid)?;
            assert_eq!(g.cover_path.as_deref(), Some(new_cover.as_str()));
            let meta = metadata::load_game_metadata(c, f.target_gid)?.expect("carried meta");
            assert_eq!(meta.title.as_deref(), Some("源标题"));
            assert_eq!(meta.cover_local.as_deref(), Some(new_cover.as_str()));
            let notes = load_user_notes(c, f.target_gid)?;
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].body, "源随笔");
            assert_eq!(notes[0].images[0].local_path.as_deref(), Some(new_note.as_str()));

            // 版本迁挂 + 统计保留 + 路径 / 锚点改写
            let (vgame, vrel, vlabel, play_count, duration, anchor_created, anchor_hash): (i64, String, String, i64, i64, Option<i64>, String) = c.query_row(
                "SELECT game_id, relative_path, version_label, play_count, play_duration_secs,
                        anchor_created_at, COALESCE(anchor_hash,'')
                 FROM game_versions WHERE id=?1",
                params![f.src_vid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )?;
            assert_eq!(vgame, f.target_gid);
            assert_eq!(vrel, "GameA/SakuCompact_2");
            assert_eq!(vlabel, "SakuCompact_2");
            assert_eq!(play_count, 7, "游玩次数随版本保留");
            assert_eq!(duration, 420, "游玩时长随版本保留");
            assert_eq!(anchor_created, Some(111), "锚点创建时间保留");
            let anchor_path = anchor::anchor_path(&moved_vroot);
            let anchor = anchor::read_anchor(&anchor_path).expect("anchor exists");
            assert_eq!(anchor.game_uuid, target_uuid, "锚点 game_uuid 改写为目标游戏");
            assert_eq!(anchor.version_uuid, src_ver_uuid);
            assert_eq!(anchor.created_at, 111, "锚点 created_at 保留");
            assert_eq!(anchor_hash, anchor::hash_bytes(&std::fs::read(&anchor_path)?));

            // 目标选中版本补全（优先源选中版本）
            let selected: Option<i64> = c.query_row("SELECT selected_version_id FROM games WHERE id=?1", params![f.target_gid], |r| r.get(0))?;
            assert_eq!(selected, Some(f.src_vid));

            // 收藏并集：C1 去重、C2 并入
            let mut cols: Vec<i64> = c
                .prepare("SELECT collection_id FROM collection_games WHERE game_id=?1 ORDER BY collection_id")?
                .query_map(params![f.target_gid], |r| r.get(0))?
                .filter_map(|r| r.ok())
                .collect();
            cols.dedup();
            assert_eq!(cols, vec![c1, c2]);
            let src_colls: i64 = c.query_row("SELECT COUNT(*) FROM collection_games WHERE game_id=?1", params![f.src_gid], |r| r.get(0))?;
            assert_eq!(src_colls, 0);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn commit_archive_merge_keeps_target_metadata_and_appends_source_notes() {
        let f = archive_merge_fixture("ap_merge_keep");
        let src_uuid = "src-uuid";
        let target_uuid = "dst-uuid";
        let target_meta_dir = f.meta_root.join(f.hdd_id.to_string()).join(target_uuid);
        archive_put_file(&target_meta_dir.join("cover.jpg"), b"dst-cover");
        let target_cover = target_meta_dir.join("cover.jpg").to_string_lossy().to_string();

        let src_meta_dir = f.meta_root.join(f.ssd_id.to_string()).join(src_uuid);
        archive_put_file(&src_meta_dir.join("cover.jpg"), b"src-cover");
        let src_cover = src_meta_dir.join("cover.jpg").to_string_lossy().to_string();

        let src_notes_dir = f
            .meta_root
            .join(f.ssd_id.to_string())
            .join("user_notes")
            .join(src_uuid)
            .join("images");
        archive_put_file(&src_notes_dir.join("n1.png"), b"src-note");
        let src_note_path = src_notes_dir.join("n1.png").to_string_lossy().to_string();
        let src_notes_json = serde_json::json!([{
            "heading": null, "body": "源随笔", "images": [{"url": "", "local_path": src_note_path}]
        }]).to_string();
        let target_notes_json = serde_json::json!([{
            "heading": null, "body": "目标随笔", "images": []
        }]).to_string();

        f.db.with(|c| -> AppResult<()> {
            metadata::save_game_metadata_row(
                c,
                &crate::models::GameMetadata {
                    game_id: f.src_gid,
                    source: "manual".into(),
                    title: Some("源标题".into()),
                    cover_local: Some(src_cover.clone()),
                    updated_at: "now".into(),
                    ..Default::default()
                },
            )?;
            metadata::save_game_metadata_row(
                c,
                &crate::models::GameMetadata {
                    game_id: f.target_gid,
                    source: "manual".into(),
                    title: Some("目标标题".into()),
                    cover_local: Some(target_cover.clone()),
                    updated_at: "now".into(),
                    ..Default::default()
                },
            )?;
            c.execute(
                "UPDATE games SET cover_path=?1, user_notes_json=?2 WHERE id=?3",
                params![target_cover, target_notes_json, f.target_gid],
            )?;
            c.execute(
                "UPDATE games SET cover_path=?1, user_notes_json=?2 WHERE id=?3",
                params![src_cover, src_notes_json, f.src_gid],
            )?;
            Ok(())
        })
        .unwrap();

        let final_gid =
            commit_archive_to_db_and_meta_in(&f.db, f.src_gid, f.hdd_id, &f.placement, &f.meta_root)
                .unwrap();
        assert_eq!(final_gid, f.target_gid);

        // 目标元数据 / 封面保留；源在线元数据目录被清理
        assert!(!src_meta_dir.exists(), "源在线元数据目录应清理");
        assert_eq!(std::fs::read(target_meta_dir.join("cover.jpg")).unwrap(), b"dst-cover");
        // 源随笔配图迁到目标 uuid 目录并改写路径
        let new_notes_dir = f
            .meta_root
            .join(f.hdd_id.to_string())
            .join(target_uuid)
            .join("user_notes")
            .join("images");
        assert!(new_notes_dir.join("n1.png").exists());
        let new_note_path = new_notes_dir.join("n1.png").to_string_lossy().to_string();

        f.db.with(|c| -> AppResult<()> {
            let g = load_archive_game_row(c, f.target_gid)?;
            assert_eq!(g.cover_path.as_deref(), Some(target_cover.as_str()), "封面目标优先");
            let meta = metadata::load_game_metadata(c, f.target_gid)?.expect("target meta");
            assert_eq!(meta.title.as_deref(), Some("目标标题"), "元数据目标优先");
            assert_eq!(meta.cover_local.as_deref(), Some(target_cover.as_str()));
            let notes = load_user_notes(c, f.target_gid)?;
            assert_eq!(notes.len(), 2, "两边都有随笔 → 源分段追加到目标尾部");
            assert_eq!(notes[0].body, "目标随笔");
            assert_eq!(notes[1].body, "源随笔");
            assert_eq!(notes[1].images[0].local_path.as_deref(), Some(new_note_path.as_str()));
            let src_meta_rows: i64 = c.query_row("SELECT COUNT(*) FROM game_metadata WHERE game_id=?1", params![f.src_gid], |r| r.get(0))?;
            assert_eq!(src_meta_rows, 0, "源元数据行随源 games 行级联清理");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// v0.8.0 互斥：整游戏入库进行中禁止启动游戏（game_id 粒度、四种活跃状态、结束即放行）
    #[test]
    fn launch_guard_blocks_active_archive_and_recovers() {
        let (db, dir, ssd_id, hdd_id, _ssd_root, _hdd_root) = archive_env("launch_archive_guard");
        let gid = archive_insert_game(&db, ssd_id, "GameA", "compact", "src-uuid", "源档案");
        let vid = archive_insert_version(&db, gid, "GameA", "GameA", 100);
        let vid2 = archive_insert_version(&db, gid, "GameA/Ver2", "Ver2", 100);
        let play = PlayMonitor::new(Arc::clone(&db));
        assert_eq!(launch_guard(&db, &play, gid).unwrap(), vid);

        let task_id = db
            .with(|c| -> AppResult<i64> {
                c.execute(
                    "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no,
                        source_rel, dest_rel, total_bytes, total_files, written_bytes,
                        written_files, concurrency, direction, stage, status, created_at,
                        updated_at, target_repository_id, cleanup_mode)
                     VALUES(?1,?2,NULL,'R02','GameA','GameA',100,1,0,0,1,'archive','writing',
                        'queued',?3,?3,?4,'delete')",
                    params![ssd_id, gid, Db::now(), hdd_id],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();

        for status in ["queued", "running", "paused", "waiting_confirm"] {
            db.with(|c| -> AppResult<()> {
                c.execute(
                    "UPDATE transfer_tasks SET status=?1 WHERE id=?2",
                    params![status, task_id],
                )?;
                Ok(())
            })
            .unwrap();
            let err = launch_guard(&db, &play, gid).unwrap_err();
            assert!(
                matches!(err, AppError::InvalidInput(ref m) if m == "该游戏正在移入 HDD 仓库，完成后再启动"),
                "status={status} err={err}"
            );
        }

        // 整游戏粒度：切换选中版本后仍被拦截
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE games SET selected_version_id=?1 WHERE id=?2",
                params![vid2, gid],
            )?;
            Ok(())
        })
        .unwrap();
        let err = launch_guard(&db, &play, gid).unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(ref m) if m.contains("完成后再启动")));

        // 任务结束后自动放行，且返回当前选中版本
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE transfer_tasks SET status='done' WHERE id=?1",
                params![task_id],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(launch_guard(&db, &play, gid).unwrap(), vid2);

        // 非 archive 方向的活跃任务不触发该拦截
        db.with(|c| -> AppResult<()> {
            c.execute(
                "UPDATE transfer_tasks SET direction='pull', version_id=?1, status='queued' WHERE id=?2",
                params![vid2, task_id],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(launch_guard(&db, &play, gid).unwrap(), vid2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.8.0 互斥：弹窗打开后再启动游戏，点击确认入队瞬间必须被拦截且不产生任务行
    #[test]
    fn start_archive_game_rejects_while_game_running_at_confirm() {
        let (db, dir, _ssd_id, hdd_id, gid, vid, ssd_root, _hdd_root) =
            archive_min_source("arch_confirm_play");
        let play = PlayMonitor::new(Arc::clone(&db));
        let engine = transfer::TransferEngine::new(Arc::clone(&db));

        // 未运行时预检可通过（模拟打开弹窗时）
        let pre = preflight_archive_game_impl(&db, &play, gid, hdd_id, None).unwrap();
        assert!(pre.can_start, "初始应可入库: {:?}", pre.block_reason);

        // 弹窗打开后启动游戏 → 点击确认入队时重新预检必须拦截
        play.start(vid, &ssd_root.join("GameA"));
        let err =
            transfer::start_archive_game(&engine, &play, gid, hdd_id, "delete", None).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m.contains("正在运行")),
            "应拦截运行中的游戏: {err}"
        );
        let n: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM transfer_tasks WHERE game_id=?1 AND direction='archive'",
                    params![gid],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(n, 0, "被拦截时不得产生 archive 任务行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_notes_crud_ordering_and_image_cleanup() {
        let (db, dir) = temp_db("global_notes");

        // 全空拦截
        let empty_err = db
            .with(|c| {
                create_global_note_impl(
                    c,
                    GlobalNotePatch {
                        title: "   ".into(),
                        body: "  ".into(),
                        markdown: true,
                        pinned: false,
                        image_path: Some("  ".into()),
                    },
                )
            })
            .unwrap_err();
        assert!(matches!(empty_err, AppError::InvalidInput(_)));

        // 创建两条：先普通，再置顶
        let first = db
            .with(|c| {
                create_global_note_impl(
                    c,
                    GlobalNotePatch {
                        title: "普通便签".into(),
                        body: "内容 A".into(),
                        markdown: false,
                        pinned: false,
                        image_path: None,
                    },
                )
            })
            .unwrap();
        let second = db
            .with(|c| {
                create_global_note_impl(
                    c,
                    GlobalNotePatch {
                        title: "置顶便签".into(),
                        body: "内容 B".into(),
                        markdown: true,
                        pinned: true,
                        image_path: None,
                    },
                )
            })
            .unwrap();

        let listed = db.with(list_global_notes_impl).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, second.id);
        assert!(listed[0].pinned);
        assert_eq!(listed[1].id, first.id);

        // 切换置顶应保留原 updated_at，并更新排序
        let toggled = db
            .with(|c| toggle_global_note_pin_impl(c, first.id, true))
            .unwrap();
        assert!(toggled.pinned);
        assert_eq!(toggled.updated_at, first.updated_at);

        // 更新并绑定配图，验证孤立图清理
        let notes_img_dir = dir.join("Notes");
        std::fs::create_dir_all(&notes_img_dir).unwrap();
        let keep_img = notes_img_dir.join("keep.png");
        let orphan_img = notes_img_dir.join("orphan.png");
        std::fs::write(&keep_img, b"png1").unwrap();
        std::fs::write(&orphan_img, b"png2").unwrap();

        let updated = db
            .with(|c| {
                update_global_note_impl(
                    c,
                    first.id,
                    GlobalNotePatch {
                        title: "普通便签（改）".into(),
                        body: "内容 A2".into(),
                        markdown: true,
                        pinned: false,
                        image_path: Some(keep_img.to_string_lossy().to_string()),
                    },
                )
            })
            .unwrap();
        assert_eq!(updated.title, "普通便签（改）");
        assert!(!updated.pinned);

        let keep_set = db.with(collect_global_note_image_keep).unwrap();
        let removed = metadata::cleanup_unused_global_note_images_in(&notes_img_dir, &keep_set);
        assert_eq!(removed, 1);
        assert!(keep_img.exists());
        assert!(!orphan_img.exists());

        // 删除
        db.with(|c| delete_global_note_impl(c, first.id)).unwrap();
        db.with(|c| delete_global_note_impl(c, second.id)).unwrap();
        assert!(db.with(list_global_notes_impl).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_direct_links_and_custom_links_crud() {
        let dir = std::env::temp_dir().join(format!("sakugame_links_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo_root = dir.join("repo");
        let game_dir = repo_root.join("G01");
        let ver_dir = game_dir.join("Ver1");
        let meta_root = dir.join("SakuMeta");
        let meta_game_dir = meta_root.join("1").join("g-uuid-1");
        std::fs::create_dir_all(&ver_dir).unwrap();
        std::fs::create_dir_all(&meta_game_dir).unwrap();

        let db = Db::open(&dir.join("test.db")).unwrap();
        db.with(|c| -> AppResult<()> {
            c.execute(
                "INSERT INTO repositories(id,name,relative_root,active_locator,created_at) VALUES(1,'R','Game',?1,'x')",
                params![repo_root.to_string_lossy().to_string()],
            )?;
            c.execute(
                "INSERT INTO repository_locators(repository_id,kind,path_template) VALUES(1,'drive',?1)",
                params![repo_root.to_string_lossy().to_string()],
            )?;
            c.execute(
                "INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,status,game_uuid,created_at,updated_at)
                 VALUES(1,1,'G01','standard','Game 01',0,'ok','g-uuid-1','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,game_type,size_bytes,source,status,created_at,updated_at)
                 VALUES(1,1,'G01/Ver1','Ver1','Ver1','folder',0,'scan','ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,game_type,size_bytes,source,status,created_at,updated_at)
                 VALUES(2,1,'G01/VerOld','VerOld','VerOld','folder',0,'scan','missing','x','x')",
                [],
            )?;
            metadata::save_game_metadata_row(
                c,
                &crate::models::GameMetadata {
                    game_id: 1,
                    source: "steam".into(),
                    workno: Some("123450".into()),
                    updated_at: "x".into(),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .unwrap();

        // 校验 Steam 兜底 source_url 与本地目录汇总
        let links = get_game_direct_links_impl(&db, 1, Some(&meta_root)).unwrap();
        assert_eq!(links.meta_dir.as_deref(), Some(meta_game_dir.to_string_lossy().as_ref()));
        assert_eq!(links.repo_root.as_deref(), Some(game_dir.to_string_lossy().as_ref()));
        assert!(links.repo_online);
        assert_eq!(links.versions.len(), 1);
        assert_eq!(links.versions[0].repo_path.as_deref(), Some(ver_dir.to_string_lossy().as_ref()));
        assert_eq!(links.auto_source_url.as_deref(), Some("https://store.steampowered.com/app/123450/"));

        // 自定义网址保存与校验
        assert!(db
            .with(|c| {
                update_game_custom_links_impl(
                    c,
                    1,
                    vec![crate::models::GameCustomLink {
                        name: "坏网址".into(),
                        url: "ftp://bad.example".into(),
                    }],
                )
            })
            .is_err());

        let saved = db
            .with(|c| {
                update_game_custom_links_impl(
                    c,
                    1,
                    vec![
                        crate::models::GameCustomLink {
                            name: "".into(),
                            url: "".into(),
                        },
                        crate::models::GameCustomLink {
                            name: "攻略 Wiki".into(),
                            url: "https://wiki.example.com".into(),
                        },
                    ],
                )
            })
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "攻略 Wiki");

        let links2 = get_game_direct_links_impl(&db, 1, Some(&meta_root)).unwrap();
        assert_eq!(links2.custom_links, saved);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_database_exports_consistent_copy() {
        let dir = std::env::temp_dir().join(format!("sakugame_backup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sakugame.db");
        let db = Db::open(&db_path).unwrap();
        db.with(|c| -> AppResult<()> {
            c.execute(
                "INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'测试仓库','Game','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // 拒绝覆盖当前正在使用的数据库
        assert!(backup_database_impl(&db, &db_path, &db_path).is_err());

        // 若目标已存在旧文件，也能安全覆盖导出
        let bak_path = dir.join("sakugame-backup.db");
        std::fs::write(&bak_path, b"old-garbage").unwrap();
        let size = backup_database_impl(&db, &db_path, &bak_path).unwrap();
        assert!(size > 0);

        let check_conn = rusqlite::Connection::open(&bak_path).unwrap();
        let repo_name: String = check_conn
            .query_row("SELECT name FROM repositories WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repo_name, "测试仓库");
        drop(check_conn);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_game_user_rating_validates_and_persists() {
        let (db, _dir) = temp_db("user_rating");
        let (_repo_id, game_id, _version_id) = seed_game_with_version(&db, "G0001", "G0001/v1");

        db.with(|c| {
            // 越界 / NaN 拒绝
            assert!(matches!(
                update_game_user_rating_in_conn(c, game_id, Some(-0.1)),
                Err(AppError::InvalidInput(_))
            ));
            assert!(matches!(
                update_game_user_rating_in_conn(c, game_id, Some(5.01)),
                Err(AppError::InvalidInput(_))
            ));
            assert!(matches!(
                update_game_user_rating_in_conn(c, game_id, Some(f64::NAN)),
                Err(AppError::InvalidInput(_))
            ));

            // 合法写入（含边界 0 与小数）
            update_game_user_rating_in_conn(c, game_id, Some(4.75))?;
            let sql = format!("{GAME_ROW_SQL} WHERE g.id=?1");
            let row = c.query_row(&sql, params![game_id], map_game_row)?;
            assert_eq!(row.user_rating, Some(4.75));

            update_game_user_rating_in_conn(c, game_id, Some(0.0))?;
            let row0 = c.query_row(&sql, params![game_id], map_game_row)?;
            assert_eq!(row0.user_rating, Some(0.0));

            // 清空回退为 None
            update_game_user_rating_in_conn(c, game_id, None)?;
            let row_none = c.query_row(&sql, params![game_id], map_game_row)?;
            assert_eq!(row_none.user_rating, None);

            // 不存在的游戏报错
            assert!(matches!(
                update_game_user_rating_in_conn(c, 99999, Some(3.0)),
                Err(AppError::GameNotFound(99999))
            ));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn repository_display_name_trims_custom_or_falls_back_to_drive() {
        use crate::models::NewLocator;
        let with_custom = NewRepository {
            name: Some("  主力游戏库  ".to_string()),
            share_name: None,
            relative_root: "Game".to_string(),
            locators: vec![NewLocator {
                kind: "drive".to_string(),
                path_template: r"Z:\Game".to_string(),
            }],
            storage_type: "hdd".to_string(),
        };
        assert_eq!(repository_display_name(&with_custom), "主力游戏库");

        let with_blank = NewRepository {
            name: Some("   ".to_string()),
            share_name: None,
            relative_root: "common".to_string(),
            locators: vec![NewLocator {
                kind: "drive".to_string(),
                path_template: r"G:\Games\Steam\steamapps\common".to_string(),
            }],
            storage_type: "ssd".to_string(),
        };
        assert_eq!(
            repository_display_name(&with_blank),
            r"G:\Games\Steam\steamapps\common"
        );
    }

    #[test]
    fn scan_slot_batch_exclusivity_and_cancel() {
        let db_dir = std::env::temp_dir().join(format!(
            "sakugame_scan_slot_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&db_dir).unwrap();
        let db = Db::open(&db_dir.join("test.db")).unwrap();
        let slot = Arc::new(Mutex::new(ScanSlot::default()));

        // 标记 batch_running 后，普通 begin_job 必须被 ScanBusy 拦截
        {
            let mut g = slot.lock().unwrap();
            g.batch_running = true;
        }
        assert!(matches!(begin_job(&db, &slot, 1), Err(AppError::ScanBusy)));

        // 批量子任务可正常获取槽位，并在 release_job 后释放
        let (job_id, control, _) = begin_batch_item_job(&slot, 1).unwrap();
        assert_eq!(control.signal(), scanner::ControlSignal::Continue);
        release_job(&slot, job_id);

        // batch_cancelled 置位后不可再分配子任务
        {
            let mut g = slot.lock().unwrap();
            g.batch_cancelled = true;
        }
        assert!(matches!(
            begin_batch_item_job(&slot, 2),
            Err(AppError::ScanBusy)
        ));

        let _ = std::fs::remove_dir_all(&db_dir);
    }
}
