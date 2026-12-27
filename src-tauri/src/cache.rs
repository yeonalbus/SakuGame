//! 缓存池：配置、容量记账、预检、对账、清理、池内路径约定。
//! 依据：DSPlans/Specs/MVPv2技术规格.md §5 / §7 / §8 / §10

use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::models::{CacheConfig, CacheUsage, PreflightReason, TransferPreflight};
use crate::scanner::extend_path;

/// 默认配额：10 GiB（只接受整数，前端换算 MB/GB）
pub const DEFAULT_QUOTA_BYTES: i64 = 10 * 1024 * 1024 * 1024;
/// 盘总容量的 10% 作为安全线
pub const SAFETY_PERCENT: i64 = 10;
/// 紧凑型的版本层通用占位符（定义 3.0）
pub const COMPACT_MARKER: &str = "SakuCompact";

const SETTING_ROOT: &str = "cache_pool_root";
const SETTING_QUOTA: &str = "cache_pool_quota_bytes";

// ---------------------------------------------------------------------------
// 配置
// ---------------------------------------------------------------------------

pub fn load_config(db: &Db) -> AppResult<CacheConfig> {
    let root = db.get_setting(SETTING_ROOT)?.filter(|s| !s.trim().is_empty());
    let quota = db
        .get_setting(SETTING_QUOTA)?
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_QUOTA_BYTES);
    Ok(CacheConfig {
        root,
        quota_bytes: quota,
    })
}

/// 池根绝对路径（未配置即报错）
pub fn pool_root(db: &Db) -> AppResult<PathBuf> {
    load_config(db)?
        .root
        .map(PathBuf::from)
        .ok_or(AppError::CacheNotConfigured)
}

/// 保存配置。校验顺序见技术规格 §5.1。
pub fn save_config(db: &Db, root: Option<&str>, quota_bytes: i64) -> AppResult<()> {
    if quota_bytes <= 0 {
        return Err(AppError::InvalidInput("缓存池容量必须为正整数".into()));
    }
    let current = load_config(db)?;
    let new_root = root.map(str::trim).filter(|s| !s.is_empty());

    let root_changed = match (&current.root, new_root) {
        (None, None) => false,
        (Some(a), Some(b)) => normalize_path(a) != normalize_path(b),
        _ => true,
    };

    if let Some(r) = new_root {
        let p = Path::new(r);
        if !p.is_absolute() {
            return Err(AppError::InvalidInput("缓存池路径必须是绝对路径".into()));
        }
        std::fs::create_dir_all(extend_path(p))
            .map_err(|e| AppError::InvalidInput(format!("缓存池路径不可用: {e}")))?;
        if path_inside_any_repository(db, r)? {
            return Err(AppError::PoolPathInsideRepository);
        }
    }
    if root_changed && new_root.is_some() && has_cache_or_tasks(db)? {
        return Err(AppError::CachePathLocked);
    }

    // 容量校验（缩容不低于已用；扩容后需留出安全线）
    if let Some(r) = new_root {
        let draft = CacheConfig {
            root: Some(r.to_string()),
            quota_bytes,
        };
        let u = usage_with(db, &draft)?;
        if quota_bytes < u.used_bytes {
            return Err(AppError::QuotaExceeded {
                required: u.used_bytes - quota_bytes,
                available: 0,
            });
        }
        let grow = quota_bytes - u.used_bytes;
        let room = (u.disk_free_bytes - u.safety_bytes).max(0);
        if grow > room {
            return Err(AppError::DiskExceeded {
                required: grow,
                available: room,
            });
        }
    }

    match new_root {
        Some(r) => db.set_setting(SETTING_ROOT, r)?,
        None => db.set_setting(SETTING_ROOT, "")?,
    }
    db.set_setting(SETTING_QUOTA, &quota_bytes.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 卷容量
// ---------------------------------------------------------------------------

/// 返回 (卷总容量, 卷剩余)。路径必须已存在。
#[cfg(windows)]
pub fn disk_space(path: &Path) -> AppResult<(i64, i64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(AppError::Io(std::io::Error::last_os_error()));
    }
    Ok((total as i64, free_to_caller as i64))
}

#[cfg(not(windows))]
pub fn disk_space(_path: &Path) -> AppResult<(i64, i64)> {
    Err(AppError::Internal("缓存池容量探测仅支持 Windows".into()))
}

// ---------------------------------------------------------------------------
// 容量记账
// ---------------------------------------------------------------------------

/// 已用 = 已完成缓存 + 在途任务（含预留），见技术规格 §5.2
pub fn used_bytes(db: &Db) -> AppResult<i64> {
    db.with(|conn| {
        let cached: i64 = conn.query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM cache_entries WHERE status='ok'",
            [],
            |r| r.get(0),
        )?;
        let inflight: i64 = conn.query_row(
            "SELECT COALESCE(SUM(total_bytes),0) FROM transfer_tasks
             WHERE status IN ('queued','running','paused')",
            [],
            |r| r.get(0),
        )?;
        Ok(cached + inflight)
    })
}

pub fn usage_with(db: &Db, cfg: &CacheConfig) -> AppResult<CacheUsage> {
    let used = used_bytes(db)?;
    let (total, free) = match &cfg.root {
        Some(r) => disk_space(Path::new(r))?,
        None => (0, 0),
    };
    let safety = total * SAFETY_PERCENT / 100;
    Ok(CacheUsage {
        quota_bytes: cfg.quota_bytes,
        used_bytes: used,
        free_bytes: cfg.quota_bytes - used,
        disk_total_bytes: total,
        disk_free_bytes: free,
        safety_bytes: safety,
        available_bytes: free - safety,
    })
}

pub fn usage(db: &Db) -> AppResult<CacheUsage> {
    let cfg = load_config(db)?;
    usage_with(db, &cfg)
}

// ---------------------------------------------------------------------------
// v0.8.0：入库（archive）容量口径
// ---------------------------------------------------------------------------

/// 汇总同一目标 HDD 仓库的在途写入体积：
/// `archive`（`target_repository_id = 目标仓库`）与 `writeback`（`repository_id = 目标仓库`），
/// 状态包含 `queued` / `running` / `paused` / `waiting_confirm`，
/// 按 `max(total_bytes - written_bytes, 0)` 求和。
pub fn pending_write_bytes(db: &Db, target_repo_id: i64) -> AppResult<i64> {
    db.with(|conn| {
        let pending: i64 = conn.query_row(
            "SELECT COALESCE(SUM(MAX(total_bytes - written_bytes, 0)), 0)
             FROM transfer_tasks
             WHERE status IN ('queued','running','paused','waiting_confirm')
               AND ((direction='archive' AND target_repository_id=?1)
                 OR (direction='writeback' AND repository_id=?1))",
            params![target_repo_id],
            |r| r.get(0),
        )?;
        Ok(pending.max(0))
    })
}

/// 判断缓存池是否足以容纳 `required_bytes`：`None` = 可容纳；`Some(原因)` = 不可容纳。
/// 同时考虑配额余量与卷可用空间（含安全线），与 `usage_with` 口径一致。
pub fn pool_capacity_reason(db: &Db, required_bytes: i64) -> AppResult<Option<String>> {
    let cfg = load_config(db)?;
    if cfg.root.is_none() {
        return Ok(Some("未配置缓存池，无法选择「移入缓存池」".into()));
    }
    let u = usage_with(db, &cfg)?;
    let quota_room = u.quota_bytes - u.used_bytes;
    if required_bytes > quota_room {
        return Ok(Some(format!(
            "缓存池配额不足：需要 {required_bytes} 字节，剩余配额 {quota_room} 字节"
        )));
    }
    if required_bytes > u.available_bytes {
        return Ok(Some(format!(
            "缓存池所在卷可用空间不足：需要 {required_bytes} 字节，可用 {} 字节",
            u.available_bytes
        )));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// 预检
// ---------------------------------------------------------------------------

pub struct VersionMeta {
    pub game_id: i64,
    pub repository_id: i64,
    pub game_rel: String,
    pub version_rel: String,
    pub game_type: String,
    pub layout: String,
    pub version_status: String,
    pub game_name: String,
    pub version_label: String,
    /// 缓存池槽位号（repositories.cache_slot）
    pub repo_slot: i64,
    /// v0.7.0：所属仓库存储类型（`hdd` / `ssd`）；`ssd` 一律拒绝缓存池操作
    pub storage_type: String,
}

pub fn load_version_meta(db: &Db, version_id: i64) -> AppResult<VersionMeta> {
    db.with(|conn| {
        conn.query_row(
            "SELECT g.id, g.repository_id, g.relative_path, v.relative_path, v.game_type,
                    g.layout, v.status, g.display_name, v.version_label,
                    COALESCE(r.cache_slot, r.id), r.storage_type
             FROM game_versions v
             JOIN games g ON g.id = v.game_id
             JOIN repositories r ON r.id = g.repository_id
             WHERE v.id=?1",
            params![version_id],
            |r| {
                Ok(VersionMeta {
                    game_id: r.get(0)?,
                    repository_id: r.get(1)?,
                    game_rel: r.get(2)?,
                    version_rel: r.get(3)?,
                    game_type: r.get(4)?,
                    layout: r.get(5)?,
                    version_status: r.get(6)?,
                    game_name: r.get(7)?,
                    version_label: r.get(8)?,
                    repo_slot: r.get(9)?,
                    storage_type: r.get(10)?,
                })
            },
        )
        .optional()?
        .ok_or(AppError::VersionNotFound(version_id))
    })
}

/// 预检：纯读，不预留。`version_root` 为版本层根绝对路径（v2.1：由锚点定位得出）。
pub fn preflight(
    db: &Db,
    version_id: i64,
    version_root: &Path,
) -> AppResult<TransferPreflight> {
    let cfg = load_config(db)?;
    let meta = load_version_meta(db, version_id)?;
    let u = usage_with(db, &cfg)?;
    let quota_room = u.quota_bytes - u.used_bytes;

    let mut required = 0i64;
    let mut reason = None;

    if cfg.root.is_none() {
        reason = Some(PreflightReason::PoolNotConfigured);
    } else if meta.version_status != "ok" {
        reason = Some(PreflightReason::InvalidVersion);
    } else if meta.game_type == "archive" {
        reason = Some(PreflightReason::ArchiveUnsupported);
    } else if is_cached(db, version_id)? {
        reason = Some(PreflightReason::AlreadyCached);
    } else {
        let src = version_root.to_path_buf();
        required = sum_tree(&src)?.0;
        if required > quota_room {
            reason = Some(PreflightReason::QuotaExceeded);
        } else if required > u.available_bytes {
            reason = Some(PreflightReason::DiskExceeded);
        }
    }

    Ok(TransferPreflight {
        ok: reason.is_none(),
        reason,
        required_bytes: required,
        available_quota_bytes: quota_room,
        available_disk_bytes: u.available_bytes,
    })
}

pub fn is_cached(db: &Db, version_id: i64) -> AppResult<bool> {
    db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cache_entries WHERE version_id=?1 AND status='ok'",
            params![version_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    })
}

// ---------------------------------------------------------------------------
// 池内路径约定
// ---------------------------------------------------------------------------

/// 缓存池槽位号 → 目录名（`R01`），不循环；槽位号由 `alloc_slot` 分配
pub fn repo_no(slot: i64) -> String {
    format!("R{:02}", slot)
}

/// 分配最小可用槽位号（删库后空号复用，避免历史删除造成跳号）
pub fn alloc_slot(db: &Db) -> AppResult<i64> {
    db.with(|conn| {
        let mut stmt =
            conn.prepare("SELECT cache_slot FROM repositories WHERE cache_slot IS NOT NULL")?;
        let it = stmt.query_map([], |r| r.get(0))?;
        let mut used: Vec<i64> = it.filter_map(|r| r.ok()).collect();
        used.sort_unstable();
        let mut n = 1i64;
        while used.contains(&n) {
            n += 1;
        }
        Ok(n)
    })
}

/// 池内相对路径（不含池根），见技术规格 §2.1
pub fn dest_rel(meta: &VersionMeta) -> String {
    let game_layer = last_segment(&meta.game_rel);
    if meta.layout == "compact" {
        format!(
            "{}/{}/{}",
            repo_no(meta.repo_slot),
            game_layer,
            COMPACT_MARKER
        )
    } else {
        format!(
            "{}/{}/{}",
            repo_no(meta.repo_slot),
            game_layer,
            last_segment(&meta.version_rel)
        )
    }
}

/// 仓库槽位目录（删仓库时整体清理）
pub fn repo_dir(root: &Path, repo_slot: i64) -> PathBuf {
    root.join(repo_no(repo_slot))
}

// ---------------------------------------------------------------------------
// 池内锚点检索与统一路径解析
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDirResolution {
    NotCached,
    Found {
        root: PathBuf,
        dest_rel: String,
        recovered: bool,
    },
    Missing {
        dest_rel: String,
    },
}

fn cache_anchor_matches(dir: &Path, version_uuid: &str) -> bool {
    crate::anchor::read_anchor(&crate::anchor::anchor_path(dir))
        .map(|a| a.version_uuid == version_uuid)
        .unwrap_or(false)
}

fn strip_extended_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn rel_under_pool(pool: &Path, dir: &Path) -> Option<String> {
    let clean_pool = strip_extended_prefix(pool);
    let clean_dir = strip_extended_prefix(dir);
    let rel = clean_dir.strip_prefix(&clean_pool).ok()?;
    let rel_str = rel
        .to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();
    if rel_str.is_empty() {
        None
    } else {
        Some(rel_str)
    }
}

/// 在缓存池根目录下浅层检索（最多 3 层）携带指定 `version_uuid` 的 `.SakuAnchor.json`。
/// 跳过以 `.` 开头的隐藏/临时目录（如 `.waiting`），绝不递归游戏本体深层目录。
pub fn find_cache_dir_by_anchor(pool: &Path, version_uuid: &str) -> Option<(PathBuf, String)> {
    if version_uuid.is_empty() || !extend_path(pool).is_dir() {
        return None;
    }
    let l1_entries = std::fs::read_dir(extend_path(pool)).ok()?;
    for e1 in l1_entries.flatten() {
        let p1 = e1.path();
        if !extend_path(&p1).is_dir()
            || e1.file_name().to_string_lossy().starts_with('.')
        {
            continue;
        }
        if cache_anchor_matches(&p1, version_uuid) {
            if let Some(rel) = rel_under_pool(pool, &p1) {
                return Some((join_rel(pool, &rel), rel));
            }
        }
        let Ok(l2_entries) = std::fs::read_dir(extend_path(&p1)) else {
            continue;
        };
        for e2 in l2_entries.flatten() {
            let p2 = e2.path();
            if !extend_path(&p2).is_dir()
                || e2.file_name().to_string_lossy().starts_with('.')
            {
                continue;
            }
            if cache_anchor_matches(&p2, version_uuid) {
                if let Some(rel) = rel_under_pool(pool, &p2) {
                    return Some((join_rel(pool, &rel), rel));
                }
            }
            let Ok(l3_entries) = std::fs::read_dir(extend_path(&p2)) else {
                continue;
            };
            for e3 in l3_entries.flatten() {
                let p3 = e3.path();
                if !extend_path(&p3).is_dir()
                    || e3.file_name().to_string_lossy().starts_with('.')
                {
                    continue;
                }
                if cache_anchor_matches(&p3, version_uuid) {
                    if let Some(rel) = rel_under_pool(pool, &p3) {
                        return Some((join_rel(pool, &rel), rel));
                    }
                }
            }
        }
    }
    None
}

/// 统一解析已缓存版本的缓存池目录：
/// 1. 快路径：`dest_rel` 对应目录存在 → 直接返回（绝不扫锚点）；
/// 2. 锚点兜底：按 `version_uuid` 在缓存池浅层找回并写回 `cache_entries.dest_rel`；
/// 3. 均未命中 → `Missing`。
pub fn resolve_cache_version_root(db: &Db, version_id: i64) -> AppResult<CacheDirResolution> {
    let pool = pool_root(db)?;
    let row: Option<(i64, String, String)> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT ce.id, ce.dest_rel, COALESCE(v.version_uuid, '')
                 FROM cache_entries ce
                 JOIN game_versions v ON v.id = ce.version_id
                 WHERE ce.version_id=?1 AND ce.status='ok'",
                params![version_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    })?;
    let Some((entry_id, dest_rel, version_uuid)) = row else {
        return Ok(CacheDirResolution::NotCached);
    };
    let candidate = join_rel(&pool, &dest_rel);
    if extend_path(&candidate).is_dir() {
        return Ok(CacheDirResolution::Found {
            root: candidate,
            dest_rel,
            recovered: false,
        });
    }
    if !version_uuid.is_empty() {
        if let Some((new_root, new_rel)) = find_cache_dir_by_anchor(&pool, &version_uuid) {
            db.with(|conn| {
                conn.execute(
                    "UPDATE cache_entries SET dest_rel=?1, last_verified_at=?2 WHERE id=?3",
                    params![new_rel, Db::now(), entry_id],
                )?;
                Ok(())
            })?;
            crate::logger::info(
                "cache",
                &format!(
                    "缓存池目录已通过锚点找回并更新路径 version_id={version_id}: {dest_rel} -> {new_rel}"
                ),
            );
            return Ok(CacheDirResolution::Found {
                root: new_root,
                dest_rel: new_rel,
                recovered: true,
            });
        }
    }
    Ok(CacheDirResolution::Missing { dest_rel })
}

// ---------------------------------------------------------------------------
// 对账与清理
// ---------------------------------------------------------------------------

/// 启动对账：记录在、目录不在 → 先按池内锚点找回，仍找不到再置 missing
pub fn reconcile(db: &Db) -> AppResult<()> {
    let cfg = load_config(db)?;
    let Some(root) = cfg.root else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let rows: Vec<(i64, i64, String, String)> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT ce.id, ce.version_id, ce.dest_rel, COALESCE(v.version_uuid, '')
             FROM cache_entries ce
             JOIN game_versions v ON v.id = ce.version_id
             WHERE ce.status='ok'",
        )?;
        let it = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    for (id, version_id, rel, version_uuid) in rows {
        let dir = join_rel(&root, &rel);
        if !extend_path(&dir).is_dir() {
            if !version_uuid.is_empty() {
                if let Some((_, new_rel)) = find_cache_dir_by_anchor(&root, &version_uuid) {
                    db.with(|conn| {
                        conn.execute(
                            "UPDATE cache_entries SET dest_rel=?1, last_verified_at=?2 WHERE id=?3",
                            params![new_rel, Db::now(), id],
                        )?;
                        Ok(())
                    })?;
                    crate::logger::info(
                        "cache",
                        &format!(
                            "启动对账通过锚点找回缓存目录 version_id={version_id}: {rel} -> {new_rel}"
                        ),
                    );
                    continue;
                }
            }
            db.with(|conn| {
                conn.execute(
                    "UPDATE cache_entries SET status='missing', last_verified_at=?1 WHERE id=?2",
                    params![Db::now(), id],
                )?;
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// 校验单个版本的缓存记录，返回是否 ok（顺带落库 missing）
pub fn verify_cached(db: &Db, version_id: i64) -> AppResult<Option<bool>> {
    let cfg = load_config(db)?;
    let row: Option<(i64, String, String)> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT id, dest_rel, status FROM cache_entries WHERE version_id=?1",
                params![version_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    })?;
    let Some((id, rel, status)) = row else {
        return Ok(None);
    };
    if status != "ok" {
        return Ok(Some(false));
    }
    let exists = cfg
        .root
        .map(|root| join_rel(Path::new(&root), &rel).exists())
        .unwrap_or(false);
    if !exists {
        db.with(|conn| {
            conn.execute(
                "UPDATE cache_entries SET status='missing', last_verified_at=?1 WHERE id=?2",
                params![Db::now(), id],
            )?;
            Ok(())
        })?;
        return Ok(Some(false));
    }
    Ok(Some(true))
}

/// 从缓存池移除（只删池内副本，不碰仓库）
pub fn remove_cache(db: &Db, version_id: i64) -> AppResult<()> {
    if has_active_task(db, version_id)? {
        return Err(AppError::CacheRemoveBusy);
    }
    let cfg = load_config(db)?;
    let entry: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT dest_rel FROM cache_entries WHERE version_id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?)
    })?;
    let Some(rel) = entry else {
        return Ok(());
    };
    if let Some(root) = cfg.root {
        let dir = join_rel(Path::new(&root), &rel);
        if dir.exists() {
            std::fs::remove_dir_all(extend_path(&dir))
                .map_err(|e| AppError::InvalidInput(format!("删除缓存目录失败: {e}")))?;
        }
    }
    db.with(|conn| {
        conn.execute(
            "DELETE FROM cache_entries WHERE version_id=?1",
            params![version_id],
        )?;
        Ok(())
    })?;
    Ok(())
}

pub fn has_active_task(db: &Db, version_id: i64) -> AppResult<bool> {
    db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks
             WHERE version_id=?1 AND status IN ('queued','running','paused','waiting_confirm')",
            params![version_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    })
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

fn last_segment(rel: &str) -> String {
    rel.replace('\\', "/")
        .trim_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(rel)
        .to_string()
}

pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

/// 比较用路径分量表：去 Windows 扩展长度前缀（`\\?\` / `\\?\UNC\`）、
/// 统一分隔符为 `\`、去末尾斜杠、Windows 下忽略大小写，最后按 `\` 切分。
///
/// 按**分量**而不是字符串前缀比较，才能避免 `D:\Game` 被误判为 `D:\Games` 的父目录。
fn path_components(path: &Path) -> Vec<String> {
    let mut text = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        // `\\?\C:\x` → `C:\x`；`\\?\UNC\server\share` → `\\server\share`
        text = match rest.strip_prefix("UNC\\") {
            Some(unc) => format!(r"\\{unc}"),
            None => rest.to_string(),
        };
    }
    let trimmed = text.trim_end_matches('\\');
    let text = if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_string()
    };
    text.split('\\')
        .filter(|seg| !seg.is_empty())
        .map(str::to_string)
        .collect()
}

/// 两个路径是否相同或互为父子目录（v0.7.0：仓库路径 ↔ 缓存池路径的双向冲突校验）。
///
/// 覆盖 `\\?\` 扩展前缀、`/` 与 `\` 混用、末尾斜杠、Windows 大小写差异；
/// `D:\Game` 与 `D:\Games` 这类前缀相似但并非父子目录的路径返回 `false`。
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ca = path_components(a);
    let cb = path_components(b);
    if ca.is_empty() || cb.is_empty() {
        return false;
    }
    let (shorter, longer) = if ca.len() <= cb.len() {
        (&ca, &cb)
    } else {
        (&cb, &ca)
    };
    longer
        .iter()
        .zip(shorter.iter())
        .all(|(outer, inner)| outer == inner)
}

/// 递归统计（字节, 文件数）。跳过失败项会掩盖问题，此处直接报错，由调用方决定提示。
pub fn sum_tree(root: &Path) -> AppResult<(i64, i64)> {
    let mut bytes = 0i64;
    let mut files = 0i64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(extend_path(&dir))?;
        for entry in entries {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                bytes += meta.len() as i64;
                files += 1;
            }
        }
    }
    Ok((bytes, files))
}

fn normalize_path(s: &str) -> String {
    s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

fn is_inside(child: &str, parent: &str) -> bool {
    let c = normalize_path(child);
    let p = normalize_path(parent);
    if p.is_empty() {
        return false;
    }
    c == p || c.starts_with(&format!("{p}\\"))
}

fn path_inside_any_repository(db: &Db, pool: &str) -> AppResult<bool> {
    let templates: Vec<String> = db.with(|conn| {
        let mut stmt = conn.prepare("SELECT path_template FROM repository_locators")?;
        let it = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    Ok(templates.iter().any(|t| is_inside(pool, t)))
}

fn has_cache_or_tasks(db: &Db) -> AppResult<bool> {
    db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM cache_entries WHERE status='ok')
                  + (SELECT COUNT(*) FROM transfer_tasks
                     WHERE status IN ('queued','running','paused'))",
            [],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    })
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_no_padding() {
        assert_eq!(repo_no(1), "R01");
        assert_eq!(repo_no(42), "R42");
        assert_eq!(repo_no(100), "R100");
    }

    #[test]
    fn path_prefix_logic() {
        assert!(is_inside(r"D:\Cache\Game", r"D:\Cache"));
        assert!(is_inside(r"D:\Cache", r"D:\Cache"));
        assert!(!is_inside(r"D:\Cache2\Game", r"D:\Cache"));
        assert!(is_inside("d:/cache/game", "D:\\CACHE"));
    }

    #[test]
    fn compacet_marker_in_dest() {
        let meta = VersionMeta {
            game_id: 1,
            repository_id: 7,
            game_rel: "St234567".into(),
            version_rel: "St234567".into(),
            game_type: "folder".into(),
            layout: "compact".into(),
            version_status: "ok".into(),
            game_name: "game".into(),
            version_label: "St234567".into(),
            repo_slot: 7,
            storage_type: "hdd".into(),
        };
        assert_eq!(dest_rel(&meta), "R07/St234567/SakuCompact");
    }

    #[test]
    fn standard_dest_uses_version_layer() {
        let meta = VersionMeta {
            game_id: 1,
            repository_id: 3,
            game_rel: "G123456".into(),
            version_rel: "G123456/GV1".into(),
            game_type: "folder".into(),
            layout: "standard".into(),
            version_status: "ok".into(),
            game_name: "G123456".into(),
            version_label: "GV1".into(),
            repo_slot: 3,
            storage_type: "hdd".into(),
        };
        assert_eq!(dest_rel(&meta), "R03/G123456/GV1");
    }

    // ---- v0.7.0：仓库路径 ↔ 缓存池路径双向重叠校验 ----

    #[test]
    fn paths_overlap_same_and_case_insensitive() {
        assert!(paths_overlap(Path::new(r"D:\Cache"), Path::new(r"D:\Cache")));
        // Windows 下忽略大小写；非 Windows 走大小写敏感分支，避免测试假绿
        assert_eq!(
            paths_overlap(Path::new(r"d:\cache"), Path::new(r"D:\CACHE")),
            cfg!(windows)
        );
    }

    #[test]
    fn paths_overlap_strips_extended_prefix_and_trailing_slash() {
        assert!(paths_overlap(Path::new(r"\\?\D:\Cache\Pool"), Path::new(r"D:\Cache\Pool")));
        assert!(paths_overlap(Path::new(r"D:\Cache\Pool\"), Path::new(r"D:\Cache\Pool")));
        assert!(paths_overlap(Path::new("D:/Cache/Pool"), Path::new(r"D:\Cache\Pool")));
        // UNC 扩展前缀
        assert!(paths_overlap(
            Path::new(r"\\?\UNC\srv\share\pool"),
            Path::new(r"\\srv\share\pool")
        ));
    }

    #[test]
    fn paths_overlap_parent_and_child_both_ways() {
        assert!(paths_overlap(Path::new(r"D:\Cache"), Path::new(r"D:\Cache\Pool")));
        assert!(paths_overlap(Path::new(r"D:\Cache\Pool"), Path::new(r"D:\Cache")));
        assert!(paths_overlap(Path::new(r"D:\Cache\a\b"), Path::new(r"D:\Cache")));
        assert!(!paths_overlap(Path::new(r"D:\Cache"), Path::new(r"D:\Cache2")));
    }

    #[test]
    fn paths_overlap_similar_prefix_is_not_parent() {
        // 前缀字符串相似但不是父子目录
        assert!(!paths_overlap(Path::new(r"D:\Game"), Path::new(r"D:\Games")));
        assert!(!paths_overlap(Path::new(r"D:\Games"), Path::new(r"D:\Game")));
        assert!(!paths_overlap(Path::new(r"D:\Game"), Path::new(r"D:\Game2\Pool")));
    }
}
