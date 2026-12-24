//! v0.3.0：在线元数据爬取、媒体本地化、冲突比对与生命周期管理。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use reqwest::blocking::Client;
use reqwest::Proxy;
use rusqlite::{params, Connection, OptionalExtension};
use scraper::{ElementRef, Html, Node, Selector};
use serde_json::Value;
use tauri::{AppHandle, Emitter};

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::locator;
use crate::models::{
    GameMetadata, GameMetadataPatch, MetadataChangelogItem, MetadataConflictChoice,
    MetadataConflictField, MetadataCreators, MetadataDetailSection, MetadataFetchOutcome,
    MetadataImageAsset, MetadataProgressEvent, MetadataSearchItem, MetadataVideoAsset,
    MetaImageKind, NetworkConfig, SearchHint, VideoAvailability,
};
use crate::scanner;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const ONLINE_IMAGE_TIMEOUT_SECS: u64 = 30;
const ONLINE_IMAGE_MAX_BYTES: usize = 20 * 1024 * 1024;
const ONLINE_IMAGE_ACCEPT: &str = "image/avif,image/webp,image/apng,image/*,*/*;q=0.8";

/// 冲突确认等待中的暂存会话
#[derive(Debug, Clone)]
pub struct PendingMetaSession {
    pub game_id: i64,
    pub repository_id: i64,
    pub game_uuid: String,
    pub staging_dir: PathBuf,
    pub merged_auto: GameMetadata,
    pub candidate_new: GameMetadata,
    pub conflict_keys: Vec<String>,
}

// ---------------------------------------------------------------------------
// 网络配置与代理客户端
// ---------------------------------------------------------------------------

pub fn get_network_config(db: &Db) -> AppResult<NetworkConfig> {
    let proxy_mode = db
        .get_setting("network_proxy_mode")?
        .unwrap_or_else(|| "manual".to_string());
    let proxy_addr = db
        .get_setting("network_proxy_addr")?
        .unwrap_or_else(|| "127.0.0.1:7897".to_string());
    let download_video = db
        .get_setting("network_download_video")?
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    // v0.4.0：允许自签证书（兼容加速器）
    let allow_insecure_tls = db
        .get_setting("network_allow_insecure_tls")?
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    Ok(NetworkConfig {
        proxy_mode,
        proxy_addr,
        download_video,
        allow_insecure_tls,
    })
}

pub fn set_network_config(db: &Db, cfg: &NetworkConfig) -> AppResult<()> {
    let mode = if cfg.proxy_mode == "system" {
        "system"
    } else {
        "manual"
    };
    let addr = cfg.proxy_addr.trim();
    if mode == "manual" && addr.is_empty() {
        return Err(AppError::InvalidInput("代理地址不能为空".into()));
    }
    db.set_setting("network_proxy_mode", mode)?;
    db.set_setting(
        "network_proxy_addr",
        if addr.is_empty() {
            "127.0.0.1:7897"
        } else {
            addr
        },
    )?;
    db.set_setting(
        "network_download_video",
        if cfg.download_video { "1" } else { "0" },
    )?;
    db.set_setting(
        "network_allow_insecure_tls",
        if cfg.allow_insecure_tls { "1" } else { "0" },
    )?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn read_windows_system_proxy() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_SZ,
    };

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\0"
        .encode_utf16()
        .collect();
    let mut hkey = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }

    let mut enable: u32 = 0;
    let mut enable_len: u32 = std::mem::size_of::<u32>() as u32;
    let mut enable_type: u32 = 0;
    let enable_name: Vec<u16> = "ProxyEnable\0".encode_utf16().collect();
    let rc_en = unsafe {
        RegQueryValueExW(
            hkey,
            enable_name.as_ptr(),
            std::ptr::null_mut(),
            &mut enable_type,
            &mut enable as *mut u32 as *mut u8,
            &mut enable_len,
        )
    };
    if rc_en != 0 || enable_type != REG_DWORD || enable == 0 {
        unsafe { RegCloseKey(hkey) };
        return None;
    }

    let mut buf = vec![0u16; 512];
    let mut buf_bytes: u32 = (buf.len() * 2) as u32;
    let mut srv_type: u32 = 0;
    let srv_name: Vec<u16> = "ProxyServer\0".encode_utf16().collect();
    let rc_srv = unsafe {
        RegQueryValueExW(
            hkey,
            srv_name.as_ptr(),
            std::ptr::null_mut(),
            &mut srv_type,
            buf.as_mut_ptr() as *mut u8,
            &mut buf_bytes,
        )
    };
    unsafe { RegCloseKey(hkey) };

    if rc_srv != 0 || srv_type != REG_SZ {
        return None;
    }
    let char_len = (buf_bytes as usize) / 2;
    let raw = String::from_utf16_lossy(&buf[..char_len])
        .trim_end_matches('\0')
        .trim()
        .to_string();
    if raw.is_empty() {
        return None;
    }
    // 兼容 "http=127.0.0.1:7897;https=127.0.0.1:7897" 或纯 "127.0.0.1:7897"
    if raw.contains('=') {
        for part in raw.split(';') {
            if let Some(rest) = part.strip_prefix("https=").or_else(|| part.strip_prefix("http=")) {
                return Some(normalize_proxy_url(rest));
            }
        }
        None
    } else {
        Some(normalize_proxy_url(&raw))
    }
}

#[cfg(not(target_os = "windows"))]
fn read_windows_system_proxy() -> Option<String> {
    None
}

fn normalize_proxy_url(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("socks5://") {
        t.to_string()
    } else {
        format!("http://{t}")
    }
}

pub fn build_client(cfg: &NetworkConfig, timeout_secs: u64) -> AppResult<Client> {
    let mut builder = Client::builder()
        .user_agent(UA)
        .cookie_store(true)
        .connect_timeout(Duration::from_secs(timeout_secs.min(12)))
        .timeout(Duration::from_secs(timeout_secs));

    // v0.4.0：「允许自签证书」开关（SteamTools 等加速器会 MITM 证书，默认关闭）
    if cfg.allow_insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }

    if cfg.proxy_mode == "system" {
        if let Some(p) = read_windows_system_proxy() {
            let proxy = Proxy::all(&p).map_err(|e| AppError::Network(e.to_string()))?;
            builder = builder.proxy(proxy);
        }
    } else {
        let addr = cfg.proxy_addr.trim();
        if !addr.is_empty() {
            let url = normalize_proxy_url(addr);
            let proxy = Proxy::all(&url).map_err(|e| AppError::Network(e.to_string()))?;
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| AppError::Network(format!("构建 HTTP 客户端失败: {e}")))
}

// ---------------------------------------------------------------------------
// SakuMeta 路径管理
// ---------------------------------------------------------------------------

pub fn saku_meta_root() -> AppResult<PathBuf> {
    let exe = std::env::current_exe().map_err(AppError::Io)?;
    let dir = exe
        .parent()
        .ok_or_else(|| AppError::Internal("无法定位 sakugame.exe 所在目录".into()))?;
    Ok(dir.join("SakuMeta"))
}

pub fn repo_meta_dir(repo_id: i64) -> AppResult<PathBuf> {
    Ok(saku_meta_root()?.join(repo_id.to_string()))
}

pub fn game_meta_dir(repo_id: i64, game_uuid: &str) -> AppResult<PathBuf> {
    Ok(repo_meta_dir(repo_id)?.join(game_uuid))
}

/// 书架（收藏夹）自定义封面缓存目录：`SakuMeta/bookshelf`
pub fn bookshelf_meta_dir() -> AppResult<PathBuf> {
    Ok(saku_meta_root()?.join("bookshelf"))
}

/// 清理某收藏夹在 `SakuMeta/bookshelf` 下的所有旧扩展名封面文件
pub fn remove_bookshelf_cover(collection_id: i64) {
    let Ok(dir) = bookshelf_meta_dir() else {
        return;
    };
    for ext in DETAIL_IMAGE_EXTS {
        let candidate = dir.join(format!("{collection_id}.{ext}"));
        if candidate.is_file() {
            let _ = fs::remove_file(scanner::extend_path(&candidate));
        }
    }
}

/// 将用户选择的图片导入 `SakuMeta/bookshelf/{collection_id}.{ext}`，返回落盘后的绝对路径
pub fn import_bookshelf_cover(collection_id: i64, source: &Path) -> AppResult<String> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !DETAIL_IMAGE_EXTS.contains(&ext.as_str()) {
        return Err(AppError::InvalidInput(format!(
            "不支持的图片格式：{ext}（仅支持 jpg / png / webp / gif / bmp）"
        )));
    }
    if !source.is_file() {
        return Err(AppError::InvalidInput(format!(
            "图片不存在：{}",
            source.to_string_lossy()
        )));
    }
    let dir = bookshelf_meta_dir()?;
    fs::create_dir_all(scanner::extend_path(&dir))?;
    let dest = dir.join(format!("{collection_id}.{ext}"));
    if source == dest {
        return Ok(dest.to_string_lossy().to_string());
    }
    remove_bookshelf_cover(collection_id);
    fs::copy(scanner::extend_path(source), scanner::extend_path(&dest))?;
    Ok(dest.to_string_lossy().to_string())
}

pub fn cleanup_repo_meta(repo_id: i64) {
    if let Ok(dir) = repo_meta_dir(repo_id) {
        if dir.exists() {
            let _ = fs::remove_dir_all(scanner::extend_path(&dir));
        }
    }
}

/// 指定 meta_root 下清理某游戏的在线元数据目录（v0.8.0：供入库提交与单测复用）
pub(crate) fn cleanup_game_meta_in(meta_root: &Path, repo_id: i64, game_uuid: &str) {
    if game_uuid.trim().is_empty() {
        return;
    }
    let dir = meta_root.join(repo_id.to_string()).join(game_uuid);
    if scanner::extend_path(&dir).exists() {
        let _ = fs::remove_dir_all(scanner::extend_path(&dir));
    }
}

pub fn cleanup_game_meta(repo_id: i64, game_uuid: &str) {
    if let Ok(root) = saku_meta_root() {
        cleanup_game_meta_in(&root, repo_id, game_uuid);
    }
}

// ---------------------------------------------------------------------------
// v0.6.0 v2：「我的随笔」本地配图（独立子树，与在线元数据媒体彻底隔离）
// ---------------------------------------------------------------------------

/// 随笔配图子树名。挂在 `SakuMeta/<repo_id>/` 下、与 `game_meta_dir` **平级**，
/// 因此 `cleanup_unused_media` 的遍历永远碰不到它，元数据下载不会误删随笔配图。
const USER_NOTES_DIR: &str = "user_notes";
/// 随笔配图图片子目录（预留其它随笔素材的扩展位）
const USER_NOTES_IMAGE_DIR: &str = "images";

/// 随笔配图根目录（历史旧布局兼容用）：`SakuMeta/<repo_id>/user_notes/`
pub fn repo_user_notes_dir(repo_id: i64) -> AppResult<PathBuf> {
    Ok(repo_meta_dir(repo_id)?.join(USER_NOTES_DIR))
}

/// 某游戏的随笔配图目录：`SakuMeta/<repo_id>/<game_uuid>/user_notes/images/`
pub fn user_notes_dir(repo_id: i64, game_uuid: &str) -> AppResult<PathBuf> {
    Ok(game_meta_dir(repo_id, game_uuid)?
        .join(USER_NOTES_DIR)
        .join(USER_NOTES_IMAGE_DIR))
}

/// 导入随笔本地配图：校验格式与存在性，复制到随笔目录并返回落盘绝对路径。
pub fn import_user_note_image(
    repo_id: i64,
    game_uuid: &str,
    source: &Path,
) -> AppResult<String> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !DETAIL_IMAGE_EXTS.contains(&ext.as_str()) {
        return Err(AppError::InvalidInput(format!(
            "不支持的图片格式：{ext}（仅支持 jpg / png / webp / gif / bmp）"
        )));
    }
    if !source.is_file() {
        return Err(AppError::InvalidInput(format!(
            "图片不存在：{}",
            source.to_string_lossy()
        )));
    }
    let dir = user_notes_dir(repo_id, game_uuid)?;
    fs::create_dir_all(scanner::extend_path(&dir))?;
    let dest = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
    fs::copy(scanner::extend_path(source), scanner::extend_path(&dest))?;
    Ok(dest.to_string_lossy().to_string())
}

/// 清理随笔配图目录下已不再被引用的孤立图片，保留 `keep` 中列出的文件；返回删除数量。
pub fn cleanup_unused_user_note_images(
    repo_id: i64,
    game_uuid: &str,
    keep: &HashSet<String>,
) -> usize {
    let Ok(dir) = user_notes_dir(repo_id, game_uuid) else {
        return 0;
    };
    if !dir.exists() {
        return 0;
    }
    let keep_keys: HashSet<String> = keep.iter().map(|p| normalize_media_path_key(p)).collect();
    let Ok(entries) = fs::read_dir(scanner::extend_path(&dir)) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() || keep_keys.contains(&normalize_media_path_key(&path.to_string_lossy())) {
            continue;
        }
        if fs::remove_file(scanner::extend_path(&path)).is_ok() {
            removed += 1;
        }
    }
    removed
}

// ---------------------------------------------------------------------------
// v1.0.0：全局便签本地配图（独立目录 `SakuMeta/Notes/`）
// ---------------------------------------------------------------------------

const GLOBAL_NOTES_DIR: &str = "Notes";

/// 全局便签配图目录：`SakuMeta/Notes/`
pub fn global_notes_dir() -> AppResult<PathBuf> {
    Ok(saku_meta_root()?.join(GLOBAL_NOTES_DIR))
}

/// 导入全局便签本地配图：校验格式与存在性，复制到 `SakuMeta/Notes/{uuid}.{ext}`，返回绝对路径。
pub fn import_global_note_image(source: &Path) -> AppResult<String> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !DETAIL_IMAGE_EXTS.contains(&ext.as_str()) {
        return Err(AppError::InvalidInput(format!(
            "不支持的图片格式：{ext}（仅支持 jpg / png / webp / gif / bmp）"
        )));
    }
    if !source.is_file() {
        return Err(AppError::InvalidInput(format!(
            "图片不存在：{}",
            source.to_string_lossy()
        )));
    }
    let dir = global_notes_dir()?;
    fs::create_dir_all(scanner::extend_path(&dir))?;
    let dest = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
    fs::copy(scanner::extend_path(source), scanner::extend_path(&dest))?;
    Ok(dest.to_string_lossy().to_string())
}

/// 指定目录下清理全局便签不再被引用的孤立图片，保留 `keep` 中列出的文件；返回删除数量。
pub(crate) fn cleanup_unused_global_note_images_in(
    dir: &Path,
    keep: &HashSet<String>,
) -> usize {
    if !dir.exists() {
        return 0;
    }
    let keep_keys: HashSet<String> = keep.iter().map(|p| normalize_media_path_key(p)).collect();
    let Ok(entries) = fs::read_dir(scanner::extend_path(dir)) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() || keep_keys.contains(&normalize_media_path_key(&path.to_string_lossy())) {
            continue;
        }
        if fs::remove_file(scanner::extend_path(&path)).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 清理 `SakuMeta/Notes/` 下不再被引用的孤立图片。
pub fn cleanup_unused_global_note_images(keep: &HashSet<String>) -> usize {
    let Ok(dir) = global_notes_dir() else {
        return 0;
    };
    cleanup_unused_global_note_images_in(&dir, keep)
}

/// 删除某游戏的全部随笔配图目录（`delete_game` 用；删仓库时由 `cleanup_repo_meta` 连带清理）。
pub(crate) fn cleanup_game_user_notes_in(meta_root: &Path, repo_id: i64, game_uuid: &str) {
    if game_uuid.trim().is_empty() {
        return;
    }
    let game_dir = meta_root
        .join(repo_id.to_string())
        .join(game_uuid)
        .join(USER_NOTES_DIR);
    if scanner::extend_path(&game_dir).exists() {
        let _ = fs::remove_dir_all(scanner::extend_path(&game_dir));
    }
    // 兼容清理旧平级布局
    let legacy_dir = meta_root
        .join(repo_id.to_string())
        .join(USER_NOTES_DIR)
        .join(game_uuid);
    if scanner::extend_path(&legacy_dir).exists() {
        let _ = fs::remove_dir_all(scanner::extend_path(&legacy_dir));
    }
}

pub fn cleanup_game_user_notes(repo_id: i64, game_uuid: &str) {
    if let Ok(root) = saku_meta_root() {
        cleanup_game_user_notes_in(&root, repo_id, game_uuid);
    }
}

// ---------------------------------------------------------------------------
// v0.8.0：SakuMeta 仓库层迁移 / 随笔配图合并迁移 / 路径前缀重写
// ---------------------------------------------------------------------------

/// 递归收集目录下所有文件的相对路径。
fn collect_rel_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = fs::read_dir(scanner::extend_path(&dir)) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let child_rel = rel.join(&name);
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push((entry.path(), child_rel));
            } else {
                out.push(child_rel);
            }
        }
    }
    out
}

/// 目标已存在同名文件时生成 `stem_2.ext` / `stem_3.ext` ...
fn unique_dest_path(dst: &Path) -> PathBuf {
    let parent = dst.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = dst
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let ext = dst.extension().and_then(|s| s.to_str()).map(str::to_string);
    let mut n = 2usize;
    loop {
        let name = match ext.as_deref() {
            Some(e) if !e.is_empty() => format!("{stem}_{n}.{e}"),
            _ => format!("{stem}_{n}"),
        };
        let candidate = parent.join(name);
        if !scanner::extend_path(&candidate).exists() {
            return candidate;
        }
        n += 1;
    }
}

/// 迁移一个目录树到目标（同盘 `rename`）：
/// - `dst` 不存在：整目录 `rename` 后收集文件映射；
/// - `dst` 已存在：逐项合并，重名文件自动改名，保证不覆盖。
/// 返回实际移动的每个文件 `(old_abs, new_abs)`，用于 DB 路径改写与失败回滚。
fn move_tree_with_map(src: &Path, dst: &Path) -> AppResult<Vec<(String, String)>> {
    let mut map = Vec::new();
    if !scanner::extend_path(src).exists() {
        return Ok(map);
    }
    if !scanner::extend_path(dst).exists() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(scanner::extend_path(parent))?;
        }
        fs::rename(scanner::extend_path(src), scanner::extend_path(dst))?;
        for rel in collect_rel_files(dst) {
            map.push((
                src.join(&rel).to_string_lossy().to_string(),
                dst.join(&rel).to_string_lossy().to_string(),
            ));
        }
        return Ok(map);
    }

    let entries = fs::read_dir(scanner::extend_path(src))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = src.join(&name);
        let mut d = dst.join(&name);
        let meta = entry.metadata()?;
        if meta.is_dir() {
            map.extend(move_tree_with_map(&s, &d)?);
        } else {
            if scanner::extend_path(&d).exists() {
                d = unique_dest_path(&d);
            } else if let Some(parent) = d.parent() {
                fs::create_dir_all(scanner::extend_path(parent))?;
            }
            if let Err(e) = fs::rename(scanner::extend_path(&s), scanner::extend_path(&d)) {
                return Err(AppError::Io(e));
            }
            map.push((
                s.to_string_lossy().to_string(),
                d.to_string_lossy().to_string(),
            ));
        }
    }
    let _ = fs::remove_dir(scanner::extend_path(src));
    Ok(map)
}

/// 按 `move_tree_with_map` 的映射把文件搬回原路径（DB 事务失败时的补偿，尽力而为）。
pub(crate) fn rollback_tree_moves(map: &[(String, String)]) {
    for (old, new) in map.iter().rev() {
        let old_p = Path::new(old);
        let new_p = Path::new(new);
        if scanner::extend_path(new_p).exists() {
            if let Some(parent) = old_p.parent() {
                let _ = fs::create_dir_all(scanner::extend_path(parent));
            }
            let _ = fs::rename(scanner::extend_path(new_p), scanner::extend_path(old_p));
        }
    }
}

/// 指定 meta_root 下完成「在线元数据目录 + 随笔配图目录」的换仓库迁移（同 game_uuid）。
pub(crate) fn migrate_game_meta_repo_in(
    meta_root: &Path,
    src_repo_id: i64,
    dst_repo_id: i64,
    game_uuid: &str,
) -> AppResult<Vec<(String, String)>> {
    let mut map = Vec::new();
    // 新布局下 <repo_id>/<game_uuid>/ 内已包含 user_notes/，一次搬迁即可
    map.extend(move_tree_with_map(
        &meta_root.join(src_repo_id.to_string()).join(game_uuid),
        &meta_root.join(dst_repo_id.to_string()).join(game_uuid),
    )?);
    // 兼容旧平级布局 SakuMeta/<src_repo>/user_notes/<uuid> → SakuMeta/<dst_repo>/<uuid>/user_notes
    map.extend(move_tree_with_map(
        &meta_root
            .join(src_repo_id.to_string())
            .join(USER_NOTES_DIR)
            .join(game_uuid),
        &meta_root
            .join(dst_repo_id.to_string())
            .join(game_uuid)
            .join(USER_NOTES_DIR),
    )?);
    Ok(map)
}

/// 新增接口：将某游戏的 `SakuMeta` 在线元数据与随笔配图从源仓库迁移到目标仓库。
///
/// 同盘 `fs::rename`（目标父目录不存在时先创建），源不存在静默跳过。
pub fn migrate_game_meta_repo(
    src_repo_id: i64,
    dst_repo_id: i64,
    game_uuid: &str,
) -> AppResult<()> {
    let root = saku_meta_root()?;
    migrate_game_meta_repo_in(&root, src_repo_id, dst_repo_id, game_uuid)?;
    Ok(())
}

/// 指定 meta_root 下迁移源游戏的在线元数据目录到目标游戏的 uuid 目录（归并承接源元数据用）。
pub(crate) fn migrate_game_meta_between_in(
    meta_root: &Path,
    src_repo_id: i64,
    src_uuid: &str,
    dst_repo_id: i64,
    dst_uuid: &str,
) -> AppResult<Vec<(String, String)>> {
    move_tree_with_map(
        &meta_root.join(src_repo_id.to_string()).join(src_uuid),
        &meta_root.join(dst_repo_id.to_string()).join(dst_uuid),
    )
}

/// 指定 meta_root 下迁移源游戏的随笔配图目录到目标游戏 uuid 目录（归并用）。
pub(crate) fn migrate_user_notes_between_in(
    meta_root: &Path,
    src_repo_id: i64,
    src_uuid: &str,
    dst_repo_id: i64,
    dst_uuid: &str,
) -> AppResult<Vec<(String, String)>> {
    let dst_dir = meta_root
        .join(dst_repo_id.to_string())
        .join(dst_uuid)
        .join(USER_NOTES_DIR);
    let mut map = move_tree_with_map(
        &meta_root
            .join(src_repo_id.to_string())
            .join(src_uuid)
            .join(USER_NOTES_DIR),
        &dst_dir,
    )?;
    // 兼容旧平级布局
    map.extend(move_tree_with_map(
        &meta_root
            .join(src_repo_id.to_string())
            .join(USER_NOTES_DIR)
            .join(src_uuid),
        &dst_dir,
    )?);
    Ok(map)
}

/// 将旧布局随笔路径 `.../SakuMeta/<repo_id>/user_notes/<game_uuid>/...`
/// 改写为统一新布局 `.../SakuMeta/<repo_id>/<game_uuid>/user_notes/...`。
pub(crate) fn rewrite_legacy_user_note_path(path: &str) -> String {
    let backslash = path.contains('\\');
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let Some(meta_pos) = lower.find("sakumeta/") else {
        return path.to_string();
    };
    if meta_pos > 0 && normalized.as_bytes().get(meta_pos - 1) != Some(&b'/') {
        return path.to_string();
    }
    let after_meta = &normalized[meta_pos + "sakumeta/".len()..];
    let Some((repo_seg, after_repo)) = split_first_segment(after_meta) else {
        return path.to_string();
    };
    if repo_seg.is_empty() || !repo_seg.chars().all(|c| c.is_ascii_digit()) {
        return path.to_string();
    }
    let after_repo_lower = after_repo.to_ascii_lowercase();
    if !after_repo_lower.starts_with("user_notes/") {
        return path.to_string();
    }
    let after_un = &after_repo["user_notes/".len()..];
    let Some((uuid_seg, tail)) = split_first_segment(after_un) else {
        return path.to_string();
    };
    if uuid_seg.is_empty() {
        return path.to_string();
    }
    let mut out = String::with_capacity(normalized.len() + 8);
    out.push_str(&normalized[..meta_pos + "sakumeta/".len()]);
    out.push_str(repo_seg);
    out.push('/');
    out.push_str(uuid_seg);
    out.push_str("/user_notes/");
    out.push_str(tail);
    if backslash {
        out.replace('/', "\\")
    } else {
        out
    }
}

/// 启动时自动将旧随笔目录 `SakuMeta/<repo_id>/user_notes/<game_uuid>/`
/// 迁移到 `SakuMeta/<repo_id>/<game_uuid>/user_notes/`，并同步改写 `games.user_notes_json` 路径。
pub fn migrate_legacy_user_notes_layout(db: &Db) -> AppResult<usize> {
    let root = saku_meta_root()?;
    migrate_legacy_user_notes_layout_in(db, &root)
}

pub(crate) fn migrate_legacy_user_notes_layout_in(db: &Db, meta_root: &Path) -> AppResult<usize> {
    let mut moved_files = 0usize;
    if let Ok(entries) = fs::read_dir(scanner::extend_path(meta_root)) {
        for entry in entries.flatten() {
            let repo_dir = entry.path();
            if !repo_dir.is_dir() {
                continue;
            }
            let repo_name = repo_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if repo_name.is_empty() || !repo_name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let legacy_root = repo_dir.join(USER_NOTES_DIR);
            if !legacy_root.is_dir() {
                continue;
            }
            if let Ok(uuid_entries) = fs::read_dir(scanner::extend_path(&legacy_root)) {
                for u_entry in uuid_entries.flatten() {
                    let src_uuid_dir = u_entry.path();
                    if !src_uuid_dir.is_dir() {
                        continue;
                    }
                    let Some(uuid_name) = src_uuid_dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let dst_dir = repo_dir.join(uuid_name).join(USER_NOTES_DIR);
                    let moved = move_tree_with_map(&src_uuid_dir, &dst_dir)?;
                    moved_files += moved.len();
                }
            }
            // 若旧 user_notes 目录已空则删除
            let is_empty = fs::read_dir(scanner::extend_path(&legacy_root))
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if is_empty {
                let _ = fs::remove_dir(scanner::extend_path(&legacy_root));
            }
        }
    }

    // 扫描并改写 DB 中残存的旧布局随笔图片路径
    db.with_mut(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, user_notes_json FROM games WHERE user_notes_json != '[]' AND TRIM(user_notes_json) != ''",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);
        for (gid, raw_json) in rows {
            let Ok(mut sections) = serde_json::from_str::<Vec<MetadataDetailSection>>(&raw_json)
            else {
                continue;
            };
            let mut changed = false;
            for sec in &mut sections {
                for im in &mut sec.images {
                    let next_url = rewrite_legacy_user_note_path(&im.url);
                    if next_url != im.url {
                        im.url = next_url;
                        changed = true;
                    }
                    if let Some(lp) = &im.local_path {
                        let next_lp = rewrite_legacy_user_note_path(lp);
                        if next_lp != *lp {
                            im.local_path = Some(next_lp);
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let next_json = serde_json::to_string(&sections).unwrap_or_else(|_| "[]".into());
                conn.execute(
                    "UPDATE games SET user_notes_json=?1 WHERE id=?2",
                    params![next_json, gid],
                )?;
            }
        }
        Ok(())
    })?;

    Ok(moved_files)
}

/// 把一个路径段拆分出首段（以 `/` 分隔）
fn split_first_segment(s: &str) -> Option<(&str, &str)> {
    let idx = s.find('/')?;
    Some((&s[..idx], &s[idx + 1..]))
}

/// 重写存储在 DB 中的 SakuMeta 绝对路径：
/// `.../SakuMeta/<src_repo_id>/...` → `.../SakuMeta/<dst_repo_id>/...`；
/// 若给出 `uuid_map = Some((src_uuid, dst_uuid))`，同时替换紧随其后的游戏 UUID 段
/// （含 `user_notes/<uuid>` 形式）。未命中 SakuMeta 前缀时原样返回。
pub(crate) fn rewrite_saku_meta_path_prefix(
    path: &str,
    src_repo_id: i64,
    dst_repo_id: i64,
    uuid_map: Option<(&str, &str)>,
) -> String {
    let backslash = path.contains('\\');
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let repo_pat = format!("sakumeta/{src_repo_id}/");
    let Some(pos) = lower.find(&repo_pat) else {
        return path.to_string();
    };
    // 必须是完整路径段（SakuMeta 前为 `/` 或路径起点）
    if pos > 0 && normalized.as_bytes().get(pos - 1) != Some(&b'/') {
        return path.to_string();
    }

    let mut out = String::with_capacity(normalized.len() + 16);
    out.push_str(&normalized[..pos]);
    out.push_str(&normalized[pos..pos + "SakuMeta".len()]);
    out.push('/');
    out.push_str(&dst_repo_id.to_string());
    out.push('/');
    let mut rest = &normalized[pos + repo_pat.len()..];

    if let Some((src_uuid, dst_uuid)) = uuid_map {
        let rest_lower = rest.to_ascii_lowercase();
        if rest_lower.starts_with("user_notes/") {
            let prefix_len = "user_notes/".len();
            out.push_str(&rest[..prefix_len]);
            rest = &rest[prefix_len..];
            if let Some((head, tail)) = split_first_segment(rest) {
                if head.eq_ignore_ascii_case(src_uuid) {
                    out.push_str(dst_uuid);
                } else {
                    out.push_str(head);
                }
                out.push('/');
                rest = tail;
            }
        } else if let Some((head, tail)) = split_first_segment(rest) {
            if head.eq_ignore_ascii_case(src_uuid) {
                out.push_str(dst_uuid);
            } else {
                out.push_str(head);
            }
            out.push('/');
            rest = tail;
        }
    }
    out.push_str(rest);
    if backslash {
        out.replace('/', "\\")
    } else {
        out
    }
}

fn rewrite_section_images<F: Fn(&str) -> String>(
    sections: &mut [MetadataDetailSection],
    f: &F,
) {
    for sec in sections {
        for img in &mut sec.images {
            img.local_path = img.local_path.take().map(|p| f(&p));
        }
    }
}

/// 改写元数据中所有本地媒体路径（封面 / 缩略图 / 样本 / 视频 / 详情配图 / 更新日志配图）。
pub fn rewrite_game_metadata_paths<F: Fn(&str) -> String>(meta: &mut GameMetadata, f: &F) {
    meta.cover_local = meta.cover_local.take().map(|p| f(&p));
    meta.thumb_local = meta.thumb_local.take().map(|p| f(&p));
    rewrite_section_images(&mut meta.details, f);
    for ch in &mut meta.changelog {
        for img in &mut ch.images {
            img.local_path = img.local_path.take().map(|p| f(&p));
        }
    }
    for s in &mut meta.samples {
        s.local_path = s.local_path.take().map(|p| f(&p));
    }
    for v in &mut meta.videos {
        v.local_path = v.local_path.take().map(|p| f(&p));
        v.thumb_local = v.thumb_local.take().map(|p| f(&p));
    }
}

/// 改写「我的随笔」等 `MetadataDetailSection` 列表内的图片本地路径。
pub fn rewrite_detail_section_paths<F: Fn(&str) -> String>(
    sections: &mut [MetadataDetailSection],
    f: &F,
) {
    rewrite_section_images(sections, f);
}

fn write_meta_anchor(dir: &Path, game_uuid: &str, workno: Option<&str>) -> AppResult<()> {
    fs::create_dir_all(scanner::extend_path(dir))?;
    let payload = serde_json::json!({
        "schema_version": 1,
        "game_uuid": game_uuid,
        "workno": workno,
        "updated_at": Db::now(),
    });
    let path = dir.join(".SakuAnchor.json");
    fs::write(
        scanner::extend_path(&path),
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    )?;
    Ok(())
}


fn fix_protocol_url(raw: &str) -> String {
    let s = raw.trim().trim_matches('\'').trim_matches('"');
    if s.starts_with("//") {
        format!("https:{s}")
    } else {
        s.to_string()
    }
}

// ---------------------------------------------------------------------------
// v0.4.0：Steam 数据源（搜索 / 详情 / 商店页解析）
// ---------------------------------------------------------------------------

/// Steam 商店页成人类 Cookie（mature 内容门禁；未登录也可拿到完整标签与详情）
const STEAM_MATURE_COOKIE: &str =
    "birthtime=568022401; wants_mature_content=1; lastagecheckage=1-0-1988; mature_content=1";

/// Steam 商店页解析结果
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamStorePage {
    /// `(tagid, 中文展示名)`，按页面出现顺序
    pub tags: Vec<(i64, String)>,
    /// 好评率（百分制 ÷20 → 5 分制），取自 `data-tooltip-html`
    pub rating: Option<f64>,
}

/// 识别 AppID 输入：纯数字 4~7 位，或 `store.steampowered.com/app/{id}` 链接
pub fn is_steam_appid(input: &str) -> Option<String> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let digits = Regex::new(r"^\d{4,7}$").ok()?;
    if digits.is_match(text) {
        return Some(text.to_string());
    }
    let link = Regex::new(r"store\.steampowered\.com/app/(\d+)").ok()?;
    link.captures(text).map(|c| c[1].to_string())
}

/// 解析商店页：`InitAppTagModal( <appid>, [{"tagid":..,"name":..}, ...] )` + `data-tooltip-html` 好评率。
///
/// 实测格式注意：`InitAppTagModal( 4419990,`（括号后有空格）、`name` 为 unicode 转义、
/// 好评率文案为中文「此游戏的 16 篇用户评测中有 75% 为好评」。
pub fn parse_steam_store_html(html: &str) -> SteamStorePage {
    SteamStorePage {
        tags: parse_steam_tags(html),
        rating: parse_steam_rating(html),
    }
}

fn parse_steam_tags(html: &str) -> Vec<(i64, String)> {
    let Ok(re) = Regex::new(r"(?s)InitAppTagModal\(\s*\d+\s*,\s*(\[.*?\])") else {
        return Vec::new();
    };
    let Some(cap) = re.captures(html) else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<Value>>(&cap[1]) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("tagid")?.as_i64()?;
            let name = item.get("name")?.as_str()?.trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some((id, name))
            }
        })
        .collect()
}

fn parse_steam_rating(html: &str) -> Option<f64> {
    let tip_re = Regex::new(r#"data-tooltip-html="([^"]+)""#).ok()?;
    // 英文：`84% of the 625 user reviews...`；中文：`16 篇用户评测中有 75% 为好评`；日文：`...75%が好評`
    let pct_re = Regex::new(r"(\d{1,3})%(?:\s*为好评|\s*of\s+the|\s*が好評)").ok()?;
    let mut last_rating = None;
    for cap in tip_re.captures_iter(html) {
        let Some(tip) = cap.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if let Some(pct_cap) = pct_re.captures(tip) {
            if let Ok(pct) = pct_cap.get(1).unwrap().as_str().parse::<f64>() {
                if pct <= 100.0 {
                    last_rating = Some(pct / 20.0);
                }
            }
        }
    }
    last_rating
}

fn parse_steam_appreviews_rating(body: &Value) -> Option<f64> {
    if body.get("success").and_then(|v| v.as_i64()) != Some(1) {
        return None;
    }
    let summary = body.get("query_summary")?;
    let total_positive = summary.get("total_positive")?.as_i64()?;
    let total_reviews = summary.get("total_reviews")?.as_i64()?;
    if total_reviews <= 0 || total_positive < 0 || total_positive > total_reviews {
        return None;
    }
    let score = (total_positive as f64 / total_reviews as f64) * 5.0;
    Some((score * 100.0).round() / 100.0)
}

fn fetch_steam_review_rating(client: &Client, appid: &str) -> Option<f64> {
    let url = format!(
        "https://store.steampowered.com/appreviews/{appid}?json=1&language=all&purchase_type=all&num_per_page=0"
    );
    let resp = client
        .get(&url)
        .header("Cookie", STEAM_MATURE_COOKIE)
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: Value = resp.json().ok()?;
    parse_steam_appreviews_rating(&json)
}

fn steam_network_err(context: &str, err: impl std::fmt::Display) -> AppError {
    AppError::Network(format!("{context}：{err}"))
}

fn steam_meta_item(appid: &str, name: &str, thumb: Option<&str>) -> MetadataSearchItem {
    MetadataSearchItem {
        workno: appid.to_string(),
        title: name.trim().to_string(),
        maker_name: None,
        work_type: None,
        thumb_url: thumb.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        intro: None,
        source: "steam".to_string(),
    }
}

fn fetch_steam_appdetails(client: &Client, appid: &str) -> AppResult<Option<Value>> {
    let url = format!(
        "https://store.steampowered.com/api/appdetails?appids={appid}&cc=jp&l=schinese"
    );
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| steam_network_err("Steam 详情请求失败", e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let json: Value = resp
        .json()
        .map_err(|e| steam_network_err("Steam 详情解析失败", e))?;
    let node = json.get(appid).cloned().unwrap_or(Value::Null);
    let success = node.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
    if !success {
        return Ok(None);
    }
    Ok(node.get("data").cloned())
}

/// Steam 搜索（规格 L3.2）：AppID / 链接精确直查；`success=false` 或纯关键词时走 `/api/storesearch/`。
pub fn search_steam(cfg: &NetworkConfig, keyword: &str) -> AppResult<Vec<MetadataSearchItem>> {
    let client = build_client(cfg, 25)?;
    if let Some(appid) = is_steam_appid(keyword) {
        if let Some(data) = fetch_steam_appdetails(&client, &appid)? {
            let name = data.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let thumb = data.get("header_image").and_then(|v| v.as_str());
            if !name.trim().is_empty() {
                return Ok(vec![steam_meta_item(&appid, name, thumb)]);
            }
        }
    }

    let term = urlencoding::encode(keyword.trim());
    let url = format!(
        "https://store.steampowered.com/api/storesearch/?term={term}&l=schinese&cc=jp"
    );
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| steam_network_err("Steam 搜索请求失败", e))?;
    let json: Value = resp
        .json()
        .map_err(|e| steam_network_err("Steam 搜索解析失败", e))?;
    let items = json
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(items
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_i64()?;
            let name = item.get("name")?.as_str()?;
            if name.trim().is_empty() {
                return None;
            }
            Some(steam_meta_item(
                &id.to_string(),
                name,
                item.get("tiny_image").and_then(|v| v.as_str()),
            ))
        })
        .collect())
}

/// 从 `[{ "id": n }]`（`id` 可能是数字或数字字符串）/ `["n"]` 形态的数组里提取整数 id。
fn steam_id_list(value: Option<&Value>) -> Vec<i64> {
    let Some(arr) = value.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                .or_else(|| {
                    // Steam genres[].id 实际返回的是字符串（如 "3"）
                    v.get("id").and_then(|x| {
                        x.as_i64()
                            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    })
                })
        })
        .collect()
}

/// Steam 长简介（HTML）→ 结构化详情段落 + 内嵌插图 URL（图片本地化由抓取管线负责）。
///
/// 按 DOM 顺序遍历：
/// - `<h1>`/`<h2>`/`<h3>`（含 Steam `<h2 class="bb_tag">`）开启新章节；
/// - 同章节内图文交替时切出无标题续段（`heading: None`），还原原位图文混排；
/// - 块级元素保留段落空行，`<li>` 转为 `• ` 列表；
/// - `<img>` 与 `<video poster="...">` 提取为配图（`data:` 内联图丢弃）；
/// - 整篇无标题时，首段兜底标题「作品介绍」。
pub fn parse_steam_detailed_description(html: &str) -> Vec<MetadataDetailSection> {
    let trimmed = html.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let doc = Html::parse_fragment(trimmed);
    let mut builder = SteamDetailBuilder::default();
    builder.walk_children(doc.root_element());
    builder.finish()
}

#[derive(Default)]
struct SteamDetailBuilder {
    sections: Vec<MetadataDetailSection>,
    heading: Option<String>,
    body: String,
    images: Vec<MetadataImageAsset>,
    has_any_heading: bool,
}

impl SteamDetailBuilder {
    fn walk_children(&mut self, parent: ElementRef<'_>) {
        for child in parent.children() {
            match child.value() {
                Node::Text(t) => {
                    let text = collapse_inline_ws(&t);
                    if text.is_empty() {
                        continue;
                    }
                    if !self.images.is_empty() {
                        self.flush();
                    }
                    self.push_text(&text);
                }
                Node::Element(_) => {
                    if let Some(el_ref) = ElementRef::wrap(child) {
                        self.walk_element(el_ref);
                    }
                }
                _ => {}
            }
        }
    }

    fn walk_element(&mut self, el_ref: ElementRef<'_>) {
        let el = el_ref.value();
        let tag = el.name();
        if matches!(tag, "script" | "style" | "noscript") {
            return;
        }
        if matches!(tag, "h1" | "h2" | "h3") {
            let title = collapse_inline_ws(&el_ref.text().collect::<String>())
                .trim()
                .to_string();
            if !title.is_empty() {
                self.flush();
                self.heading = Some(title);
                self.has_any_heading = true;
            }
            if let Ok(img_sel) = Selector::parse("img") {
                for img in el_ref.select(&img_sel) {
                    self.push_image_url(
                        img.value().attr("src").or_else(|| img.value().attr("data-src")),
                    );
                }
            }
            return;
        }
        if tag == "img" {
            self.push_image_url(el.attr("src").or_else(|| el.attr("data-src")));
            return;
        }
        if tag == "video" {
            self.push_image_url(el.attr("poster"));
            return;
        }
        if tag == "br" {
            self.push_newline();
            return;
        }
        if tag == "hr" {
            self.push_paragraph_break();
            return;
        }
        if tag == "li" {
            if !self.images.is_empty() {
                self.flush();
            }
            self.push_newline();
            let start_len = self.body.len();
            self.body.push_str("• ");
            let after_prefix = self.body.len();
            self.walk_children(el_ref);
            if self.body[after_prefix..].trim().is_empty() {
                self.body.truncate(start_len);
            } else {
                self.push_newline();
            }
            return;
        }
        let is_block = matches!(
            tag,
            "p" | "div" | "ul" | "ol" | "blockquote" | "section" | "article" | "table" | "tr"
        );
        if is_block {
            self.push_paragraph_break();
            self.walk_children(el_ref);
            self.push_paragraph_break();
            return;
        }
        self.walk_children(el_ref);
    }

    fn push_image_url(&mut self, raw: Option<&str>) {
        let Some(url) = raw.map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with("data:")) else {
            return;
        };
        self.images.push(MetadataImageAsset {
            url: fix_protocol_url(url),
            local_path: None,
        });
    }

    fn push_text(&mut self, text: &str) {
        let at_line_start = self.body.is_empty() || self.body.ends_with('\n');
        let slice = if at_line_start {
            text.trim_start()
        } else {
            text
        };
        if slice.is_empty() {
            return;
        }
        if at_line_start && self.body.ends_with('\n') {
            self.body.push_str(slice);
        } else if !self.body.is_empty()
            && !self.body.ends_with(char::is_whitespace)
            && !slice.starts_with(char::is_whitespace)
        {
            self.body.push(' ');
            self.body.push_str(slice);
        } else {
            self.body.push_str(slice);
        }
    }

    fn push_newline(&mut self) {
        if self.body.is_empty() || self.body.ends_with("\n\n") {
            return;
        }
        if !self.body.ends_with('\n') {
            self.body.push('\n');
        }
    }

    fn push_paragraph_break(&mut self) {
        if self.body.is_empty() || self.body.ends_with("\n\n") {
            return;
        }
        if self.body.ends_with('\n') {
            self.body.push('\n');
        } else {
            self.body.push_str("\n\n");
        }
    }

    fn flush(&mut self) {
        let body = normalize_section_body(&self.body);
        self.body.clear();
        let heading = self.heading.take();
        let images = std::mem::take(&mut self.images);
        if heading.is_none() && body.is_empty() && images.is_empty() {
            return;
        }
        self.sections.push(MetadataDetailSection {
            heading,
            body,
            images,
            // 解析出的段落来自在线元数据 / 详情介绍，不含「我的随笔」Markdown 开关
            markdown: false,
        });
    }

    fn finish(mut self) -> Vec<MetadataDetailSection> {
        self.flush();
        if !self.has_any_heading && !self.sections.is_empty() && self.sections[0].heading.is_none() {
            self.sections[0].heading = Some("作品介绍".to_string());
        }
        self.sections
    }
}

fn collapse_inline_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn normalize_section_body(input: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !lines.is_empty() && blank_run == 0 {
                lines.push("");
                blank_run = 1;
            }
        } else {
            lines.push(trimmed);
            blank_run = 0;
        }
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n")
}

const STEAM_CHANGELOG_MAX_ITEMS: usize = 15;
const STEAM_CHANGELOG_MAX_IMAGES_PER_ITEM: usize = 6;

fn format_unix_date(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
}

fn replace_bbcode_tag_ci(input: &str, open: &str, close: &str, rep_open: &str, rep_close: &str) -> String {
    let Ok(re_open) = Regex::new(&format!("(?i){}", regex::escape(open))) else {
        return input.to_string();
    };
    let s = re_open.replace_all(input, rep_open).to_string();
    if close.is_empty() {
        return s;
    }
    let Ok(re_close) = Regex::new(&format!("(?i){}", regex::escape(close))) else {
        return s;
    };
    re_close.replace_all(&s, rep_close).to_string()
}

/// 将 Steam 公告 BBCode 转为 `noteMarkdown.ts` 支持的 Markdown 子集，并提取 `[img]` 配图 URL（单条上限 6 张）。
pub fn steam_bbcode_to_markdown(raw: &str) -> (String, Vec<MetadataImageAsset>) {
    let mut text = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace(
            "{STEAM_CLAN_IMAGE}",
            "https://clan.fastly.steamstatic.com/images",
        )
        .replace(
            "{STEAM_CLAN_LOC_IMAGE}",
            "https://clan.fastly.steamstatic.com/images",
        );

    // 1. 提取 [img]...[/img] 与 [img src="..."][/img]
    let mut images: Vec<MetadataImageAsset> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut push_img = |raw_url: &str| {
        if images.len() >= STEAM_CHANGELOG_MAX_IMAGES_PER_ITEM {
            return;
        }
        let u = fix_protocol_url(raw_url.trim().trim_matches('"').trim_matches('\''));
        if (u.starts_with("https://") || u.starts_with("http://")) && seen_urls.insert(u.clone()) {
            images.push(MetadataImageAsset {
                url: u,
                local_path: None,
            });
        }
    };

    if let Ok(re_img_attr) =
        Regex::new(r#"(?is)\[img\b[^\]]*\bsrc=["']?([^"'\s\]]+)["']?[^\]]*\](?:\[/img\])?"#)
    {
        text = re_img_attr
            .replace_all(&text, |caps: &regex::Captures| {
                if let Some(u) = caps.get(1) {
                    push_img(u.as_str());
                }
                ""
            })
            .to_string();
    }
    if let Ok(re_img) = Regex::new(r#"(?is)\[img\b[^\]]*\](.*?)\[/img\]"#) {
        text = re_img
            .replace_all(&text, |caps: &regex::Captures| {
                let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                if !inner.is_empty() {
                    push_img(inner);
                }
                ""
            })
            .to_string();
    }

    // 2. 清理嵌入视频 / 动态卡片 / carousel 外框等噪音
    for pat in [
        r"(?is)\[previewyoutube=[^\]]*\].*?\[/previewyoutube\]",
        r"(?is)\[dynamiclink[^\]]*\].*?\[/dynamiclink\]",
        r"(?is)\[storeapplink[^\]]*\].*?\[/storeapplink\]",
    ] {
        if let Ok(re) = Regex::new(pat) {
            text = re.replace_all(&text, "").to_string();
        }
    }
    for tag in [
        "[carousel]",
        "[/carousel]",
        "[noparse]",
        "[/noparse]",
        "[table]",
        "[/table]",
        "[tr]",
        "[/tr]",
        "[th]",
        "[/th]",
        "[td]",
        "[/td]",
    ] {
        text = replace_bbcode_tag_ci(&text, tag, "", "\n", "");
    }

    // 3. 标题 / 样式标签
    if let Ok(re_h) = Regex::new(r"(?is)\[h([123])\](.*?)\[/h[123]\]") {
        text = re_h
            .replace_all(&text, |caps: &regex::Captures| {
                let level: usize = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(1);
                let inner = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let cleaned: String = inner
                    .replace(['\u{3164}', '\u{2800}'], " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if cleaned.is_empty() {
                    String::new()
                } else {
                    format!("\n{} {}\n", "#".repeat(level), cleaned)
                }
            })
            .to_string();
    }
    text = replace_bbcode_tag_ci(&text, "[b]", "[/b]", "**", "**");
    text = replace_bbcode_tag_ci(&text, "[i]", "[/i]", "*", "*");
    text = replace_bbcode_tag_ci(&text, "[strike]", "[/strike]", "~~", "~~");
    text = replace_bbcode_tag_ci(&text, "[s]", "[/s]", "~~", "~~");
    text = replace_bbcode_tag_ci(&text, "[hr]", "[/hr]", "\n---\n", "");
    if let Ok(re_hr) = Regex::new(r"(?i)\[hr\s*/?\]") {
        text = re_hr.replace_all(&text, "\n---\n").to_string();
    }

    // 4. 代码块与引用
    if let Ok(re_code) = Regex::new(r"(?is)\[code\](.*?)\[/code\]") {
        text = re_code
            .replace_all(&text, |caps: &regex::Captures| {
                let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                if inner.contains('\n') {
                    format!("\n```\n{inner}\n```\n")
                } else {
                    format!("`{inner}`")
                }
            })
            .to_string();
    }
    if let Ok(re_quote) = Regex::new(r"(?is)\[quote(?:=[^\]]*)?\](.*?)\[/quote\]") {
        text = re_quote
            .replace_all(&text, |caps: &regex::Captures| {
                let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                let quoted = inner
                    .lines()
                    .map(|l| format!("> {}", l.trim()))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("\n{quoted}\n")
            })
            .to_string();
    }

    // 5. 链接 [url=...]text[/url]
    if let Ok(re_url) = Regex::new(r#"(?is)\[url=["']?([^"'\]]+)["']?\](.*?)\[/url\]"#) {
        text = re_url
            .replace_all(&text, |caps: &regex::Captures| {
                let href = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                let label = caps.get(2).map(|m| m.as_str()).unwrap_or("").trim();
                if href.starts_with("http://") || href.starts_with("https://") {
                    if label.is_empty() || label == href {
                        href.to_string()
                    } else {
                        format!("[{label}]({href})")
                    }
                } else {
                    label.to_string()
                }
            })
            .to_string();
    }

    // 6. 列表（先去掉 [/*] 闭合标签，再处理 [*] 与嵌套的 [p]...[/p]）
    if let Ok(re_li_close) = Regex::new(r"(?i)\[/\*\]") {
        text = re_li_close.replace_all(&text, "").to_string();
    }
    if let Ok(re_olist) = Regex::new(r"(?is)\[olist\](.*?)\[/olist\]") {
        text = re_olist
            .replace_all(&text, |caps: &regex::Captures| {
                let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let mut idx = 0usize;
                let mut out = String::from("\n");
                for part in inner.split("[*]").skip(1) {
                    let item = if let Ok(re_p) = Regex::new(r"(?i)\[/?p(?:\s+[^\]]*)?\]") {
                        re_p.replace_all(part, "\n").to_string()
                    } else {
                        part.to_string()
                    };
                    let item = item.trim();
                    if !item.is_empty() {
                        idx += 1;
                        out.push_str(&format!("{idx}. {item}\n"));
                    }
                }
                out
            })
            .to_string();
    }
    text = replace_bbcode_tag_ci(&text, "[list]", "[/list]", "\n", "\n");
    if let Ok(re_li) = Regex::new(r"(?i)\[\*\](?:\s*\[p(?:\s+[^\]]*)?\])*\s*") {
        text = re_li.replace_all(&text, "\n- ").to_string();
    }

    // 7. 段落与常见 BBCode 包装（[p ...][/p] 转为换行避免粘连；剥离 [u] / [color=...] 等外壳）
    if let Ok(re_p) = Regex::new(r"(?i)\[/?p(?:\s+[^\]]*)?\]") {
        text = re_p.replace_all(&text, "\n").to_string();
    }
    if let Ok(re_strip) = Regex::new(
        r"(?i)\[/?(?:u|spoiler|expand|center|left|right|color(?:=[^\]]*)?|size(?:=[^\]]*)?)\]",
    ) {
        text = re_strip.replace_all(&text, "").to_string();
    }

    // 8. 整理空白行（含 Steam 常见的盲文/韩文填充空白字符 \u{3164} / \u{2800}）
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_end();
        let is_blank = trimmed
            .chars()
            .all(|c| c.is_whitespace() || c == '\u{3164}' || c == '\u{2800}');
        if is_blank {
            if !prev_blank && !lines.is_empty() {
                lines.push(String::new());
            }
            prev_blank = true;
        } else {
            lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }

    (lines.join("\n"), images)
}

/// 通过 Steam Partner Events 接口按 `event_type` 精确抓取更新日志（默认最多 15 条）。
pub fn fetch_steam_changelog(
    client: &Client,
    appid: &str,
    event_types: &[u32],
) -> Vec<MetadataChangelogItem> {
    if event_types.is_empty() {
        return Vec::new();
    }
    let allowed: HashSet<u32> = event_types.iter().copied().collect();
    let url = format!(
        "https://store.steampowered.com/events/ajaxgetpartnereventspageable/?appid={appid}&count=50&offset=0&l=schinese"
    );
    let cookie = format!("{STEAM_MATURE_COOKIE}; Steam_Language=schinese");
    let resp = match client
        .get(&url)
        .header("Cookie", cookie)
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .send()
    {
        Ok(r) if r.status().is_success() => r,
        _ => return Vec::new(),
    };
    let json: Value = match resp.json() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(events) = json.get("events").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut collected: Vec<(i64, MetadataChangelogItem)> = Vec::new();
    for ev in events {
        let ev_type = ev.get("event_type").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        if !allowed.contains(&ev_type) {
            continue;
        }
        let ann = ev.get("announcement_body");
        let headline = ann
            .and_then(|a| a.get("headline"))
            .and_then(|v| v.as_str())
            .or_else(|| ev.get("event_name").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_body = ann
            .and_then(|a| a.get("body"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (body, images) = steam_bbcode_to_markdown(raw_body);
        if body.is_empty() && images.is_empty() {
            continue;
        }
        let ts = ann
            .and_then(|a| a.get("posttime"))
            .and_then(|v| v.as_i64())
            .or_else(|| ev.get("rtime32_start_time").and_then(|v| v.as_i64()))
            .unwrap_or(0);
        collected.push((
            ts,
            MetadataChangelogItem {
                version: headline,
                date: format_unix_date(ts),
                body,
                markdown: true,
                images,
            },
        ));
    }

    collected.sort_by(|a, b| b.0.cmp(&a.0));
    collected
        .into_iter()
        .take(STEAM_CHANGELOG_MAX_ITEMS)
        .map(|(_, item)| item)
        .collect()
}

/// Steam 详情抓取（Phase 4 只做解析与映射，媒体本地化在 Phase 6 的抓取管线接入）。
pub fn fetch_steam_detail(
    cfg: &NetworkConfig,
    game_id: i64,
    appid: &str,
    changelog_types: &[u32],
) -> AppResult<GameMetadata> {
    let client = build_client(cfg, 30)?;
    let store_url = format!("https://store.steampowered.com/app/{appid}/");

    // 4 个接口彼此独立，使用并发请求避免串行叠加延迟
    let (data_res, mut store, review_rating, changelog) = std::thread::scope(|s| {
        let h_details = s.spawn(|| fetch_steam_appdetails(&client, appid));
        let h_store = s.spawn(|| {
            match client
                .get(&store_url)
                .header("Cookie", STEAM_MATURE_COOKIE)
                .send()
            {
                Ok(resp) if resp.status().is_success() => match resp.text() {
                    Ok(html) => parse_steam_store_html(&html),
                    Err(_) => SteamStorePage::default(),
                },
                _ => SteamStorePage::default(),
            }
        });
        let h_review = s.spawn(|| fetch_steam_review_rating(&client, appid));
        let h_changelog = s.spawn(|| fetch_steam_changelog(&client, appid, changelog_types));

        let data_res = h_details
            .join()
            .unwrap_or_else(|_| Err(AppError::Internal("Steam 详情线程异常中止".into())));
        let store = h_store.join().unwrap_or_default();
        let review_rating = h_review.join().unwrap_or(None);
        let changelog = h_changelog.join().unwrap_or_default();
        (data_res, store, review_rating, changelog)
    });

    let data = data_res?.ok_or_else(|| {
        AppError::InvalidInput("未找到该 Steam 应用或接口未返回数据".into())
    })?;

    if let Some(r) = review_rating {
        store.rating = Some(r);
    }

    let mut meta = build_steam_metadata(game_id, appid, &data, &store);
    meta.changelog = changelog;
    Ok(meta)
}

/// appdetails JSON + 商店页解析结果 → 统一 GameMetadata（纯函数，便于离线单测）。
fn build_steam_metadata(
    game_id: i64,
    appid: &str,
    data: &Value,
    store: &SteamStorePage,
) -> GameMetadata {
    let tag_ids: Vec<i64> = store.tags.iter().map(|(id, _)| *id).collect();
    let tag_pairs: Vec<(String, String)> = store
        .tags
        .iter()
        .map(|(id, name)| (id.to_string(), name.clone()))
        .collect();
    let merged =
        crate::catalog::merge_platform_tags(crate::catalog::PlatformSource::Steam, &tag_pairs);

    let genre_ids = steam_id_list(data.get("genres"));
    let cd_ids = steam_id_list(data.get("content_descriptors").and_then(|v| v.get("ids")));
    let age_category = crate::catalog::steam_age_category(&cd_ids, &tag_ids);
    let work_type = crate::catalog::steam_work_type(&genre_ids, &tag_ids);

    let title = data
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let maker_name = data
        .get("developers")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            data.get("publishers")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    let release_date = data
        .get("release_date")
        .and_then(|v| v.get("date"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cover_url = data
        .get("header_image")
        .and_then(|v| v.as_str())
        .map(fix_protocol_url);
    let samples = data
        .get("screenshots")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("path_full").and_then(|v| v.as_str()))
                .map(|u| MetadataImageAsset {
                    url: fix_protocol_url(u),
                    local_path: None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let videos = data
        .get("movies")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    // HLS 地址（音画分离 .m4s 分片）：只记 URL + 封面，绝不下载为视频文件
                    let url = m.get("hls_h264").and_then(|v| v.as_str())?;
                    Some(MetadataVideoAsset {
                        url: fix_protocol_url(url),
                        local_path: None,
                        title: m.get("name").and_then(|v| v.as_str()).map(str::to_string),
                        thumb_url: m
                            .get("thumbnail")
                            .and_then(|v| v.as_str())
                            .map(fix_protocol_url),
                        thumb_local: None,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let details = parse_steam_detailed_description(
        data.get("detailed_description")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );

    GameMetadata {
        game_id,
        source: "steam".to_string(),
        workno: Some(appid.to_string()),
        title,
        work_type: Some(work_type.to_string()),
        age_category: Some(age_category.to_string()),
        series_name: None,
        maker_name,
        maker_id: None,
        release_date,
        rating: store.rating,
        tags: merged.tags,
        raw_tags: merged.raw_tags,
        creators: MetadataCreators::default(),
        details,
        changelog: Vec::new(),
        cover_url,
        cover_local: None,
        thumb_url: None,
        thumb_local: None,
        samples,
        videos,
        source_url: Some(format!("https://store.steampowered.com/app/{appid}/")),
        updated_at: Db::now(),
    }
}

/// 计算「元数据来源」有效网址：优先取 `meta.source_url`；
/// 存量 Steam 元数据若尚未记录 `source_url`，则按 `workno` 兜底拼装。
pub fn effective_source_url(meta: &GameMetadata) -> Option<String> {
    if let Some(u) = meta.source_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(u.to_string());
    }
    if meta.source.eq_ignore_ascii_case("steam") {
        if let Some(id) = meta.workno.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(format!("https://store.steampowered.com/app/{id}/"));
        }
    }
    None
}
// ---------------------------------------------------------------------------
// v0.4.0：游戏标识层零配置自动识别（规格 L3.1）
// ---------------------------------------------------------------------------

/// 目录名噪音清洗（规格 L3.1 优先级 5）：
/// 剥离 `[...]` / `(...)` / `【...】` / `〔...〕`、版本号、容量、汉化/存档/补丁等后缀。
fn clean_folder_name(name: &str) -> String {
    let mut text = name.to_string();
    for (open, close) in [('[', ']'), ('(', ')'), ('（', '）'), ('【', '】'), ('〔', '〕')] {
        let pattern = format!(
            "{}[^{}]*{}",
            regex::escape(&open.to_string()),
            regex::escape(&close.to_string()),
            regex::escape(&close.to_string())
        );
        if let Ok(re) = Regex::new(&pattern) {
            text = re.replace_all(&text, " ").to_string();
        }
    }
    for pattern in [r"(?i)\bv?\d+(?:\.\d+)+", r"(?i)\b[0-9.]+\s*[GM]B\b"] {
        if let Ok(re) = Regex::new(pattern) {
            text = re.replace_all(&text, " ").to_string();
        }
    }
    for noise in [
        "+存档",
        "+補丁",
        "+补丁",
        "汉化版",
        "免安装",
        "汉化",
        "破解版",
        "破解",
        "简体中文",
        "中文版",
        "完整版",
        "存档",
        "补丁",
    ] {
        text = text.replace(noise, " ");
    }
    if let Ok(re) = Regex::new(r"[\s_\-]+") {
        text = re.replace_all(&text, " ").to_string();
    }
    text.trim().to_string()
}

/// 打开「下载在线元数据」弹窗时自动识别目录编号或清洗游戏名预填搜索（规格 L3.1）。
///
/// 优先级：`steam_appid.txt` → `ST/Steam/AppID` 数字 → 插件 provider 规则 → 清洗目录名。
pub fn detect_game_search_hint(db: &Db, game_id: i64) -> AppResult<SearchHint> {
    let (root, rel_path) = db.with(|conn| {
        let (repo_id, rel): (i64, String) = conn
            .query_row(
                "SELECT repository_id, relative_path FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(AppError::GameNotFound(game_id))?;
        let relative_root: String = conn
            .query_row(
                "SELECT relative_root FROM repositories WHERE id=?1",
                params![repo_id],
                |r| r.get(0),
            )
            .unwrap_or_default();
        // 优先可用的 locator 路径，回退仓库登记的 relative_root
        let mut root = relative_root;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT path_template FROM repository_locators WHERE repository_id=?1 ORDER BY last_ok_at DESC",
        ) {
            if let Ok(mut rows) = stmt.query_map(params![repo_id], |r| r.get::<_, String>(0)) {
                if let Some(Ok(candidate)) = rows.next() {
                    if locator::probe_path(&candidate) {
                        root = candidate;
                    }
                }
            }
        }
        Ok((root, rel))
    })?;

    let rel_dir = Path::new(&rel_path);
    let dir = if Path::new(&root).is_absolute() {
        Path::new(&root).join(rel_dir)
    } else {
        rel_dir.to_path_buf()
    };
    let folder = dir
        .file_name()
        .and_then(|n| n.to_str())
        .or_else(|| rel_dir.file_name().and_then(|n| n.to_str()))
        .unwrap_or("")
        .to_string();

    // 1. 目录下 steam_appid.txt 首行纯数字（4~7 位）
    if let Ok(text) = fs::read_to_string(scanner::extend_path(&dir.join("steam_appid.txt"))) {
        if let Some(first) = text.lines().next().map(str::trim) {
            if Regex::new(r"^\d{4,7}$")
                .map(|re| re.is_match(first))
                .unwrap_or(false)
            {
                return Ok(SearchHint {
                    suggested_source: Some("steam".into()),
                    query: first.to_string(),
                    auto_search: true,
                });
            }
        }
    }

    // 2. 目录名含 Steam AppID（ST4419990 / Steam_4419990 / AppID4419990）
    //    注意：Rust regex 不支持 lookahead，用 `\b` 代替规格里的 `(?!\d)`
    if let Ok(re) = Regex::new(r"(?i)(?:ST|Steam[_-]?|AppID[_-]?)\s*(\d{4,7})\b") {
        if let Some(cap) = re.captures(&folder) {
            return Ok(SearchHint {
                suggested_source: Some("steam".into()),
                query: cap[1].to_string(),
                auto_search: true,
            });
        }
    }

    // 3. v0.4.0：已启用插件 provider 的 `id_patterns` / `url_patterns` 动态匹配（规格 §2.4）
    if let Some(hint) = crate::plugins::match_provider_patterns(&folder)? {
        return Ok(hint);
    }

    // 6. 清洗目录名，交由前端按当前数据源触发关键词搜索
    Ok(SearchHint {
        suggested_source: None,
        query: clean_folder_name(&folder),
        auto_search: false,
    })
}

/// 统一搜索入口：内置仅 Steam；其他数据源由已启用插件 provider 提供（规格 §3.3）。
pub fn search_metadata(
    db: &Db,
    cfg: &NetworkConfig,
    source: &str,
    keyword: &str,
) -> AppResult<Vec<MetadataSearchItem>> {
    if let Some(items) = crate::plugins::search_via_plugin(db, source, keyword, cfg)? {
        return Ok(items);
    }
    if source == "steam" {
        return search_steam(cfg, keyword);
    }
    Err(AppError::InvalidInput(format!(
        "数据源「{source}」不可用：内置数据源仅 Steam，其他数据源需在设置中启用对应的扩展插件"
    )))
}

/// 统一抓取入口（Phase 6）：跨主源整条覆盖需 `force_overwrite = true`
pub fn fetch_metadata(
    app: &AppHandle,
    db: &Db,
    game_id: i64,
    source: &str,
    workno: &str,
    force_overwrite: bool,
    cancel: &AtomicBool,
) -> AppResult<(MetadataFetchOutcome, Option<PendingMetaSession>)> {
    fetch_and_prepare(
        app,
        db,
        game_id,
        source,
        workno,
        force_overwrite,
        &[12, 13, 14],
        cancel,
    )
}

// ---------------------------------------------------------------------------
// 数据库读写 & 冲突比对
// ---------------------------------------------------------------------------

pub fn load_game_metadata(conn: &Connection, game_id: i64) -> AppResult<Option<GameMetadata>> {
    let row = conn
        .query_row(
            "SELECT source, workno, title, work_type, age_category, series_name, maker_name, maker_id,
                    release_date, rating, tags_json, raw_tags_json, creators_json, details_json, changelog_json,
                    cover_url, cover_local, thumb_url, thumb_local, samples_json, videos_json, source_url, updated_at
             FROM game_metadata WHERE game_id=?1",
            params![game_id],
            |r| {
                let tags_s: String = r.get(10)?;
                let raw_tags_s: String = r.get(11)?;
                let creators_s: String = r.get(12)?;
                let details_s: String = r.get(13)?;
                let changelog_s: String = r.get(14)?;
                let samples_s: String = r.get(19)?;
                let videos_s: String = r.get(20)?;
                Ok(GameMetadata {
                    game_id,
                    source: r.get(0)?,
                    workno: r.get(1)?,
                    title: r.get(2)?,
                    work_type: r.get(3)?,
                    age_category: r.get(4)?,
                    series_name: r.get(5)?,
                    maker_name: r.get(6)?,
                    maker_id: r.get(7)?,
                    release_date: r.get(8)?,
                    rating: r.get(9)?,
                    tags: serde_json::from_str(&tags_s).unwrap_or_default(),
                    raw_tags: serde_json::from_str(&raw_tags_s).unwrap_or_default(),
                    creators: serde_json::from_str(&creators_s).unwrap_or_default(),
                    details: serde_json::from_str(&details_s).unwrap_or_default(),
                    changelog: serde_json::from_str(&changelog_s).unwrap_or_default(),
                    cover_url: r.get(15)?,
                    cover_local: r.get(16)?,
                    thumb_url: r.get(17)?,
                    thumb_local: r.get(18)?,
                    samples: serde_json::from_str(&samples_s).unwrap_or_default(),
                    videos: serde_json::from_str(&videos_s).unwrap_or_default(),
                    source_url: r.get(21)?,
                    updated_at: r.get(22)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// 仅写 `game_metadata` 表（不联动 `games` 主显示字段）。
pub fn save_game_metadata_row(conn: &Connection, meta: &GameMetadata) -> AppResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO game_metadata(
            game_id, source, workno, title, work_type, age_category, series_name, maker_name, maker_id,
            release_date, rating, tags_json, raw_tags_json, creators_json, details_json, changelog_json,
            cover_url, cover_local, thumb_url, thumb_local, samples_json, videos_json, source_url, updated_at
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            meta.game_id,
            meta.source,
            meta.workno,
            meta.title,
            meta.work_type,
            meta.age_category,
            meta.series_name,
            meta.maker_name,
            meta.maker_id,
            meta.release_date,
            meta.rating,
            serde_json::to_string(&meta.tags).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&meta.raw_tags).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&meta.creators).unwrap_or_else(|_| "{}".into()),
            serde_json::to_string(&meta.details).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&meta.changelog).unwrap_or_else(|_| "[]".into()),
            meta.cover_url,
            meta.cover_local,
            meta.thumb_url,
            meta.thumb_local,
            serde_json::to_string(&meta.samples).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&meta.videos).unwrap_or_else(|_| "[]".into()),
            meta.source_url,
            meta.updated_at,
        ],
    )?;
    Ok(())
}

pub fn save_game_metadata(conn: &Connection, meta: &GameMetadata) -> AppResult<()> {
    save_game_metadata_row(conn, meta)?;
    // 同步 games 表的主显示字段（封面/编号/标题），确保主页卡片与现有列表立即可用
    conn.execute(
        "UPDATE games SET
            display_name = COALESCE(?1, display_name),
            game_code    = COALESCE(?2, game_code),
            cover_path   = COALESCE(?3, cover_path),
            updated_at   = ?4
         WHERE id=?5",
        params![meta.title, meta.workno, meta.cover_local, Db::now(), meta.game_id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// v0.3.0_2：编辑档案弹窗的手动元数据写入
// ---------------------------------------------------------------------------

/// 详情段落配图的本地子目录（相对 game_meta_dir）
const DETAIL_IMAGE_DIR: &str = "detail_images";

/// 更新日志配图的本地子目录（相对 game_meta_dir）
const CHANGELOG_IMAGE_DIR: &str = "changelog_images";

/// 样本图的本地子目录（相对 game_meta_dir）
const SAMPLE_IMAGE_DIR: &str = "samples";

/// 允许导入的图片扩展名
const DETAIL_IMAGE_EXTS: [&str; 6] = ["jpg", "jpeg", "png", "webp", "gif", "bmp"];

fn trim_opt(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn trim_list(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let text = item.trim();
        if text.is_empty() || out.iter().any(|x| x == text) {
            continue;
        }
        out.push(text.to_string());
    }
    out
}

/// 用编辑档案弹窗的补丁覆盖元数据；元数据不存在时按手动来源新建。
/// 保存后同步 games 表的 display_name / game_code，返回写入后的完整元数据。
pub fn apply_manual_patch(
    conn: &Connection,
    game_id: i64,
    patch: &GameMetadataPatch,
) -> AppResult<GameMetadata> {
    let Some(title) = trim_opt(&patch.title) else {
        return Err(AppError::InvalidInput("作品标题不能为空".into()));
    };

    // v0.4.0：作品类型 / 年龄分级严格白名单校验（防前端绕过或旧数据回传污染，规格 L5）
    let catalog = crate::catalog::catalog();
    let work_type = trim_opt(&patch.work_type);
    if let Some(value) = work_type.as_deref() {
        if !catalog.is_work_type_name(value) {
            return Err(AppError::InvalidInput(format!(
                "作品类型「{value}」不在 25 项规范词表内"
            )));
        }
    }
    let age_category = trim_opt(&patch.age_category);
    if let Some(value) = age_category.as_deref() {
        if !catalog.is_age_category(value) {
            return Err(AppError::InvalidInput(format!(
                "年龄分级「{value}」不在 全年龄 / R15 / R18 三项标准集内"
            )));
        }
    }

    let existing = load_game_metadata(conn, game_id)?;
    let is_new = existing.is_none();
    let mut meta = existing.unwrap_or(GameMetadata {
        game_id,
        updated_at: Db::now(),
        ..Default::default()
    });
    if is_new {
        meta.source = "manual".into();
    }

    meta.game_id = game_id;
    meta.title = Some(title.clone());
    meta.workno = trim_opt(&patch.workno);
    meta.work_type = work_type;
    meta.age_category = age_category;
    meta.series_name = trim_opt(&patch.series_name);
    meta.maker_name = trim_opt(&patch.maker_name);
    meta.maker_id = trim_opt(&patch.maker_id);
    meta.release_date = trim_opt(&patch.release_date);
    meta.rating = patch.rating;
    // v0.4.0 §2.1.1-3 无损分层保存：
    // - 可见新标签：只放行当前词表中 `scope != "extra"` 的项（词表外 / 女性向静默丢弃）；
    // - 不可见存量：库中已有的 extra（女性向）标签 ID 原样保留，改标题 / 清空也不丢失；
    // - 最终落库 = 不可见存量 ∪ 可见新标签（去重）。
    // `raw_tags` 只读，保留库中现有值（规格 L5 / Phase 2）。
    // v0.4.0 §2.1.1-3 无损分层保存：
    // - 可见新标签：只放行当前激活词表中 `scope != "extra"` 的项（词表外 / 女性向静默丢弃）；
    // - 不可见存量：库中已有的「不在激活词表 / 女性向」标签 ID 原样保留（禁用插件、历史词条迁出后仍不丢）；
    // - 最终落库 = 不可见存量 ∪ 可见新标签（去重）。
    // `raw_tags` 只读，保留库中现有值（规格 L5 / Phase 2）。
    let preserved: Vec<String> = meta
        .tags
        .iter()
        .filter(|id| match catalog.genre(id) {
            None => true,
            Some(genre) => genre.scope == "extra",
        })
        .cloned()
        .collect();
    meta.tags = catalog.normalize_tag_list_visible(&trim_list(&patch.tags));
    for id in preserved {
        if !meta.tags.contains(&id) {
            meta.tags.push(id);
        }
    }
    meta.creators = MetadataCreators {
        illust_by: trim_list(&patch.creators.illust_by),
        scenario_by: trim_list(&patch.creators.scenario_by),
        voice_by: trim_list(&patch.creators.voice_by),
        music_by: trim_list(&patch.creators.music_by),
    };
    meta.details = patch
        .details
        .iter()
        .map(|sec| MetadataDetailSection {
            heading: trim_opt(&sec.heading),
            body: sec.body.clone(),
            images: sec.images.clone(),
            markdown: sec.markdown,
        })
        .collect();
    meta.changelog = patch
        .changelog
        .iter()
        .map(|item| MetadataChangelogItem {
            version: trim_opt(&item.version),
            date: trim_opt(&item.date),
            body: item.body.clone(),
            markdown: item.markdown,
            images: item
                .images
                .iter()
                .filter_map(|asset| {
                    let url = asset.url.trim().to_string();
                    let local_path = trim_opt(&asset.local_path);
                    if url.is_empty() && local_path.is_none() {
                        None
                    } else {
                        Some(MetadataImageAsset { url, local_path })
                    }
                })
                .collect(),
        })
        .collect();
    meta.cover_local = trim_opt(&patch.cover_local);
    meta.cover_url = trim_opt(&patch.cover_url);
    meta.samples = patch
        .samples
        .iter()
        .map(|asset| MetadataImageAsset {
            url: asset.url.trim().to_string(),
            local_path: trim_opt(&asset.local_path),
        })
        .collect();
    meta.updated_at = Db::now();

    save_game_metadata(conn, &meta)?;

    // save_game_metadata 用 COALESCE 同步 games，这里显式覆盖以支持清空编号 / 移除封面
    conn.execute(
        "UPDATE games SET display_name=?1, game_code=?2, cover_path=?3, updated_at=?4 WHERE id=?5",
        params![title, meta.workno, meta.cover_local, meta.updated_at, game_id],
    )?;

    Ok(meta)
}

/// 把用户选到的本地图片复制进 SakuMeta 对应目录，返回落盘后的绝对路径
///
/// - Cover 固定写到 `cover.<ext>`（与「下载元数据」同名，便于统一覆盖）
/// - Sample 写到 `samples/imp_<uuid>.<ext>`
/// - Detail 写到 `detail_images/<uuid>.<ext>`
pub fn import_meta_image(
    repo_id: i64,
    game_uuid: &str,
    source: &Path,
    kind: MetaImageKind,
) -> AppResult<String> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !DETAIL_IMAGE_EXTS.contains(&ext.as_str()) {
        return Err(AppError::InvalidInput(format!(
            "不支持的图片格式：{ext}（仅支持 jpg / png / webp / gif / bmp）"
        )));
    }
    if !source.is_file() {
        return Err(AppError::InvalidInput(format!(
            "图片不存在：{}",
            source.to_string_lossy()
        )));
    }
    let meta_dir = game_meta_dir(repo_id, game_uuid)?;
    let (dir, name) = match kind {
        MetaImageKind::Cover => (meta_dir.clone(), format!("cover.{ext}")),
        MetaImageKind::Sample => (
            meta_dir.join(SAMPLE_IMAGE_DIR),
            format!("imp_{}.{ext}", uuid::Uuid::new_v4()),
        ),
        MetaImageKind::Detail => (
            meta_dir.join(DETAIL_IMAGE_DIR),
            format!("{}.{ext}", uuid::Uuid::new_v4()),
        ),
        MetaImageKind::Changelog => (
            meta_dir.join(CHANGELOG_IMAGE_DIR),
            format!("{}.{ext}", uuid::Uuid::new_v4()),
        ),
    };
    fs::create_dir_all(scanner::extend_path(&dir))?;
    let dest = dir.join(name);
    if matches!(kind, MetaImageKind::Cover) && source != dest {
        remove_game_cover_files(&meta_dir);
    } else if dest.exists() {
        let _ = fs::remove_file(scanner::extend_path(&dest));
    }
    fs::copy(scanner::extend_path(source), scanner::extend_path(&dest))?;
    Ok(dest.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// 在线图片下载、校验与落盘
// ---------------------------------------------------------------------------

fn remove_game_cover_files(meta_dir: &Path) {
    for ext in DETAIL_IMAGE_EXTS {
        let candidate = meta_dir.join(format!("cover.{ext}"));
        if candidate.is_file() {
            let _ = fs::remove_file(scanner::extend_path(&candidate));
        }
    }
}

fn validate_online_image_url(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput("请输入图片网址".into()));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| AppError::InvalidInput("仅支持 http:// 或 https:// 图片网址".into()))?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err(AppError::InvalidInput("图片网址缺少主机名".into()));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| AppError::InvalidInput("图片网址格式无效".into()))?;
    if parsed.host_str().is_none() {
        return Err(AppError::InvalidInput("图片网址缺少主机名".into()));
    }
    Ok(parsed.to_string())
}

fn extract_origin_referer(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}/", parsed.scheme()),
        None => format!("{}://{host}/", parsed.scheme()),
    };
    Some(origin)
}

fn detect_image_ext_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    None
}

fn detect_image_ext_from_content_type(ct: &str) -> Option<&'static str> {
    let mime = ct.split(';').next()?.trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        _ => None,
    }
}

fn detect_image_ext_from_url(url: &str) -> Option<&'static str> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next_back()?;
    let ext = Path::new(seg)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => Some("jpg"),
        "png" => Some("png"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        "bmp" => Some("bmp"),
        _ => None,
    }
}

fn resolve_downloaded_image_ext(
    bytes: &[u8],
    content_type: Option<&str>,
    url: &str,
) -> AppResult<&'static str> {
    if let Some(ext) = detect_image_ext_from_magic(bytes) {
        return Ok(ext);
    }

    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .next();
    if matches!(trimmed, Some(b'<') | Some(b'{')) {
        return Err(AppError::InvalidInput("下载内容不是有效的图片文件".into()));
    }
    if let Some(ct) = content_type {
        let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if !mime.is_empty() && !mime.starts_with("image/") {
            return Err(AppError::InvalidInput("下载内容不是有效的图片文件".into()));
        }
    }

    if let Some(ext) = content_type.and_then(detect_image_ext_from_content_type) {
        return Ok(ext);
    }
    if let Some(ext) = detect_image_ext_from_url(url) {
        return Ok(ext);
    }
    Err(AppError::InvalidInput(
        "不支持的图片格式（仅支持 jpg / png / webp / gif / bmp）".into(),
    ))
}

fn send_online_image_request(
    client: &Client,
    url: &str,
    referer: Option<&str>,
) -> AppResult<reqwest::blocking::Response> {
    let mut req = client.get(url).header("Accept", ONLINE_IMAGE_ACCEPT);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    req.send()
        .map_err(|e| AppError::Network(format!("图片下载失败: {e}")))
}

fn download_online_image(db: &Db, raw_url: &str) -> AppResult<(Vec<u8>, &'static str)> {
    let url = validate_online_image_url(raw_url)?;
    let cfg = get_network_config(db)?;
    let client = build_client(&cfg, ONLINE_IMAGE_TIMEOUT_SECS)?;
    let referer = extract_origin_referer(&url);

    let mut resp = send_online_image_request(&client, &url, referer.as_deref())?;
    if resp.status() == reqwest::StatusCode::FORBIDDEN && referer.is_some() {
        resp = send_online_image_request(&client, &url, None)?;
    }

    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "图片下载失败（HTTP {}）",
            resp.status().as_u16()
        )));
    }

    if let Some(len) = resp.content_length() {
        if len > ONLINE_IMAGE_MAX_BYTES as u64 {
            return Err(AppError::InvalidInput("图片体积超过 20 MB 上限".into()));
        }
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let mut bytes = Vec::new();
    let mut limited = resp.take((ONLINE_IMAGE_MAX_BYTES + 1) as u64);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| AppError::Network(format!("读取图片流失败: {e}")))?;

    if bytes.len() > ONLINE_IMAGE_MAX_BYTES {
        return Err(AppError::InvalidInput("图片体积超过 20 MB 上限".into()));
    }
    if bytes.is_empty() {
        return Err(AppError::InvalidInput("下载的图片内容为空".into()));
    }

    let ext = resolve_downloaded_image_ext(&bytes, content_type.as_deref(), &url)?;
    Ok((bytes, ext))
}

fn write_downloaded_image(dest: &Path, bytes: &[u8]) -> AppResult<String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(scanner::extend_path(parent))?;
    }
    let mut f = fs::File::create(scanner::extend_path(dest))?;
    f.write_all(bytes)?;
    Ok(dest.to_string_lossy().to_string())
}

pub fn import_meta_image_from_url(
    db: &Db,
    repo_id: i64,
    game_uuid: &str,
    url: &str,
    kind: MetaImageKind,
) -> AppResult<String> {
    let (bytes, ext) = download_online_image(db, url)?;
    let meta_dir = game_meta_dir(repo_id, game_uuid)?;
    let (dir, name) = match kind {
        MetaImageKind::Cover => {
            remove_game_cover_files(&meta_dir);
            (meta_dir, format!("cover.{ext}"))
        }
        MetaImageKind::Sample => (
            meta_dir.join(SAMPLE_IMAGE_DIR),
            format!("imp_{}.{ext}", uuid::Uuid::new_v4()),
        ),
        MetaImageKind::Detail => (
            meta_dir.join(DETAIL_IMAGE_DIR),
            format!("{}.{ext}", uuid::Uuid::new_v4()),
        ),
        MetaImageKind::Changelog => (
            meta_dir.join(CHANGELOG_IMAGE_DIR),
            format!("{}.{ext}", uuid::Uuid::new_v4()),
        ),
    };
    write_downloaded_image(&dir.join(name), &bytes)
}

pub fn import_user_note_image_from_url(
    db: &Db,
    repo_id: i64,
    game_uuid: &str,
    url: &str,
) -> AppResult<String> {
    let (bytes, ext) = download_online_image(db, url)?;
    let dir = user_notes_dir(repo_id, game_uuid)?;
    let dest = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
    write_downloaded_image(&dest, &bytes)
}

pub fn import_global_note_image_from_url(db: &Db, url: &str) -> AppResult<String> {
    let (bytes, ext) = download_online_image(db, url)?;
    let dir = global_notes_dir()?;
    let dest = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
    write_downloaded_image(&dest, &bytes)
}

pub fn import_bookshelf_cover_from_url(
    db: &Db,
    collection_id: i64,
    url: &str,
) -> AppResult<String> {
    let (bytes, ext) = download_online_image(db, url)?;
    let dir = bookshelf_meta_dir()?;
    remove_bookshelf_cover(collection_id);
    let dest = dir.join(format!("{collection_id}.{ext}"));
    write_downloaded_image(&dest, &bytes)
}

/// 将媒体路径归一化为可比对的白名单键（剥离 Windows `\\?\` / `\\?\UNC\` 长路径前缀并统一大小写与分隔符）。
pub(crate) fn normalize_media_path_key(p: &str) -> String {
    #[cfg(windows)]
    {
        let normalized = p.replace('/', "\\");
        let stripped = if let Some(rest) = normalized.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            normalized
        };
        stripped.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        p.to_string()
    }
}

/// 清理指定元数据目录下不再被引用的图集与视频文件。
fn cleanup_unused_media_in_dir(meta_dir: &Path, keep: &HashSet<String>) -> usize {
    let keep_keys: HashSet<String> = keep.iter().map(|p| normalize_media_path_key(p)).collect();
    let mut removed = 0usize;
    // v0.4.0：跨源覆盖时旧视频 / 视频缩略图 / 更新日志配图也要清理，避免磁盘残留
    for sub in [DETAIL_IMAGE_DIR, SAMPLE_IMAGE_DIR, CHANGELOG_IMAGE_DIR, "videos"] {
        let dir = meta_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(scanner::extend_path(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() || keep_keys.contains(&normalize_media_path_key(&path.to_string_lossy()))
            {
                continue;
            }
            if fs::remove_file(scanner::extend_path(&path)).is_ok() {
                removed += 1;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(scanner::extend_path(meta_dir)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name.starts_with("cover.") || name.starts_with("thumb.")) {
                continue;
            }
            if keep_keys.contains(&normalize_media_path_key(&path.to_string_lossy())) {
                continue;
            }
            if fs::remove_file(scanner::extend_path(&path)).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 清理不再被引用的图集文件：详情配图 / 样本图目录，以及根目录下旧的 `cover.*`。
/// 其它目录（staging）与用户目录外的文件绝不动。
pub fn cleanup_unused_media(repo_id: i64, game_uuid: &str, keep: &HashSet<String>) -> usize {
    let Ok(meta_dir) = game_meta_dir(repo_id, game_uuid) else {
        return 0;
    };
    cleanup_unused_media_in_dir(&meta_dir, keep)
}

fn file_intact(path: &Option<String>) -> bool {
    path.as_ref()
        .map(|p| fs::metadata(scanner::extend_path(Path::new(p))).map(|m| m.len() > 0).unwrap_or(false))
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldCompare {
    SkipSame,
    AutoFill,
    Conflict,
}

pub fn compare_opt_str(old: &Option<String>, new: &Option<String>) -> FieldCompare {
    match (old.as_deref().map(str::trim).filter(|s| !s.is_empty()), new.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
        (_, None) => FieldCompare::SkipSame,
        (None, Some(_)) => FieldCompare::AutoFill,
        (Some(a), Some(b)) if a == b => FieldCompare::SkipSame,
        (Some(_), Some(_)) => FieldCompare::Conflict,
    }
}

pub fn compare_metadata(
    old: Option<&GameMetadata>,
    new: &GameMetadata,
    download_video: bool,
) -> Vec<(String, FieldCompare)> {
    let Some(old) = old else {
        // 无本地元数据时全部自动填入
        return vec![
            ("workno", FieldCompare::AutoFill),
            ("title", FieldCompare::AutoFill),
            ("work_type", FieldCompare::AutoFill),
            ("age_category", FieldCompare::AutoFill),
            ("series_name", FieldCompare::AutoFill),
            ("maker_name", FieldCompare::AutoFill),
            ("maker_id", FieldCompare::AutoFill),
            ("release_date", FieldCompare::AutoFill),
            ("rating", FieldCompare::AutoFill),
            ("tags", FieldCompare::AutoFill),
            ("creators", FieldCompare::AutoFill),
            ("details", FieldCompare::AutoFill),
            ("changelog", FieldCompare::AutoFill),
            ("cover", FieldCompare::AutoFill),
            ("thumb", FieldCompare::AutoFill),
            ("samples", FieldCompare::AutoFill),
            ("videos", FieldCompare::AutoFill),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    };

    let mut out = Vec::new();
    for (k, o, n) in [
        ("workno", &old.workno, &new.workno),
        ("title", &old.title, &new.title),
        ("work_type", &old.work_type, &new.work_type),
        ("age_category", &old.age_category, &new.age_category),
        ("series_name", &old.series_name, &new.series_name),
        ("maker_name", &old.maker_name, &new.maker_name),
        ("maker_id", &old.maker_id, &new.maker_id),
        ("release_date", &old.release_date, &new.release_date),
    ] {
        out.push((k.to_string(), compare_opt_str(o, n)));
    }

    // rating
    let r_cmp = match (old.rating, new.rating) {
        (_, None) => FieldCompare::SkipSame,
        (None, Some(_)) => FieldCompare::AutoFill,
        (Some(a), Some(b)) if (a - b).abs() < 0.001 => FieldCompare::SkipSame,
        _ => FieldCompare::Conflict,
    };
    out.push(("rating".into(), r_cmp));

    // tags
    let t_cmp = if new.tags.is_empty() {
        FieldCompare::SkipSame
    } else if old.tags.is_empty() {
        FieldCompare::AutoFill
    } else if old.tags == new.tags {
        FieldCompare::SkipSame
    } else {
        FieldCompare::Conflict
    };
    out.push(("tags".into(), t_cmp));

    // creators
    let c_empty_old = old.creators == MetadataCreators::default();
    let c_empty_new = new.creators == MetadataCreators::default();
    let c_cmp = if c_empty_new {
        FieldCompare::SkipSame
    } else if c_empty_old {
        FieldCompare::AutoFill
    } else if old.creators == new.creators {
        FieldCompare::SkipSame
    } else {
        FieldCompare::Conflict
    };
    out.push(("creators".into(), c_cmp));

    // details（按正文与图片 URL 比对）
    let d_cmp = if new.details.is_empty() {
        FieldCompare::SkipSame
    } else if old.details.is_empty() {
        FieldCompare::AutoFill
    } else if details_same(&old.details, &new.details) {
        FieldCompare::SkipSame
    } else {
        FieldCompare::Conflict
    };
    out.push(("details".into(), d_cmp));

    // changelog（按版本、日期、正文、md 开关及图片 URL 比对，忽略 local_path 差异）
    let ch_cmp = if new.changelog.is_empty() {
        FieldCompare::SkipSame
    } else if old.changelog.is_empty() {
        FieldCompare::AutoFill
    } else if changelogs_same(&old.changelog, &new.changelog) {
        FieldCompare::SkipSame
    } else {
        FieldCompare::Conflict
    };
    out.push(("changelog".into(), ch_cmp));

    // cover（URL 相同且本地文件完好 → 静默跳过）
    let cov_cmp = match (&old.cover_url, &new.cover_url) {
        (_, None) => FieldCompare::SkipSame,
        (None, Some(_)) => FieldCompare::AutoFill,
        (Some(a), Some(b)) if a == b && file_intact(&old.cover_local) => FieldCompare::SkipSame,
        (Some(a), Some(b)) if a == b => FieldCompare::AutoFill, // 丢失则静默补下
        _ => FieldCompare::Conflict,
    };
    out.push(("cover".into(), cov_cmp));

    // thumb
    let th_cmp = match (&old.thumb_url, &new.thumb_url) {
        (_, None) => FieldCompare::SkipSame,
        (None, Some(_)) => FieldCompare::AutoFill,
        (Some(a), Some(b)) if a == b && file_intact(&old.thumb_local) => FieldCompare::SkipSame,
        (Some(a), Some(b)) if a == b => FieldCompare::AutoFill,
        _ => FieldCompare::Conflict,
    };
    out.push(("thumb".into(), th_cmp));

    // samples
    let old_sample_urls: Vec<&str> = old.samples.iter().map(|s| s.url.as_str()).collect();
    let new_sample_urls: Vec<&str> = new.samples.iter().map(|s| s.url.as_str()).collect();
    let smp_cmp = if new.samples.is_empty() {
        FieldCompare::SkipSame
    } else if old.samples.is_empty() {
        FieldCompare::AutoFill
    } else if old_sample_urls == new_sample_urls && old.samples.iter().all(|s| file_intact(&s.local_path)) {
        FieldCompare::SkipSame
    } else if old_sample_urls == new_sample_urls {
        FieldCompare::AutoFill
    } else {
        FieldCompare::Conflict
    };
    out.push(("samples".into(), smp_cmp));

    // videos
    // 视频本体：关闭「下载视频到本地」时只看 URL 是否一致，避免每次抓取都误报 auto_filled +1；
    //          打开开关时还要求本地文件完好，否则静默补下（先关后开、文件被删都能恢复）。
    // 视频封面：不受下载开关控制——只要新数据带 thumb_url，就必须有完好的本地缩略图，
    //          否则 AutoFill 触发补下。
    let old_vid_urls: Vec<&str> = old.videos.iter().map(|v| v.url.as_str()).collect();
    let new_vid_urls: Vec<&str> = new.videos.iter().map(|v| v.url.as_str()).collect();
    let video_files_ok = !download_video || old.videos.iter().all(|v| file_intact(&v.local_path));
    let video_thumbs_ok = old.videos.len() == new.videos.len()
        && old.videos.iter().zip(new.videos.iter()).all(|(o, n)| {
            match n.thumb_url.as_deref() {
                None => true,
                Some(nu) => o.thumb_url.as_deref() == Some(nu) && file_intact(&o.thumb_local),
            }
        });
    let vid_cmp = if new.videos.is_empty() {
        FieldCompare::SkipSame
    } else if old.videos.is_empty() {
        FieldCompare::AutoFill
    } else if old_vid_urls == new_vid_urls && video_files_ok && video_thumbs_ok {
        FieldCompare::SkipSame
    } else if old_vid_urls == new_vid_urls {
        FieldCompare::AutoFill
    } else {
        FieldCompare::Conflict
    };
    out.push(("videos".into(), vid_cmp));

    out
}

fn details_same(a: &[MetadataDetailSection], b: &[MetadataDetailSection]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.heading == y.heading
            && x.body == y.body
            && x.images.iter().map(|i| &i.url).collect::<Vec<_>>()
                == y.images.iter().map(|i| &i.url).collect::<Vec<_>>()
            && x.images.iter().all(|i| file_intact(&i.local_path))
    })
}

fn changelogs_same(a: &[MetadataChangelogItem], b: &[MetadataChangelogItem]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.version == y.version
            && x.date == y.date
            && x.body == y.body
            && x.markdown == y.markdown
            && x.images.iter().map(|i| &i.url).collect::<Vec<_>>()
                == y.images.iter().map(|i| &i.url).collect::<Vec<_>>()
            && x.images.iter().all(|i| file_intact(&i.local_path))
    })
}

/// 跨仓库归并时去重合并更新日志（以 `(version.trim(), date.trim(), body.trim())` 为键），
/// 返回新加入条目在 `target` 中的索引（新条目置前），便于调用方迁移配图。
pub fn merge_changelog_dedup(
    target: &mut Vec<MetadataChangelogItem>,
    incoming: &[MetadataChangelogItem],
) -> Vec<usize> {
    let norm_key = |item: &MetadataChangelogItem| -> (String, String, String) {
        (
            item.version.as_deref().unwrap_or("").trim().to_string(),
            item.date.as_deref().unwrap_or("").trim().to_string(),
            item.body.trim().to_string(),
        )
    };
    let mut seen: HashSet<(String, String, String)> = target.iter().map(norm_key).collect();
    let mut to_prepend = Vec::new();
    for item in incoming {
        let key = norm_key(item);
        if seen.insert(key) {
            to_prepend.push(item.clone());
        }
    }
    if to_prepend.is_empty() {
        return Vec::new();
    }
    let added_len = to_prepend.len();
    to_prepend.append(target);
    *target = to_prepend;
    (0..added_len).collect()
}

// ---------------------------------------------------------------------------
// 媒体下载（先入 .staging/<session_id>/，支持取消）
// ---------------------------------------------------------------------------

fn emit_progress(app: &AppHandle, game_id: i64, stage: &str, done: usize, total: usize) {
    emit_progress_stats(app, game_id, stage, done, total, 0, 0, 0, 0);
}

#[allow(clippy::too_many_arguments)]
fn emit_progress_stats(
    app: &AppHandle,
    game_id: i64,
    stage: &str,
    done: usize,
    total: usize,
    downloaded_bytes: u64,
    known_total_bytes: u64,
    speed_bps: u64,
    active_count: usize,
) {
    let _ = app.emit(
        "metadata://progress",
        MetadataProgressEvent {
            game_id,
            stage: stage.to_string(),
            done,
            total,
            downloaded_bytes,
            known_total_bytes,
            speed_bps,
            active_count,
        },
    );
}

struct DownloadMetrics {
    downloaded_bytes: AtomicU64,
    known_total_bytes: AtomicU64,
    active_count: AtomicUsize,
    done_files: AtomicUsize,
    last_speed_bps: AtomicU64,
    stage: Mutex<String>,
}

impl DownloadMetrics {
    fn new(initial_stage: &str) -> Self {
        Self {
            downloaded_bytes: AtomicU64::new(0),
            known_total_bytes: AtomicU64::new(0),
            active_count: AtomicUsize::new(0),
            done_files: AtomicUsize::new(0),
            last_speed_bps: AtomicU64::new(0),
            stage: Mutex::new(initial_stage.to_string()),
        }
    }

    fn set_stage(&self, next: String) {
        if let Ok(mut guard) = self.stage.lock() {
            *guard = next;
        }
    }

    fn stage_text(&self) -> String {
        self.stage.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

struct ActiveGuard<'a> {
    metrics: &'a DownloadMetrics,
}

impl<'a> ActiveGuard<'a> {
    fn new(metrics: &'a DownloadMetrics) -> Self {
        metrics.active_count.fetch_add(1, Ordering::SeqCst);
        Self { metrics }
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.metrics.active_count.fetch_sub(1, Ordering::SeqCst);
    }
}

fn compute_speed_bps(delta_bytes: u64, elapsed_ms: u128) -> u64 {
    if elapsed_ms == 0 {
        return 0;
    }
    ((delta_bytes as f64 * 1000.0) / elapsed_ms as f64).round() as u64
}

fn ext_from_url(url: &str, default_ext: &str) -> String {
    let clean = url.split('?').next().unwrap_or(url);
    clean
        .rsplit('.')
        .next()
        .filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or(default_ext)
        .to_string()
}

const IMAGE_DOWNLOAD_CONCURRENCY: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageDownloadSlot {
    Cover,
    Thumb,
    Sample(usize),
    Detail { sec: usize, img: usize },
    Changelog { item: usize, img: usize },
    VideoThumb(usize),
}

#[derive(Debug, Clone)]
struct ImageDownloadTask {
    slot: ImageDownloadSlot,
    url: String,
    dest: PathBuf,
    required: bool,
    is_video_thumb: bool,
}

enum ImageDownloadOutcome {
    Completed(Vec<(ImageDownloadSlot, String)>),
    Cancelled,
    Failed(AppError),
}

fn download_to_file(
    client: &Client,
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
    metrics: Option<&DownloadMetrics>,
) -> AppResult<bool> {
    let _active_guard = metrics.map(ActiveGuard::new);
    if cancel.load(Ordering::SeqCst) {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(scanner::extend_path(parent))?;
    }
    let mut resp = client
        .get(url)
        .send()
        .map_err(|e| AppError::Network(format!("下载资源失败 ({url}): {e}")))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "下载资源返回 {} ({url})",
            resp.status()
        )));
    }
    if let (Some(m), Some(len)) = (metrics, resp.content_length()) {
        m.known_total_bytes.fetch_add(len, Ordering::SeqCst);
    }
    if cancel.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let ext_dest = scanner::extend_path(dest);
    let mut f = fs::File::create(&ext_dest)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(f);
            let _ = fs::remove_file(&ext_dest);
            return Ok(false);
        }
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(f);
                let _ = fs::remove_file(&ext_dest);
                return Err(AppError::Network(format!("读取资源流失败: {e}")));
            }
        };
        if let Err(e) = f.write_all(&buf[..n]) {
            drop(f);
            let _ = fs::remove_file(&ext_dest);
            return Err(AppError::Io(e));
        }
        if let Some(m) = metrics {
            m.downloaded_bytes.fetch_add(n as u64, Ordering::SeqCst);
        }
    }
    Ok(true)
}

fn run_image_download_tasks<F, P>(
    tasks: &[ImageDownloadTask],
    cancel: &AtomicBool,
    total_downloads: usize,
    downloader: F,
    mut on_progress: P,
) -> ImageDownloadOutcome
where
    F: Fn(&ImageDownloadTask, &AtomicBool) -> AppResult<bool> + Sync,
    P: FnMut(usize, usize, bool) + Send,
{
    if tasks.is_empty() {
        return ImageDownloadOutcome::Completed(Vec::new());
    }
    if cancel.load(Ordering::SeqCst) {
        return ImageDownloadOutcome::Cancelled;
    }

    let worker_count = tasks.len().min(IMAGE_DOWNLOAD_CONCURRENCY);
    let next_idx = AtomicUsize::new(0);
    let done_counter = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let results = Mutex::new(Vec::<(ImageDownloadSlot, String)>::with_capacity(tasks.len()));
    let first_err = Mutex::new(None::<AppError>);
    let progress_cb = Mutex::new(&mut on_progress);

    std::thread::scope(|s| {
        for _ in 0..worker_count {
            s.spawn(|| loop {
                if abort.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::SeqCst);
                if idx >= tasks.len() {
                    break;
                }
                let task = &tasks[idx];
                match downloader(task, cancel) {
                    Ok(true) => {
                        if let Ok(mut guard) = results.lock() {
                            guard.push((task.slot, task.dest.to_string_lossy().to_string()));
                        }
                        let done_now = done_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Ok(mut cb) = progress_cb.lock() {
                            cb(done_now, total_downloads.max(1), task.is_video_thumb);
                        }
                    }
                    Ok(false) => {
                        abort.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(e) => {
                        if task.required {
                            abort.store(true, Ordering::SeqCst);
                            if let Ok(mut err_guard) = first_err.lock() {
                                if err_guard.is_none() {
                                    *err_guard = Some(e);
                                }
                            }
                            break;
                        } else {
                            let done_now = done_counter.fetch_add(1, Ordering::SeqCst) + 1;
                            if let Ok(mut cb) = progress_cb.lock() {
                                cb(done_now, total_downloads.max(1), task.is_video_thumb);
                            }
                        }
                    }
                }
            });
        }
    });

    if cancel.load(Ordering::SeqCst) {
        return ImageDownloadOutcome::Cancelled;
    }
    if let Ok(mut err_guard) = first_err.lock() {
        if let Some(err) = err_guard.take() {
            return ImageDownloadOutcome::Failed(err);
        }
    }
    let collected = results.into_inner().unwrap_or_default();
    ImageDownloadOutcome::Completed(collected)
}

pub fn fetch_and_prepare(
    app: &AppHandle,
    db: &Db,
    game_id: i64,
    source: &str,
    workno: &str,
    force_overwrite: bool,
    steam_changelog_types: &[u32],
    cancel: &AtomicBool,
) -> AppResult<(MetadataFetchOutcome, Option<PendingMetaSession>)> {
    cancel.store(false, Ordering::SeqCst);
    emit_progress(app, game_id, "正在获取在线商品信息...", 0, 1);

    let cfg = get_network_config(db)?;
    let (repo_id, game_uuid, old_meta) = db.with(|conn| {
        let (rid, uuid): (i64, Option<String>) = conn
            .query_row(
                "SELECT repository_id, game_uuid FROM games WHERE id=?1",
                params![game_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(AppError::GameNotFound(game_id))?;
        let uuid = uuid.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let old = load_game_metadata(conn, game_id)?;
        Ok((rid, uuid, old))
    })?;

    if cancel.load(Ordering::SeqCst) {
        return Ok((
            MetadataFetchOutcome {
                status: "cancelled".into(),
                session_id: None,
                conflicts: Vec::new(),
                auto_filled_count: 0,
                skipped_same_count: 0,
            },
            None,
        ));
    }

    // ── 按数据源抓取：内置仅 Steam；其他数据源由已启用插件 provider 提供（v0.4.0 插件插槽）──
    let mut plugin_force_video = false;
    let mut new_meta = match crate::plugins::find_provider(source) {
        Some(_) => {
            let (meta, force) = crate::plugins::fetch_via_plugin(db, game_id, source, workno, &cfg)?
                .ok_or_else(|| AppError::Internal("插件数据源在抓取过程中被禁用".into()))?;
            plugin_force_video = force;
            meta
        }
        None if source == "steam" => {
            fetch_steam_detail(&cfg, game_id, workno, steam_changelog_types)?
        }
        None => {
            return Err(AppError::InvalidInput(format!(
                "数据源「{source}」不可用：内置数据源仅 Steam，其他数据源需在设置中启用对应的扩展插件"
            )));
        }
    };

    // 跨主源（各主源之间）必须整条覆盖：前端确认后传 force_overwrite
    let same_main = old_meta
        .as_ref()
        .map(|m| main_source(&m.source) == main_source(&new_meta.source));
    if old_meta.is_some() && same_main == Some(false) && !force_overwrite {
        return Ok((
            MetadataFetchOutcome {
                status: "needs_overwrite".into(),
                session_id: None,
                conflicts: Vec::new(),
                auto_filled_count: 0,
                skipped_same_count: 0,
            },
            None,
        ));
    }
    let overwrite = old_meta.is_some() && same_main == Some(false) && force_overwrite;

    // 同主源：字段级比对；跨主源整条覆盖：跳过比对、媒体全量刷新
    let cmp_map: HashMap<String, FieldCompare> = if overwrite {
        HashMap::new()
    } else {
        compare_metadata(old_meta.as_ref(), &new_meta, cfg.download_video)
            .into_iter()
            .collect()
    };
    let need = |key: &str| -> bool {
        overwrite
            || matches!(
                cmp_map.get(key),
                Some(FieldCompare::AutoFill | FieldCompare::Conflict)
            )
    };
    let need_cover = need("cover");
    let need_thumb = need("thumb");
    let need_samples = need("samples");
    let need_details = need("details");
    let need_changelog = need("changelog");
    let need_video_thumbs = need("videos");
    // 插件 fetch 可要求强制下载视频（如带 token 的直链，防过期），无视「下载视频」开关
    let force_videos = plugin_force_video;
    let need_videos = (cfg.download_video || force_videos) && need_video_thumbs;

    let mut total_downloads = 0usize;
    if need_cover && new_meta.cover_url.is_some() {
        total_downloads += 1;
    }
    if need_thumb && new_meta.thumb_url.is_some() {
        total_downloads += 1;
    }
    if need_samples {
        total_downloads += new_meta.samples.len();
    }
    if need_details {
        total_downloads += new_meta
            .details
            .iter()
            .map(|s| s.images.len())
            .sum::<usize>();
    }
    if need_changelog {
        total_downloads += new_meta
            .changelog
            .iter()
            .map(|c| c.images.len())
            .sum::<usize>();
    }
    if need_video_thumbs {
        total_downloads += new_meta
            .videos
            .iter()
            .filter(|v| v.thumb_url.is_some())
            .count();
    }
    if need_videos {
        total_downloads += new_meta.videos.len();
    }

    let session_id = uuid::Uuid::new_v4().to_string();
    let meta_dir = game_meta_dir(repo_id, &game_uuid)?;
    let staging_dir = meta_dir.join(".staging").join(&session_id);
    fs::create_dir_all(scanner::extend_path(&staging_dir))?;

    let client = build_client(&cfg, 30)?;

    let abort_cleanup = |st_dir: &Path| {
        let _ = fs::remove_dir_all(scanner::extend_path(st_dir));
    };

    // 收集所有图片/视频封面下载任务，通过动态派发并发池下载
    let mut tasks: Vec<ImageDownloadTask> = Vec::with_capacity(total_downloads);
    if need_cover {
        if let Some(url) = &new_meta.cover_url {
            let ext = ext_from_url(url, "jpg");
            tasks.push(ImageDownloadTask {
                slot: ImageDownloadSlot::Cover,
                url: url.clone(),
                dest: staging_dir.join(format!("cover.{ext}")),
                required: true,
                is_video_thumb: false,
            });
        }
    }
    if need_thumb {
        if let Some(url) = &new_meta.thumb_url {
            let ext = ext_from_url(url, "jpg");
            tasks.push(ImageDownloadTask {
                slot: ImageDownloadSlot::Thumb,
                url: url.clone(),
                dest: staging_dir.join(format!("thumb.{ext}")),
                required: true,
                is_video_thumb: false,
            });
        }
    }
    if need_samples {
        for (i, smp) in new_meta.samples.iter().enumerate() {
            let ext = ext_from_url(&smp.url, "jpg");
            tasks.push(ImageDownloadTask {
                slot: ImageDownloadSlot::Sample(i),
                url: smp.url.clone(),
                dest: staging_dir.join("samples").join(format!("smp_{i}.{ext}")),
                required: false,
                is_video_thumb: false,
            });
        }
    }
    if need_details {
        let mut img_idx = 0usize;
        for (sec_idx, sec) in new_meta.details.iter().enumerate() {
            for (im_idx, im) in sec.images.iter().enumerate() {
                img_idx += 1;
                let ext = ext_from_url(&im.url, "jpg");
                tasks.push(ImageDownloadTask {
                    slot: ImageDownloadSlot::Detail {
                        sec: sec_idx,
                        img: im_idx,
                    },
                    url: im.url.clone(),
                    dest: staging_dir
                        .join("detail_images")
                        .join(format!("det_{img_idx}.{ext}")),
                    required: false,
                    is_video_thumb: false,
                });
            }
        }
    }
    if need_changelog {
        let mut ch_idx = 0usize;
        for (item_idx, ch) in new_meta.changelog.iter().enumerate() {
            for (im_idx, im) in ch.images.iter().enumerate() {
                ch_idx += 1;
                let ext = ext_from_url(&im.url, "jpg");
                tasks.push(ImageDownloadTask {
                    slot: ImageDownloadSlot::Changelog {
                        item: item_idx,
                        img: im_idx,
                    },
                    url: im.url.clone(),
                    dest: staging_dir
                        .join(CHANGELOG_IMAGE_DIR)
                        .join(format!("chg_{ch_idx}.{ext}")),
                    required: false,
                    is_video_thumb: false,
                });
            }
        }
    }
    if need_video_thumbs {
        for (i, vid) in new_meta.videos.iter().enumerate() {
            let Some(thumb_url) = vid.thumb_url.as_ref() else {
                continue;
            };
            let ext = ext_from_url(thumb_url, "jpg");
            tasks.push(ImageDownloadTask {
                slot: ImageDownloadSlot::VideoThumb(i),
                url: thumb_url.clone(),
                dest: staging_dir
                    .join("videos")
                    .join(format!("pv_{i}_thumb.{ext}")),
                required: false,
                is_video_thumb: true,
            });
        }
    }

    let initial_stage = if !tasks.is_empty() {
        format!("正在下载图片 0 / {total_downloads}")
    } else if need_videos && !new_meta.videos.is_empty() {
        format!("正在下载视频 0 / {total_downloads}")
    } else {
        "正在处理元数据...".to_string()
    };
    let metrics = DownloadMetrics::new(&initial_stage);
    let stop_sampler = AtomicBool::new(false);

    if !tasks.is_empty() {
        emit_progress_stats(
            app,
            game_id,
            &initial_stage,
            0,
            total_downloads.max(1),
            0,
            0,
            0,
            0,
        );
    }

    let download_res: AppResult<bool> = std::thread::scope(|s| {
        let _sampler = if !tasks.is_empty() || (need_videos && !new_meta.videos.is_empty()) {
            Some(s.spawn(|| {
                let mut prev_bytes = 0u64;
                let mut prev_at = Instant::now();
                loop {
                    for _ in 0..5 {
                        if stop_sampler.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if stop_sampler.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                        return;
                    }
                    let now_bytes = metrics.downloaded_bytes.load(Ordering::SeqCst);
                    let now_at = Instant::now();
                    let delta = now_bytes.saturating_sub(prev_bytes);
                    let elapsed_ms = now_at.duration_since(prev_at).as_millis();
                    let speed = compute_speed_bps(delta, elapsed_ms);
                    metrics.last_speed_bps.store(speed, Ordering::SeqCst);
                    prev_bytes = now_bytes;
                    prev_at = now_at;

                    emit_progress_stats(
                        app,
                        game_id,
                        &metrics.stage_text(),
                        metrics.done_files.load(Ordering::SeqCst),
                        total_downloads.max(1),
                        now_bytes,
                        metrics.known_total_bytes.load(Ordering::SeqCst),
                        speed,
                        metrics.active_count.load(Ordering::SeqCst),
                    );
                }
            }))
        } else {
            None
        };

        let image_outcome = run_image_download_tasks(
            &tasks,
            cancel,
            total_downloads,
            |task, cancel_flag| {
                download_to_file(&client, &task.url, &task.dest, cancel_flag, Some(&metrics))
            },
            |done_now, total, is_video_thumb| {
                let label = if is_video_thumb {
                    "正在下载视频封面"
                } else {
                    "正在下载图片"
                };
                let stage = format!("{label} {done_now} / {total}");
                metrics.done_files.store(done_now, Ordering::SeqCst);
                metrics.set_stage(stage.clone());
                emit_progress_stats(
                    app,
                    game_id,
                    &stage,
                    done_now,
                    total,
                    metrics.downloaded_bytes.load(Ordering::SeqCst),
                    metrics.known_total_bytes.load(Ordering::SeqCst),
                    metrics.last_speed_bps.load(Ordering::SeqCst),
                    metrics.active_count.load(Ordering::SeqCst),
                );
            },
        );

        match image_outcome {
            ImageDownloadOutcome::Cancelled => {
                stop_sampler.store(true, Ordering::SeqCst);
                return Ok(false);
            }
            ImageDownloadOutcome::Failed(e) => {
                stop_sampler.store(true, Ordering::SeqCst);
                return Err(e);
            }
            ImageDownloadOutcome::Completed(paths) => {
                for (slot, local_path) in paths {
                    match slot {
                        ImageDownloadSlot::Cover => new_meta.cover_local = Some(local_path),
                        ImageDownloadSlot::Thumb => new_meta.thumb_local = Some(local_path),
                        ImageDownloadSlot::Sample(i) => {
                            if let Some(smp) = new_meta.samples.get_mut(i) {
                                smp.local_path = Some(local_path);
                            }
                        }
                        ImageDownloadSlot::Detail { sec, img } => {
                            if let Some(s) = new_meta.details.get_mut(sec) {
                                if let Some(im) = s.images.get_mut(img) {
                                    im.local_path = Some(local_path);
                                }
                            }
                        }
                        ImageDownloadSlot::Changelog { item, img } => {
                            if let Some(ch) = new_meta.changelog.get_mut(item) {
                                if let Some(im) = ch.images.get_mut(img) {
                                    im.local_path = Some(local_path);
                                }
                            }
                        }
                        ImageDownloadSlot::VideoThumb(i) => {
                            if let Some(vid) = new_meta.videos.get_mut(i) {
                                vid.thumb_local = Some(local_path);
                            }
                        }
                    }
                }
            }
        }

        let mut done = tasks.len();

        // 可选下载视频到本地（视频体积可达数十 MB，单独用长超时 client，避免 30s 总超时被掐断）
        if need_videos && !new_meta.videos.is_empty() {
            let video_client = build_client(&cfg, 300)?;
            for (i, vid) in new_meta.videos.iter_mut().enumerate() {
                done += 1;
                let stage = format!("正在下载视频 {done} / {total_downloads}");
                metrics.done_files.store(done, Ordering::SeqCst);
                metrics.set_stage(stage.clone());
                emit_progress_stats(
                    app,
                    game_id,
                    &stage,
                    done,
                    total_downloads.max(1),
                    metrics.downloaded_bytes.load(Ordering::SeqCst),
                    metrics.known_total_bytes.load(Ordering::SeqCst),
                    metrics.last_speed_bps.load(Ordering::SeqCst),
                    metrics.active_count.load(Ordering::SeqCst),
                );
                let lower = vid.url.to_lowercase();
                if lower.contains(".mp4") || lower.contains(".webm") {
                    let ext = ext_from_url(&vid.url, "mp4");
                    let dest = staging_dir.join("videos").join(format!("pv_{i}.{ext}"));
                    match download_to_file(&video_client, &vid.url, &dest, cancel, Some(&metrics)) {
                        Ok(true) => vid.local_path = Some(dest.to_string_lossy().to_string()),
                        Ok(false) => {
                            stop_sampler.store(true, Ordering::SeqCst);
                            return Ok(false);
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        stop_sampler.store(true, Ordering::SeqCst);
        Ok(true)
    });

    match download_res {
        Ok(true) => {}
        Ok(false) => {
            abort_cleanup(&staging_dir);
            return Ok((cancelled_outcome(), None));
        }
        Err(e) => {
            abort_cleanup(&staging_dir);
            return Err(e);
        }
    }

    // ── 跨主源整条覆盖：跳过 compare，直接把新元数据写入并清理旧磁盘缓存 ──
    if overwrite {
        let mut final_meta = new_meta.clone();
        for key in ["cover", "thumb", "samples", "details", "changelog", "videos"] {
            apply_field_from_new(&mut final_meta, &new_meta, key, &meta_dir)?;
        }
        write_meta_anchor(&meta_dir, &game_uuid, final_meta.workno.as_deref())?;
        db.with(|conn| save_game_metadata(conn, &final_meta))?;
        let keep = collect_local_paths(&final_meta);
        let _ = cleanup_unused_media(repo_id, &game_uuid, &keep);
        let _ = fs::remove_dir_all(scanner::extend_path(&staging_dir));
        return Ok((
            MetadataFetchOutcome {
                status: "applied".into(),
                session_id: None,
                conflicts: Vec::new(),
                auto_filled_count: 0,
                skipped_same_count: 0,
            },
            None,
        ));
    }

    // 构建自动填入后的基线 & 冲突列表
    let mut merged_auto = old_meta.clone().unwrap_or_else(|| GameMetadata {
        game_id,
        source: new_meta.source.clone(),
        updated_at: Db::now(),
        ..Default::default()
    });
    merged_auto.source = new_meta.source.clone();
    if let Some(url) = new_meta
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        merged_auto.source_url = Some(url.to_string());
    }
    merged_auto.updated_at = Db::now();

    let mut auto_filled = 0usize;
    let mut skipped_same = 0usize;
    let mut conflicts = Vec::new();
    let mut conflict_keys = Vec::new();

    for (key, cmp) in &cmp_map {
        match cmp {
            FieldCompare::SkipSame => skipped_same += 1,
            FieldCompare::AutoFill => {
                auto_filled += 1;
                apply_field_from_new(&mut merged_auto, &new_meta, key, &meta_dir)?;
            }
            FieldCompare::Conflict => {
                conflict_keys.push(key.clone());
                if let Some(old_ref) = &old_meta {
                    conflicts.push(build_conflict_field(key, old_ref, &new_meta));
                }
            }
        }
    }

    if conflicts.is_empty() {
        // 无冲突：落锚点、写 DB、清理 staging
        write_meta_anchor(&meta_dir, &game_uuid, merged_auto.workno.as_deref())?;
        db.with(|conn| save_game_metadata(conn, &merged_auto))?;
        let _ = fs::remove_dir_all(scanner::extend_path(&staging_dir));
        return Ok((
            MetadataFetchOutcome {
                status: "applied".into(),
                session_id: None,
                conflicts: Vec::new(),
                auto_filled_count: auto_filled,
                skipped_same_count: skipped_same,
            },
            None,
        ));
    }

    let pending = PendingMetaSession {
        game_id,
        repository_id: repo_id,
        game_uuid,
        staging_dir,
        merged_auto,
        candidate_new: new_meta,
        conflict_keys,
    };

    Ok((
        MetadataFetchOutcome {
            status: "conflict".into(),
            session_id: Some(session_id),
            conflicts,
            auto_filled_count: auto_filled,
            skipped_same_count: skipped_same,
        },
        Some(pending),
    ))
}

fn cancelled_outcome() -> MetadataFetchOutcome {
    MetadataFetchOutcome {
        status: "cancelled".into(),
        session_id: None,
        conflicts: Vec::new(),
        auto_filled_count: 0,
        skipped_same_count: 0,
    }
}

/// 跨源覆盖判断用的「主源」：内置 `steam` / `manual`；插件 provider / 子源 → 其主 provider id。
/// 未知来源（如历史档案的旧数据源标识）原样返回，保证同标识互相视为同源。
pub fn main_source(source: &str) -> String {
    match source {
        "steam" | "manual" => source.to_string(),
        other => crate::plugins::provider_main_source(other).unwrap_or_else(|| other.to_string()),
    }
}

/// 收集元数据引用的全部本地文件（整条覆盖时用于清理旧缓存）
fn collect_local_paths(meta: &GameMetadata) -> HashSet<String> {
    let mut keep: HashSet<String> = HashSet::new();
    if let Some(p) = &meta.cover_local {
        keep.insert(p.clone());
    }
    if let Some(p) = &meta.thumb_local {
        keep.insert(p.clone());
    }
    for s in &meta.samples {
        if let Some(p) = &s.local_path {
            keep.insert(p.clone());
        }
    }
    for sec in &meta.details {
        for im in &sec.images {
            if let Some(p) = &im.local_path {
                keep.insert(p.clone());
            }
        }
    }
    for ch in &meta.changelog {
        for im in &ch.images {
            if let Some(p) = &im.local_path {
                keep.insert(p.clone());
            }
        }
    }
    for v in &meta.videos {
        if let Some(p) = &v.local_path {
            keep.insert(p.clone());
        }
        if let Some(p) = &v.thumb_local {
            keep.insert(p.clone());
        }
    }
    keep
}

fn move_file_into_meta(src_opt: &Option<String>, dest: PathBuf) -> AppResult<Option<String>> {
    let Some(src) = src_opt else {
        return Ok(None);
    };
    let src_p = Path::new(src);
    if !src_p.exists() {
        return Ok(None);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(scanner::extend_path(parent))?;
    }
    if dest.exists() {
        let _ = fs::remove_file(scanner::extend_path(&dest));
    }
    if fs::rename(scanner::extend_path(src_p), scanner::extend_path(&dest)).is_err() {
        fs::copy(scanner::extend_path(src_p), scanner::extend_path(&dest))?;
        let _ = fs::remove_file(scanner::extend_path(src_p));
    }
    Ok(Some(dest.to_string_lossy().to_string()))
}

fn apply_field_from_new(
    target: &mut GameMetadata,
    new_meta: &GameMetadata,
    key: &str,
    meta_dir: &Path,
) -> AppResult<()> {
    match key {
        "workno" => target.workno = new_meta.workno.clone(),
        "title" => target.title = new_meta.title.clone(),
        "work_type" => target.work_type = new_meta.work_type.clone(),
        "age_category" => target.age_category = new_meta.age_category.clone(),
        "series_name" => target.series_name = new_meta.series_name.clone(),
        "maker_name" => target.maker_name = new_meta.maker_name.clone(),
        "maker_id" => target.maker_id = new_meta.maker_id.clone(),
        "release_date" => target.release_date = new_meta.release_date.clone(),
        "rating" => target.rating = new_meta.rating,
        "tags" => target.tags = new_meta.tags.clone(),
        "creators" => target.creators = new_meta.creators.clone(),
        "changelog" => {
            let mut items = Vec::new();
            let mut idx = 0usize;
            for ch in &new_meta.changelog {
                let mut imgs = Vec::new();
                for im in &ch.images {
                    idx += 1;
                    let ext = ext_from_url(&im.url, "jpg");
                    let local = move_file_into_meta(
                        &im.local_path,
                        meta_dir
                            .join(CHANGELOG_IMAGE_DIR)
                            .join(format!("chg_{idx}.{ext}")),
                    )?;
                    imgs.push(MetadataImageAsset {
                        url: im.url.clone(),
                        local_path: local,
                    });
                }
                items.push(MetadataChangelogItem {
                    version: ch.version.clone(),
                    date: ch.date.clone(),
                    body: ch.body.clone(),
                    markdown: ch.markdown,
                    images: imgs,
                });
            }
            target.changelog = items;
        }
        "cover" => {
            target.cover_url = new_meta.cover_url.clone();
            if let Some(src) = &new_meta.cover_local {
                let ext = ext_from_url(src, "jpg");
                target.cover_local =
                    move_file_into_meta(&new_meta.cover_local, meta_dir.join(format!("cover.{ext}")))?;
            }
        }
        "thumb" => {
            target.thumb_url = new_meta.thumb_url.clone();
            if let Some(src) = &new_meta.thumb_local {
                let ext = ext_from_url(src, "jpg");
                target.thumb_local =
                    move_file_into_meta(&new_meta.thumb_local, meta_dir.join(format!("thumb.{ext}")))?;
            }
        }
        "samples" => {
            let mut moved = Vec::new();
            for (i, s) in new_meta.samples.iter().enumerate() {
                let ext = ext_from_url(&s.url, "jpg");
                let local = move_file_into_meta(
                    &s.local_path,
                    meta_dir.join("samples").join(format!("smp_{i}.{ext}")),
                )?;
                moved.push(MetadataImageAsset {
                    url: s.url.clone(),
                    local_path: local,
                });
            }
            target.samples = moved;
        }
        "details" => {
            let mut secs = Vec::new();
            let mut idx = 0usize;
            for sec in &new_meta.details {
                let mut imgs = Vec::new();
                for im in &sec.images {
                    idx += 1;
                    let ext = ext_from_url(&im.url, "jpg");
                    let local = move_file_into_meta(
                        &im.local_path,
                        meta_dir.join("detail_images").join(format!("det_{idx}.{ext}")),
                    )?;
                    imgs.push(MetadataImageAsset {
                        url: im.url.clone(),
                        local_path: local,
                    });
                }
                secs.push(MetadataDetailSection {
                    heading: sec.heading.clone(),
                    body: sec.body.clone(),
                    images: imgs,
                    markdown: sec.markdown,
                });
            }
            target.details = secs;
        }
        "videos" => {
            // 保护：补下缩略图触发 AutoFill 时，新数据里同 URL 的 local_path 往往为 None
            //（此前关掉了「下载视频」），不能把旧的完好本地视频覆盖成 None。
            let old_local: HashMap<String, String> = target
                .videos
                .iter()
                .filter(|v| file_intact(&v.local_path))
                .filter_map(|v| v.local_path.clone().map(|p| (v.url.clone(), p)))
                .collect();
            let old_thumbs: HashMap<String, String> = target
                .videos
                .iter()
                .filter(|v| file_intact(&v.thumb_local))
                .filter_map(|v| match (&v.thumb_url, &v.thumb_local) {
                    (Some(url), Some(p)) => Some((url.clone(), p.clone())),
                    _ => None,
                })
                .collect();

            let mut vids = Vec::new();
            for (i, v) in new_meta.videos.iter().enumerate() {
                let ext = ext_from_url(&v.url, "mp4");
                let local = move_file_into_meta(
                    &v.local_path,
                    meta_dir.join("videos").join(format!("pv_{i}.{ext}")),
                )?
                .or_else(|| old_local.get(&v.url).cloned());
                let thumb_ext = ext_from_url(v.thumb_url.as_deref().unwrap_or("jpg"), "jpg");
                let thumb_local = move_file_into_meta(
                    &v.thumb_local,
                    meta_dir
                        .join("videos")
                        .join(format!("pv_{i}_thumb.{thumb_ext}")),
                )?
                .or_else(|| {
                    v.thumb_url
                        .as_deref()
                        .and_then(|u| old_thumbs.get(u).cloned())
                });
                vids.push(MetadataVideoAsset {
                    url: v.url.clone(),
                    local_path: local,
                    title: v.title.clone(),
                    thumb_url: v.thumb_url.clone(),
                    thumb_local,
                });
            }
            target.videos = vids;
        }
        _ => {}
    }
    Ok(())
}

fn build_conflict_field(
    key: &str,
    old: &GameMetadata,
    new: &GameMetadata,
) -> MetadataConflictField {
    let label = match key {
        "workno" => "作品编号",
        "title" => "作品标题",
        "work_type" => "作品类型",
        "age_category" => "年龄分级",
        "series_name" => "所属系列",
        "maker_name" => "社团 / 品牌",
        "maker_id" => "社团 / 品牌 ID",
        "release_date" => "发售日期",
        "rating" => "社区评分",
        "tags" => "官方标签",
        "creators" => "制作人员（画师/脚本/声优/音乐）",
        "details" => "长图文详情报告",
        "changelog" => "更新说明",
        "cover" => "高清主封面",
        "thumb" => "官方缩略图",
        "samples" => "样本预览图",
        "videos" => "视频资源",
        _ => key,
    }
    .to_string();

    match key {
        "tags" => MetadataConflictField {
            key: key.into(),
            label,
            kind: "tags".into(),
            old_display: format!("{} 个标签", old.tags.len()),
            new_display: format!("{} 个标签", new.tags.len()),
            // 冲突卡片展示中文原名（库里存的是 genre_id，直接展示会是 "326"）
            old_tags: crate::catalog::catalog().display_tag_list(&old.tags),
            new_tags: crate::catalog::catalog().display_tag_list(&new.tags),
            old_thumb: None,
            new_thumb: None,
        },
        "cover" | "thumb" => {
            let (ou, ol, nu, nl) = if key == "cover" {
                (&old.cover_url, &old.cover_local, &new.cover_url, &new.cover_local)
            } else {
                (&old.thumb_url, &old.thumb_local, &new.thumb_url, &new.thumb_local)
            };
            MetadataConflictField {
                key: key.into(),
                label,
                kind: "media".into(),
                old_display: format!("1 张（{}）", ou.as_deref().unwrap_or("本地")),
                new_display: format!("1 张（{}）", nu.as_deref().unwrap_or("新获取")),
                old_tags: Vec::new(),
                new_tags: Vec::new(),
                old_thumb: ol.clone(),
                new_thumb: nl.clone(),
            }
        }
        "samples" => MetadataConflictField {
            key: key.into(),
            label,
            kind: "media".into(),
            old_display: format!("样本图 {} 张", old.samples.len()),
            new_display: format!("样本图 {} 张", new.samples.len()),
            old_tags: Vec::new(),
            new_tags: Vec::new(),
            old_thumb: old.samples.first().and_then(|s| s.local_path.clone()),
            new_thumb: new.samples.first().and_then(|s| s.local_path.clone()),
        },
        "details" => {
            let old_text = old
                .details
                .iter()
                .map(|s| s.body.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let new_text = new
                .details
                .iter()
                .map(|s| s.body.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            MetadataConflictField {
                key: key.into(),
                label,
                kind: "fold".into(),
                old_display: old_text,
                new_display: new_text,
                old_tags: Vec::new(),
                new_tags: Vec::new(),
                old_thumb: None,
                new_thumb: None,
            }
        }
        "videos" => MetadataConflictField {
            key: key.into(),
            label,
            kind: "video".into(),
            old_display: old
                .videos
                .iter()
                .map(|v| v.url.as_str())
                .collect::<Vec<_>>()
                .join(" / "),
            new_display: new
                .videos
                .iter()
                .map(|v| v.url.as_str())
                .collect::<Vec<_>>()
                .join(" / "),
            old_tags: Vec::new(),
            new_tags: Vec::new(),
            old_thumb: None,
            new_thumb: None,
        },
        _ => {
            let (ov, nv) = match key {
                "workno" => (old.workno.clone().unwrap_or_default(), new.workno.clone().unwrap_or_default()),
                "title" => (old.title.clone().unwrap_or_default(), new.title.clone().unwrap_or_default()),
                "work_type" => (old.work_type.clone().unwrap_or_default(), new.work_type.clone().unwrap_or_default()),
                "age_category" => (old.age_category.clone().unwrap_or_default(), new.age_category.clone().unwrap_or_default()),
                "series_name" => (old.series_name.clone().unwrap_or_default(), new.series_name.clone().unwrap_or_default()),
                "maker_name" => (old.maker_name.clone().unwrap_or_default(), new.maker_name.clone().unwrap_or_default()),
                "maker_id" => (old.maker_id.clone().unwrap_or_default(), new.maker_id.clone().unwrap_or_default()),
                "release_date" => (old.release_date.clone().unwrap_or_default(), new.release_date.clone().unwrap_or_default()),
                "rating" => (
                    old.rating.map(|r| format!("{r:.2}")).unwrap_or_default(),
                    new.rating.map(|r| format!("{r:.2}")).unwrap_or_default(),
                ),
                "creators" => (
                    format!("{:?}", old.creators),
                    format!("{:?}", new.creators),
                ),
                "changelog" => (
                    format!("{} 条更新记录", old.changelog.len()),
                    format!("{} 条更新记录", new.changelog.len()),
                ),
                _ => (String::new(), String::new()),
            };
            MetadataConflictField {
                key: key.into(),
                label,
                kind: "text".into(),
                old_display: ov,
                new_display: nv,
                old_tags: Vec::new(),
                new_tags: Vec::new(),
                old_thumb: None,
                new_thumb: None,
            }
        }
    }
}

pub fn resolve_conflict(
    db: &Db,
    mut session: PendingMetaSession,
    choices: &[MetadataConflictChoice],
) -> AppResult<()> {
    let choice_map: HashMap<&str, &str> = choices
        .iter()
        .map(|c| (c.key.as_str(), c.choice.as_str()))
        .collect();
    let meta_dir = game_meta_dir(session.repository_id, &session.game_uuid)?;

    for key in &session.conflict_keys {
        if choice_map.get(key.as_str()).copied() == Some("new") {
            apply_field_from_new(&mut session.merged_auto, &session.candidate_new, key, &meta_dir)?;
        }
    }

    write_meta_anchor(&meta_dir, &session.game_uuid, session.merged_auto.workno.as_deref())?;
    db.with(|conn| save_game_metadata(conn, &session.merged_auto))?;
    let _ = fs::remove_dir_all(scanner::extend_path(&session.staging_dir));
    Ok(())
}

pub fn cancel_conflict(db: &Db, session: PendingMetaSession) -> AppResult<()> {
    // 空缺字段（已合入 merged_auto）保留，冲突字段保持原本内容，新暂存文件直接丢弃
    let meta_dir = game_meta_dir(session.repository_id, &session.game_uuid)?;
    let has_any = session.merged_auto.workno.is_some()
        || session.merged_auto.title.is_some()
        || !session.merged_auto.tags.is_empty();
    if has_any {
        write_meta_anchor(&meta_dir, &session.game_uuid, session.merged_auto.workno.as_deref())?;
        db.with(|conn| save_game_metadata(conn, &session.merged_auto))?;
    }
    let _ = fs::remove_dir_all(scanner::extend_path(&session.staging_dir));
    Ok(())
}

/// 按需检查详情页视频本地文件是否可用（不阻塞程序启动）
pub fn check_game_videos(db: &Db, game_id: i64) -> AppResult<Vec<VideoAvailability>> {
    let meta = db.with(|conn| load_game_metadata(conn, game_id))?;
    let Some(meta) = meta else {
        return Ok(Vec::new());
    };
    Ok(meta
        .videos
        .into_iter()
        .map(|v| {
            let ok = file_intact(&v.local_path);
            VideoAvailability {
                url: v.url,
                local_path: v.local_path,
                local_ok: ok,
                title: v.title,
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 扫描失效档案的跨库 .SakuAnchor.json 核查
// ---------------------------------------------------------------------------

pub fn reconcile_missing_games_meta(db: &Db, repository_id: i64) {
    let missing_games: Vec<(i64, String)> = db
        .with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, game_uuid FROM games
                 WHERE repository_id=?1 AND status='missing' AND game_uuid IS NOT NULL",
            )?;
            let rows = stmt
                .query_map(params![repository_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();

    if missing_games.is_empty() {
        return;
    }

    // 收集其他库可达根路径，用于搜索 .SakuAnchor.json
    let other_roots: Vec<(i64, String)> = db
        .with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT r.id, l.path_template
                 FROM repositories r
                 JOIN repository_locators l ON l.repository_id = r.id AND l.kind = r.active_locator
                 WHERE r.id != ?1 AND r.is_offline = 0",
            )?;
            let rows = stmt
                .query_map(params![repository_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();

    for (gid, guuid) in missing_games {
        let Ok(mdir) = game_meta_dir(repository_id, &guuid) else {
            continue;
        };
        if !mdir.exists() {
            continue;
        }
        // 检查 DB 或其他库 .SakuAnchor.json 是否仍有同 game_uuid
        let exists_in_other_db: bool = db
            .with(|conn| {
                let cnt: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM games WHERE game_uuid=?1 AND id!=?2 AND status='ok'",
                    params![guuid, gid],
                    |r| r.get(0),
                )?;
                Ok(cnt > 0)
            })
            .unwrap_or(false);

        if exists_in_other_db {
            continue;
        }

        let found_in_other_disk = other_roots
            .iter()
            .any(|(_, root)| anchor_uuid_exists_in_root(Path::new(root), &guuid));

        if !found_in_other_disk {
            let _ = fs::remove_dir_all(scanner::extend_path(&mdir));
        }
    }
}

fn anchor_uuid_exists_in_root(root: &Path, target_uuid: &str) -> bool {
    let Ok(entries) = fs::read_dir(scanner::extend_path(root)) else {
        return false;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let direct = p.join("SakuAlter").join(".SakuAnchor.json");
        if read_anchor_game_uuid(&direct).as_deref() == Some(target_uuid) {
            return true;
        }
        if let Ok(sub) = fs::read_dir(scanner::extend_path(&p)) {
            for se in sub.flatten() {
                let sp = se.path().join("SakuAlter").join(".SakuAnchor.json");
                if read_anchor_game_uuid(&sp).as_deref() == Some(target_uuid) {
                    return true;
                }
            }
        }
    }
    false
}

fn read_anchor_game_uuid(path: &Path) -> Option<String> {
    let text = fs::read_to_string(scanner::extend_path(path)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("game_uuid")?.as_str().map(|s| s.to_string())
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare_metadata_rules() {
        let old = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            workno: Some("4419990".into()),
            title: Some("旧标题".into()),
            maker_name: None,
            tags: vec!["RPG".into()],
            ..Default::default()
        };
        let new = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            workno: Some("4419990".into()), // 相同 -> SkipSame
            title: Some("新标题".into()),       // 不同 -> Conflict
            maker_name: Some("月夜鸦".into()),  // 空缺 -> AutoFill
            tags: vec!["RPG".into()],           // 相同 -> SkipSame
            ..Default::default()
        };
        let res: HashMap<String, FieldCompare> =
            compare_metadata(Some(&old), &new, true).into_iter().collect();
        assert_eq!(res.get("workno"), Some(&FieldCompare::SkipSame));
        assert_eq!(res.get("title"), Some(&FieldCompare::Conflict));
        assert_eq!(res.get("maker_name"), Some(&FieldCompare::AutoFill));
        assert_eq!(res.get("tags"), Some(&FieldCompare::SkipSame));
    }

    #[test]
    fn test_compare_videos_download_toggle() {
        let vid = |url: &str| MetadataVideoAsset {
            url: url.into(),
            local_path: None,
            title: None,
            thumb_url: None,
            thumb_local: None,
        };
        let old = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            videos: vec![vid("https://example.com/a/x.mp4")],
            ..Default::default()
        };
        let new = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            videos: vec![vid("https://example.com/a/x.mp4")],
            ..Default::default()
        };
        let cmp = |download_video: bool| {
            compare_metadata(Some(&old), &new, download_video)
                .into_iter()
                .collect::<HashMap<String, FieldCompare>>()
        };
        // 关闭下载开关：URL 一致即视为已就绪，不重复报 auto_filled +1
        assert_eq!(cmp(false).get("videos"), Some(&FieldCompare::SkipSame));
        // 打开开关但本地没有文件：必须 AutoFill 触发补下
        assert_eq!(cmp(true).get("videos"), Some(&FieldCompare::AutoFill));
    }

    #[test]
    fn test_metadata_video_asset_deserialize_without_thumb() {
        // 老数据（无 thumb_url / thumb_local）必须无缝反序列化，不触发 SQLite 迁移
        let legacy = r#"[{"url":"https://example.com/a/x.mp4","local_path":null,"title":"PV"}]"#;
        let vids: Vec<MetadataVideoAsset> = serde_json::from_str(legacy).unwrap();
        assert_eq!(vids.len(), 1);
        assert_eq!(vids[0].title.as_deref(), Some("PV"));
        assert!(vids[0].thumb_url.is_none());
        assert!(vids[0].thumb_local.is_none());

        // 回写后新记录带字段，再读依旧一致
        let round: Vec<MetadataVideoAsset> =
            serde_json::from_str(&serde_json::to_string(&vids).unwrap()).unwrap();
        assert_eq!(round, vids);
    }

    #[test]
    fn test_compare_videos_thumb_requires_local_copy() {
        let vid = |url: &str, thumb: Option<&str>, thumb_local: Option<&str>| MetadataVideoAsset {
            url: url.into(),
            local_path: None,
            title: None,
            thumb_url: thumb.map(str::to_string),
            thumb_local: thumb_local.map(str::to_string),
        };
        let mk = |videos: Vec<MetadataVideoAsset>| GameMetadata {
            game_id: 1,
            source: "steam".into(),
            videos,
            ..Default::default()
        };
        let url = "https://example.com/a/x.mp4";
        let thumb = "https://example.com/a/x_thumb.jpg";
        let cmp = |old: &GameMetadata, new: &GameMetadata, download_video: bool| {
            compare_metadata(Some(old), new, download_video)
                .into_iter()
                .collect::<HashMap<String, FieldCompare>>()
        };

        // 新数据提供了封面但本地没有 → 关闭「下载视频」也要 AutoFill 补下
        let old = mk(vec![vid(url, Some(thumb), None)]);
        let new = mk(vec![vid(url, Some(thumb), None)]);
        assert_eq!(
            cmp(&old, &new, false).get("videos"),
            Some(&FieldCompare::AutoFill)
        );

        // 双方都没有封面 → URL 一致即 SkipSame
        let old = mk(vec![vid(url, None, None)]);
        let new = mk(vec![vid(url, None, None)]);
        assert_eq!(
            cmp(&old, &new, false).get("videos"),
            Some(&FieldCompare::SkipSame)
        );

        // 封面本地文件完好 → SkipSame
        let dir = std::env::temp_dir().join(format!("sakugame_meta_thumb_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local_thumb = dir.join("pv_0_thumb.jpg");
        std::fs::write(&local_thumb, b"thumb-bytes").unwrap();
        let old = mk(vec![vid(url, Some(thumb), Some(&local_thumb.to_string_lossy()))]);
        let new = mk(vec![vid(url, Some(thumb), None)]);
        assert_eq!(
            cmp(&old, &new, false).get("videos"),
            Some(&FieldCompare::SkipSame)
        );

        // 封面 URL 变了 → 需要更新
        let new = mk(vec![vid(url, Some("https://example.com/a/x_thumb2.jpg"), None)]);
        assert_eq!(
            cmp(&old, &new, false).get("videos"),
            Some(&FieldCompare::AutoFill)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_field_from_new_videos_keeps_old_local_path() {
        let dir = std::env::temp_dir().join(format!("sakugame_meta_vkeep_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let meta_dir = dir.join("meta");
        let staging = dir.join("staging");
        std::fs::create_dir_all(meta_dir.join("videos")).unwrap();
        std::fs::create_dir_all(staging.join("videos")).unwrap();

        // 旧的本地视频（此前开着「下载视频」下过）
        let old_video = meta_dir.join("videos").join("pv_0.mp4");
        std::fs::write(&old_video, b"old-video").unwrap();
        // 本次只补下封面
        let new_thumb = staging.join("videos").join("pv_0_thumb.jpg");
        std::fs::write(&new_thumb, b"new-thumb").unwrap();

        let mut target = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            videos: vec![MetadataVideoAsset {
                url: "https://example.com/a/x.mp4".into(),
                local_path: Some(old_video.to_string_lossy().to_string()),
                title: None,
                thumb_url: None,
                thumb_local: None,
            }],
            ..Default::default()
        };
        let new_meta = GameMetadata {
            game_id: 1,
            source: "steam".into(),
            videos: vec![MetadataVideoAsset {
                url: "https://example.com/a/x.mp4".into(),
                local_path: None, // 关闭开关后新数据没有本地视频
                title: Some("PV".into()),
                thumb_url: Some("https://example.com/a/x_thumb.jpg".into()),
                thumb_local: Some(new_thumb.to_string_lossy().to_string()),
            }],
            ..Default::default()
        };

        apply_field_from_new(&mut target, &new_meta, "videos", &meta_dir).unwrap();

        assert_eq!(target.videos.len(), 1);
        let v = &target.videos[0];
        // 关键：旧本地视频路径不能被 None 覆盖
        let kept = v.local_path.clone().expect("old local_path kept");
        assert_eq!(kept, old_video.to_string_lossy());
        assert!(Path::new(&kept).exists());
        // 封面落盘到 meta_dir/videos/pv_0_thumb.jpg
        let thumb = v.thumb_local.clone().expect("thumb moved");
        assert_eq!(
            Path::new(&thumb),
            meta_dir.join("videos").join("pv_0_thumb.jpg")
        );
        assert!(Path::new(&thumb).exists());
        assert!(!new_thumb.exists(), "staging 文件应被移走");
        assert_eq!(v.title.as_deref(), Some("PV"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_db(tag: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_meta_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        (Db::open(&path).expect("open db"), dir)
    }

    fn seed_game(db: &Db) -> i64 {
        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(name, relative_root, created_at) VALUES('r', 'Game', 'now')",
                [],
            )?;
            let repo_id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO games(repository_id, relative_path, layout, display_name, game_code,
                    size_bytes, status, created_at, updated_at)
                 VALUES(?1, 'G00000001', 'standard', '扫描名', 'G00000001', 0, 'ok', 'now', 'now')",
                params![repo_id],
            )?;
            Ok(c.last_insert_rowid())
        })
        .unwrap()
    }

    /// v0.4.0：作品类型 / 年龄分级不在有限集内时直接拒绝（防前端绕过与旧值回传）
    #[test]
    fn test_apply_manual_patch_rejects_values_outside_catalog() {
        let (db, dir) = temp_db("patch_validate");
        let game_id = seed_game(&db);

        let bad_work_type = GameMetadataPatch {
            title: Some("X".into()),
            work_type: Some("冒险 ADV".into()), // 旧自由手敲值，不在 25 项内
            ..Default::default()
        };
        let err = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let result = apply_manual_patch(&tx, game_id, &bad_work_type);
                tx.commit()?;
                Ok(result)
            })
            .unwrap()
            .expect_err("非法作品类型应被拒绝");
        assert!(matches!(err, AppError::InvalidInput(_)), "应返回 InvalidInput: {err:?}");

        let bad_age = GameMetadataPatch {
            title: Some("X".into()),
            age_category: Some("未分级".into()), // 不在 全年龄/R15/R18 内
            ..Default::default()
        };
        let err = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let result = apply_manual_patch(&tx, game_id, &bad_age);
                tx.commit()?;
                Ok(result)
            })
            .unwrap()
            .expect_err("非法年龄分级应被拒绝");
        assert!(matches!(err, AppError::InvalidInput(_)), "应返回 InvalidInput: {err:?}");

        // 合法值可通过
        let ok = GameMetadataPatch {
            title: Some("X".into()),
            work_type: Some("角色扮演".into()),
            age_category: Some("R18".into()),
            ..Default::default()
        };
        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let m = apply_manual_patch(&tx, game_id, &ok)?;
                tx.commit()?;
                Ok(m)
            })
            .unwrap();
        assert_eq!(meta.work_type.as_deref(), Some("角色扮演"));
        assert_eq!(meta.age_category.as_deref(), Some("R18"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.4.0：标签白名单过滤 + `raw_tags` 只读保留
    #[test]
    fn test_apply_manual_patch_filters_tags_and_keeps_raw_tags() {
        let (db, dir) = temp_db("patch_tags_guard");
        let game_id = seed_game(&db);

        db.with(|c| {
            save_game_metadata(
                c,
                &GameMetadata {
                    game_id,
                    source: "steam".into(),
                    title: Some("T".into()),
                    tags: vec!["011".into()],
                    raw_tags: vec!["回合制战斗".into(), "类 Rogue".into()],
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .unwrap();

        let patch = GameMetadataPatch {
            title: Some("T".into()),
            // 合法 id / 非法 id / 合规别名 / 脏标签混在一起
            tags: vec!["011".into(), "999".into(), "科幻".into(), "脏标签".into()],
            ..Default::default()
        };
        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let m = apply_manual_patch(&tx, game_id, &patch)?;
                tx.commit()?;
                Ok(m)
            })
            .unwrap();
        assert_eq!(meta.tags, vec!["011", "010"], "非法 id / 别名应归一化或丢弃");
        assert_eq!(
            meta.raw_tags,
            vec!["回合制战斗".to_string(), "类 Rogue".to_string()],
            "raw_tags 只读，编辑保存时保留库中值"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.4.0 §2.1.1-3：不可见存量（extra 女性向）改标题 / 清空后仍无损保留
    #[test]
    fn test_apply_manual_patch_preserves_hidden_extra_tags() {
        let (db, dir) = temp_db("patch_hidden_extra");
        let game_id = seed_game(&db);

        db.with(|c| {
            save_game_metadata(
                c,
                &GameMetadata {
                    game_id,
                    source: "steam".into(),
                    title: Some("T".into()),
                    tags: vec!["011".into(), "053".into(), "651".into()],
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .unwrap();

        // 前端只提交可见 ID；这里模拟「清空可见标签后保存」
        let patch = GameMetadataPatch {
            title: Some("T2".into()),
            tags: vec![],
            ..Default::default()
        };
        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let m = apply_manual_patch(&tx, game_id, &patch)?;
                tx.commit()?;
                Ok(m)
            })
            .unwrap();
        assert_eq!(
            meta.tags,
            vec!["053".to_string(), "651".to_string()],
            "隐藏存量 ID 应原样保留"
        );
        assert_eq!(meta.title.as_deref(), Some("T2"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.4.0：extra 词条不可作为新可见标签提交
    #[test]
    fn test_apply_manual_patch_rejects_new_extra_tag() {
        let (db, dir) = temp_db("patch_reject_extra");
        let game_id = seed_game(&db);

        let patch = GameMetadataPatch {
            title: Some("T".into()),
            tags: vec!["011".into(), "053".into(), "健全".into()],
            ..Default::default()
        };
        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let m = apply_manual_patch(&tx, game_id, &patch)?;
                tx.commit()?;
                Ok(m)
            })
            .unwrap();
        assert_eq!(meta.tags, vec!["011"], "extra 词条不应作为新标签落库");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.4.0：Steam `st_<tagid>` 词条可正常保存与归一化
    #[test]
    fn test_apply_manual_patch_accepts_steam_st_tag() {
        let (db, dir) = temp_db("patch_st_tag");
        let game_id = seed_game(&db);

        let patch = GameMetadataPatch {
            title: Some("T".into()),
            tags: vec!["st_1628".into(), "类银河战士恶魔城".into()],
            ..Default::default()
        };
        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let m = apply_manual_patch(&tx, game_id, &patch)?;
                tx.commit()?;
                Ok(m)
            })
            .unwrap();
        assert_eq!(meta.tags, vec!["st_1628"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_manual_patch_creates_and_syncs() {
        let (db, dir) = temp_db("patch_create");
        let game_id = seed_game(&db);

        let patch = GameMetadataPatch {
            title: Some("  手动标题  ".into()),
            workno: Some("ABC00000002".into()),
            work_type: Some("冒险".into()),
            age_category: Some("全年龄".into()),
            tags: vec!["011".into(), "运动/体育".into(), "体育".into(), "".into()],
            details: vec![MetadataDetailSection {
                heading: Some("■あらすじ".into()),
                body: "正文".into(),
                images: vec![MetadataImageAsset {
                    url: String::new(),
                    local_path: Some("C:/meta/x.png".into()),
                }],
                markdown: false,
            }],
            changelog: vec![MetadataChangelogItem {
                version: Some("Ver1.1".into()),
                date: Some("2026-01-31".into()),
                body: "追加".into(),
                markdown: false,
                images: Vec::new(),
            }],
            ..Default::default()
        };

        let meta = db
            .with(|c| {
                let tx = c.unchecked_transaction()?;
                let meta = apply_manual_patch(&tx, game_id, &patch)?;
                tx.commit()?;
                Ok(meta)
            })
            .unwrap();

        assert_eq!(meta.source, "manual");
        assert_eq!(meta.title.as_deref(), Some("手动标题"));
        assert_eq!(meta.workno.as_deref(), Some("ABC00000002"));
        // v0.4.0：标签统一归一化为词表 genre_id（旧中文名 / 别名可转换，重复与空值去掉）
        assert_eq!(meta.tags, vec!["011".to_string()]);
        assert!(meta.raw_tags.is_empty(), "手动补丁不带原始标签");
        assert_eq!(meta.details.len(), 1);
        assert_eq!(meta.details[0].images.len(), 1);

        // games 表同步：标题 / 编号
        let (name, code): (String, Option<String>) = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT display_name, game_code FROM games WHERE id=?1",
                    params![game_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(name, "手动标题");
        assert_eq!(code.as_deref(), Some("ABC00000002"));

        // 再次读取与写入内容一致
        let loaded = db
            .with(|c| load_game_metadata(c, game_id))
            .unwrap()
            .expect("metadata persisted");
        assert_eq!(loaded.details[0].body, "正文");
        assert_eq!(loaded.changelog.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_manual_patch_clears_code_and_rejects_empty_title() {
        let (db, dir) = temp_db("patch_clear");
        let game_id = seed_game(&db);

        let patch = GameMetadataPatch {
            title: Some("新名".into()),
            workno: None,
            ..Default::default()
        };
        db.with_mut(|c| {
            let tx = c.transaction()?;
            apply_manual_patch(&tx, game_id, &patch)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();

        // 清空编号会写到 NULL（不走 COALESCE 保留旧值）
        let code: Option<String> = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT game_code FROM games WHERE id=?1",
                    params![game_id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(code.is_none());

        let bad = GameMetadataPatch {
            title: Some("   ".into()),
            ..Default::default()
        };
        let err = db
            .with(|c| apply_manual_patch(c, game_id, &bad))
            .unwrap_err();
        assert!(matches!(err, AppError::InvalidInput(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_manual_patch_cover_and_samples() {
        let (db, dir) = temp_db("patch_media");
        let game_id = seed_game(&db);

        let patch = GameMetadataPatch {
            title: Some("封面测试".into()),
            cover_local: Some("C:/meta/cover.png".into()),
            cover_url: None,
            samples: vec![
                MetadataImageAsset {
                    url: String::new(),
                    local_path: Some("C:/meta/samples/imp_1.png".into()),
                },
                MetadataImageAsset {
                    url: "https://example.com/x.jpg".into(),
                    local_path: None,
                },
            ],
            ..Default::default()
        };
        db.with(|c| apply_manual_patch(c, game_id, &patch)).unwrap();

        let (cover_path, ): (Option<String>,) = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT cover_path FROM games WHERE id=?1",
                    params![game_id],
                    |r| Ok((r.get(0)?,)),
                )?)
            })
            .unwrap();
        assert_eq!(cover_path.as_deref(), Some("C:/meta/cover.png"));

        let loaded = db
            .with(|c| load_game_metadata(c, game_id))
            .unwrap()
            .expect("metadata persisted");
        assert_eq!(loaded.cover_local.as_deref(), Some("C:/meta/cover.png"));
        assert_eq!(loaded.samples.len(), 2);
        assert_eq!(loaded.samples[1].url, "https://example.com/x.jpg");

        // 移除封面：cover_local 置空后 games.cover_path 也应为 NULL
        let cleared = GameMetadataPatch {
            title: Some("封面测试".into()),
            cover_local: None,
            cover_url: None,
            samples: vec![],
            ..Default::default()
        };
        db.with(|c| apply_manual_patch(c, game_id, &cleared))
            .unwrap();
        let (cover_path, ): (Option<String>,) = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT cover_path FROM games WHERE id=?1",
                    params![game_id],
                    |r| Ok((r.get(0)?,)),
                )?)
            })
            .unwrap();
        assert!(cover_path.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // v0.4.0：Steam 数据源解析（内联夹具，取自 _local/Steam4419990 真实页面裁剪）
    // -----------------------------------------------------------------------

    /// 商店页：`InitAppTagModal( <appid>, [...] )`（括号后带空格、name 为 unicode 转义）
    /// + 中文好评率 tooltip
    const STEAM_STORE_HTML: &str = r#"
<script type="text/javascript">
$J( function() {
    InitAppTagModal( 4419990,
        [{"tagid":21,"name":"\u5192\u9669","count":62,"browseable":true},
         {"tagid":122,"name":"\u89d2\u8272\u626e\u6f14","count":56,"browseable":true},
         {"tagid":4434,"name":"\u65e5\u7cfb\u89d2\u8272\u626e\u6f14","count":36,"browseable":true},
         {"tagid":4325,"name":"\u56de\u5408\u5236\u6218\u6597","count":31,"browseable":true},
         {"tagid":12095,"name":"\u8272\u60c5\u5185\u5bb9","count":13,"browseable":true},
         {"tagid":9130,"name":"\u52a8\u6f2b\u8272\u60c5","count":11,"browseable":true},
         {"tagid":6650,"name":"\u88f8\u9732","count":5,"browseable":true}], 4419990);
});
</script>
<span data-tooltip-html="此游戏的 16 篇用户评测中有 75% 为好评。"></span>
"#;

    const STEAM_APPDETAILS_JSON: &str = r#"{
      "name": "勇者伊尔米娜英雄传0",
      "developers": ["TestDev"],
      "publishers": ["TestPub"],
      "release_date": {"date": "2025 年 8 月 21 日"},
      "genres": [{"id": "3", "description": "角色扮演"}],
      "content_descriptors": {"ids": [], "notes": null},
      "header_image": "https://cdn.steamstatic.com/steam/apps/4419990/header.jpg",
      "screenshots": [{"path_full": "https://cdn/s1.jpg"}, {"path_full": "https://cdn/s2.jpg"}],
      "movies": [{"name": "PV", "thumbnail": "https://cdn/t.jpg", "hls_h264": "https://cdn/hls.m3u8"}],
      "detailed_description": "<h2>故事</h2><p>正文内容</p><img src=\"https://cdn/d1.jpg\"><img src=\"data:image/png;base64,xxx\">"
    }"#;

    #[test]
    fn test_is_steam_appid() {
        assert_eq!(is_steam_appid("4419990").as_deref(), Some("4419990"));
        assert_eq!(is_steam_appid(" 1950450 ").as_deref(), Some("1950450"));
        assert_eq!(
            is_steam_appid("https://store.steampowered.com/app/1950450/").as_deref(),
            Some("1950450")
        );
        assert_eq!(is_steam_appid("Loop Queen"), None);
        assert_eq!(is_steam_appid("ABC12345"), None);
        assert_eq!(is_steam_appid("123"), None, "3 位数字不算 AppID");
        assert_eq!(is_steam_appid(""), None);
    }

    #[test]
    fn test_parse_steam_store_html() {
        let page = parse_steam_store_html(STEAM_STORE_HTML);
        assert_eq!(page.tags.len(), 7);
        assert_eq!(page.tags[0], (21, "冒险".to_string()));
        assert_eq!(page.tags[5].0, 9130);
        assert_eq!(page.rating, Some(3.75), "75% 好评率 → 3.75 分");
    }

    #[test]
    fn test_steam_rating_both_locales() {
        let zh = r#"<span data-tooltip-html="此游戏的 16 篇用户评测中有 75% 为好评。"></span>"#;
        assert_eq!(parse_steam_store_html(zh).rating, Some(3.75));
        let en = r#"<span data-tooltip-html="84% of the 625 user reviews for this game are positive."></span>"#;
        assert_eq!(parse_steam_store_html(en).rating, Some(4.2));
        // 前置多个无关 data-tooltip-html 且同时有最近评测与全部评测时取全部评测
        let multi = r#"
            <span data-tooltip-html="加入愿望单"></span>
            <span data-tooltip-html="支持控制器"></span>
            <span data-tooltip-html="此游戏的 10 篇最近评测中有 60% 为好评。"></span>
            <span data-tooltip-html="此游戏的 100 篇用户评测中有 84% 为好评。"></span>
        "#;
        assert_eq!(parse_steam_store_html(multi).rating, Some(4.2));
        // 无 tooltip / 无百分号 → 无评分
        assert_eq!(parse_steam_store_html("<div>无评测</div>").rating, None);
    }

    #[test]
    fn test_parse_steam_appreviews_rating() {
        let ok_json = serde_json::json!({
            "success": 1,
            "query_summary": {
                "total_positive": 83,
                "total_reviews": 100
            }
        });
        assert_eq!(parse_steam_appreviews_rating(&ok_json), Some(4.15));

        let round_json = serde_json::json!({
            "success": 1,
            "query_summary": {
                "total_positive": 2,
                "total_reviews": 3
            }
        });
        assert_eq!(parse_steam_appreviews_rating(&round_json), Some(3.33));

        let zero_json = serde_json::json!({
            "success": 1,
            "query_summary": {
                "total_positive": 0,
                "total_reviews": 0
            }
        });
        assert_eq!(parse_steam_appreviews_rating(&zero_json), None);

        let fail_json = serde_json::json!({
            "success": 2,
            "query_summary": {
                "total_positive": 10,
                "total_reviews": 10
            }
        });
        assert_eq!(parse_steam_appreviews_rating(&fail_json), None);
    }

    #[test]
    fn test_parse_steam_detailed_description() {
        // 1. 有标题分节 + data: 内联图丢弃
        let sections = parse_steam_detailed_description(
            "<h2>故事</h2><p>正文内容</p><img src=\"https://cdn/a.jpg\"><img src=\"data:image/png;base64,x\">",
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].heading.as_deref(), Some("故事"));
        assert!(sections[0].body.contains("正文内容"));
        assert_eq!(sections[0].images.len(), 1, "data: 内联图应被丢弃");
        assert_eq!(sections[0].images[0].url, "https://cdn/a.jpg");
        assert!(parse_steam_detailed_description("   ").is_empty());

        // 2. 多标题分节 + 图文交错 + 列表 + video poster
        let rich = r#"
            <h2 class="bb_tag">故事背景</h2>
            <p>第一段文字</p>
            <img src="https://cdn/1.jpg">
            <p>第二段文字</p>
            <video class="bb_img" poster="https://cdn/v.jpg"></video>
            <h2 class="bb_tag">游戏特色</h2>
            <ul class="bb_ul">
                <li>特色一</li>
                <li>特色二</li>
            </ul>
        "#;
        let rich_secs = parse_steam_detailed_description(rich);
        assert_eq!(rich_secs.len(), 3);
        assert_eq!(rich_secs[0].heading.as_deref(), Some("故事背景"));
        assert_eq!(rich_secs[0].body, "第一段文字");
        assert_eq!(rich_secs[0].images.len(), 1);
        assert_eq!(rich_secs[0].images[0].url, "https://cdn/1.jpg");

        assert_eq!(rich_secs[1].heading, None);
        assert_eq!(rich_secs[1].body, "第二段文字");
        assert_eq!(rich_secs[1].images.len(), 1);
        assert_eq!(rich_secs[1].images[0].url, "https://cdn/v.jpg");

        assert_eq!(rich_secs[2].heading.as_deref(), Some("游戏特色"));
        assert_eq!(rich_secs[2].body, "• 特色一\n• 特色二");

        // 3. 无标题纯文本首段兜底「作品介绍」
        let plain = parse_steam_detailed_description("<p>段一</p><p>段二</p>");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].heading.as_deref(), Some("作品介绍"));
        assert_eq!(plain[0].body, "段一\n\n段二");
    }

    /// 验收锚点：4419990（勇者伊尔米娜英雄传0）→ R18 + 角色扮演，标签守住有限集、HLS 只记 URL
    #[test]
    fn test_build_steam_metadata_full_chain() {
        let store = parse_steam_store_html(STEAM_STORE_HTML);
        let data: Value = serde_json::from_str(STEAM_APPDETAILS_JSON).unwrap();
        let meta = build_steam_metadata(1, "4419990", &data, &store);

        assert_eq!(meta.source, "steam");
        assert_eq!(meta.workno.as_deref(), Some("4419990"));
        assert_eq!(meta.title.as_deref(), Some("勇者伊尔米娜英雄传0"));
        assert_eq!(meta.maker_name.as_deref(), Some("TestDev"));
        assert_eq!(meta.release_date.as_deref(), Some("2025 年 8 月 21 日"));
        assert_eq!(meta.age_category.as_deref(), Some("R18"), "成人标签（id 12095/9130）→ R18");
        assert_eq!(meta.work_type.as_deref(), Some("角色扮演"), "genres[0].id=3 → 角色扮演");
        assert_eq!(meta.rating, Some(3.75));

        // v0.4.0：Steam 通用玩法词 → `st_<tagid>` 标准词表；成人词按 targets:null 直接丢弃（P2 口径）
        let mut tags = meta.tags.clone();
        tags.sort();
        assert_eq!(
            tags,
            vec![
                "st_122".to_string(),
                "st_21".to_string(),
                "st_4325".to_string(),
                "st_4434".to_string()
            ],
            "Steam 玩法词应统一进 st_ 标准词表"
        );
        assert!(meta.raw_tags.is_empty(), "成人词按 P2 口径直接丢弃，不进 raw_tags");

        // HLS 视频：只记 URL + 封面，local_path 必须为空（不下载）
        assert_eq!(meta.videos.len(), 1);
        assert_eq!(meta.videos[0].url, "https://cdn/hls.m3u8");
        assert!(meta.videos[0].local_path.is_none());
        assert_eq!(meta.videos[0].thumb_url.as_deref(), Some("https://cdn/t.jpg"));
        assert_eq!(meta.videos[0].title.as_deref(), Some("PV"));

        // 截图 → samples；header_image → 主封面
        assert_eq!(meta.samples.len(), 2);
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://cdn.steamstatic.com/steam/apps/4419990/header.jpg")
        );

        // 长简介：正文 + 内嵌图（data: 图已丢）
        assert_eq!(meta.details.len(), 1);
        assert!(meta.details[0].body.contains("正文内容"));
        assert_eq!(meta.details[0].images.len(), 1);
    }

    /// 内容分级描述符 + 标签双通道判定（规格 L3.3 边界）
    #[test]
    fn test_steam_age_from_content_descriptors() {
        let mk = |cd: &str, tags: &str| -> GameMetadata {
            let data: Value = serde_json::from_str(&format!(
                r#"{{"name":"X","content_descriptors":{{"ids":{cd}}},"genres":[{{"id":"3"}}]}}"#
            ))
            .unwrap();
            let store = SteamStorePage {
                tags: tags
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        let mut it = s.splitn(2, ':');
                        let id: i64 = it.next().unwrap().parse().unwrap();
                        (id, it.next().unwrap_or("").to_string())
                    })
                    .collect(),
                rating: None,
            };
            build_steam_metadata(1, "42", &data, &store)
        };
        assert_eq!(mk("[3]", "").age_category.as_deref(), Some("R18"));
        assert_eq!(mk("[4]", "").age_category.as_deref(), Some("R18"));
        assert_eq!(mk("[]", "12095:tag").age_category.as_deref(), Some("R18"));
        assert_eq!(mk("[1]", "").age_category.as_deref(), Some("R15"));
        assert_eq!(mk("[]", "6650:tag").age_category.as_deref(), Some("R15"));
        assert_eq!(mk("[]", "").age_category.as_deref(), Some("全年龄"));
    }

    // -----------------------------------------------------------------------
    // v0.4.0：标识层自动识别 / 跨源覆盖
    // -----------------------------------------------------------------------

    #[test]
    fn test_clean_folder_name() {
        assert_eq!(
            clean_folder_name("[汉化] 勇者伊尔米娜英雄传0 v1.0 [2G]"),
            "勇者伊尔米娜英雄传0"
        );
        assert_eq!(clean_folder_name("（同人）示例作品 v2.0.1"), "示例作品");
        assert_eq!(clean_folder_name("【ABC12345】月夜鴉"), "月夜鴉");
        assert_eq!(clean_folder_name("Loop Queen"), "Loop Queen");
    }

    #[test]
    fn test_main_source_mapping() {
        assert_eq!(main_source("steam"), "steam");
        assert_eq!(main_source("manual"), "manual");
        // 未知来源（历史档案旧数据源标识 / 插件 id 未注册时）原样返回
        assert_eq!(main_source("unknown_source"), "unknown_source");
    }

    #[test]
    fn test_collect_local_paths() {
        let meta = GameMetadata {
            cover_local: Some("c/cover.jpg".into()),
            thumb_local: Some("c/thumb.jpg".into()),
            samples: vec![MetadataImageAsset {
                url: "u".into(),
                local_path: Some("c/smp.jpg".into()),
            }],
            details: vec![MetadataDetailSection {
                heading: None,
                body: "b".into(),
                images: vec![MetadataImageAsset {
                    url: "u".into(),
                    local_path: Some("c/det.jpg".into()),
                }],
                markdown: false,
            }],
            videos: vec![MetadataVideoAsset {
                url: "v".into(),
                local_path: Some("c/pv.mp4".into()),
                title: None,
                thumb_url: None,
                thumb_local: Some("c/pv_thumb.jpg".into()),
            }],
            ..Default::default()
        };
        assert_eq!(collect_local_paths(&meta).len(), 6);
    }

    #[test]
    fn test_detect_game_search_hint_rules() {
        let (db, dir) = temp_db("hint");
        let game_id = seed_game(&db);
        let set_rel = |rel: &str| {
            db.with(|c| {
                c.execute(
                    "UPDATE games SET relative_path=?1 WHERE id=?2",
                    params![rel, game_id],
                )?;
                Ok(())
            })
            .unwrap()
        };

        // ST 编号 → Steam
        set_rel("ST4419990");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source.as_deref(), Some("steam"));
        assert_eq!(hint.query, "4419990");
        assert!(hint.auto_search);

        // 无编号 → 清洗目录名
        set_rel("[汉化] 勇者伊尔米娜英雄传0 v1.0 [2G]");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source, None);
        assert_eq!(hint.query, "勇者伊尔米娜英雄传0");
        assert!(!hint.auto_search);

        // steam_appid.txt 优先于目录名编号
        let game_dir = dir.join("4419990");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(game_dir.join("steam_appid.txt"), "1950450\n").unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE repositories SET relative_root=?1 WHERE id=1",
                params![dir.to_string_lossy().to_string()],
            )?;
            Ok(())
        })
        .unwrap();
        set_rel("4419990");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source.as_deref(), Some("steam"));
        assert_eq!(hint.query, "1950450", "steam_appid.txt 应优先");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cleanup_unused_media_in_dir_preserves_kept_and_removes_unused() {
        let meta_dir =
            std::env::temp_dir().join(format!("sakugame_meta_cleanup_{}", uuid::Uuid::new_v4()));
        let samples_dir = meta_dir.join(SAMPLE_IMAGE_DIR);
        let details_dir = meta_dir.join(DETAIL_IMAGE_DIR);
        let videos_dir = meta_dir.join("videos");
        std::fs::create_dir_all(&samples_dir).unwrap();
        std::fs::create_dir_all(&details_dir).unwrap();
        std::fs::create_dir_all(&videos_dir).unwrap();

        let cover_kept = meta_dir.join("cover.jpg");
        let cover_old = meta_dir.join("cover.png");
        let thumb_kept = meta_dir.join("thumb.jpg");
        let sample_kept = samples_dir.join("s00.jpg");
        let sample_old = samples_dir.join("old.jpg");
        let detail_kept = details_dir.join("d00.png");
        let detail_old = details_dir.join("stale.png");
        let video_kept = videos_dir.join("pv_0.mp4");
        let video_old = videos_dir.join("old.mp4");

        for p in [
            &cover_kept,
            &cover_old,
            &thumb_kept,
            &sample_kept,
            &sample_old,
            &detail_kept,
            &detail_old,
            &video_kept,
            &video_old,
        ] {
            std::fs::write(p, b"data").unwrap();
        }

        // keep 中使用普通不带 `\\?\` 前缀的路径，验证在 Windows 下也能正确匹配 `read_dir(extend_path(...))`
        let keep: HashSet<String> = [
            cover_kept.to_string_lossy().to_string(),
            thumb_kept.to_string_lossy().to_string(),
            sample_kept.to_string_lossy().to_string(),
            detail_kept.to_string_lossy().to_string(),
            video_kept.to_string_lossy().to_string(),
        ]
        .into_iter()
        .collect();

        let removed = cleanup_unused_media_in_dir(&meta_dir, &keep);
        assert_eq!(removed, 4);

        assert!(cover_kept.exists());
        assert!(thumb_kept.exists());
        assert!(sample_kept.exists());
        assert!(detail_kept.exists());
        assert!(video_kept.exists());

        assert!(!cover_old.exists());
        assert!(!sample_old.exists());
        assert!(!detail_old.exists());
        assert!(!video_old.exists());

        #[cfg(windows)]
        {
            assert_eq!(
                normalize_media_path_key(r"\\?\G:\SakuMeta\1\uuid\cover.jpg"),
                normalize_media_path_key(r"g:/SakuMeta/1/uuid/COVER.JPG")
            );
            assert_eq!(
                normalize_media_path_key(r"\\?\UNC\server\share\SakuMeta\1\uuid\cover.jpg"),
                normalize_media_path_key(r"\\server\share\SakuMeta\1\uuid\cover.jpg")
            );
        }

        let _ = std::fs::remove_dir_all(&meta_dir);
    }

    // ---- v0.6.0 v3：冲突确认 / 取消后 source 必须是在线源 ----

    /// 冲突弹窗「全选保留旧值」落库后 `source` 仍应为本次在线源（不回落 manual）
    #[test]
    fn test_resolve_conflict_all_old_keeps_online_source() {
        let (db, dir) = temp_db("conflict_old_source");
        let game_id = seed_game(&db);
        let repo_id: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT repository_id FROM games WHERE id=?1",
                    params![game_id],
                    |r| r.get(0),
                )?)
            })
            .expect("read repo id");

        db.with(|c| {
            save_game_metadata(
                c,
                &GameMetadata {
                    game_id,
                    source: "manual".into(),
                    title: Some("旧标题".into()),
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .expect("save manual");

        // fetch_metadata 构建合并基线时的行为：source 已切到本次在线源
        let mut merged = db
            .with(|c| load_game_metadata(c, game_id))
            .expect("load old")
            .expect("old meta exists");
        merged.source = "steam".into();
        merged.updated_at = Db::now();

        let game_uuid = format!("test-conflict-old-{}", std::process::id());
        let session = PendingMetaSession {
            game_id,
            repository_id: repo_id,
            game_uuid: game_uuid.clone(),
            staging_dir: dir.join("staging_conflict_old"),
            merged_auto: merged,
            candidate_new: GameMetadata {
                game_id,
                source: "steam".into(),
                title: Some("新标题".into()),
                updated_at: Db::now(),
                ..Default::default()
            },
            conflict_keys: vec!["title".into()],
        };
        resolve_conflict(
            &db,
            session,
            &[MetadataConflictChoice {
                key: "title".into(),
                choice: "old".into(),
            }],
        )
        .expect("resolve conflict with all old");

        let saved = db
            .with(|c| load_game_metadata(c, game_id))
            .expect("load saved")
            .expect("saved meta exists");
        assert_eq!(saved.source, "steam", "全选保留旧值后 source 应仍是在线源");
        assert_eq!(saved.title.as_deref(), Some("旧标题"));

        let _ = std::fs::remove_dir_all(game_meta_dir(repo_id, &game_uuid).expect("meta dir"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冲突弹窗点「取消」（已补全的空缺字段落库）同样把 `source` 写成在线源
    #[test]
    fn test_cancel_conflict_keeps_online_source() {
        let (db, dir) = temp_db("conflict_cancel_source");
        let game_id = seed_game(&db);
        let repo_id: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT repository_id FROM games WHERE id=?1",
                    params![game_id],
                    |r| r.get(0),
                )?)
            })
            .expect("read repo id");

        db.with(|c| {
            save_game_metadata(
                c,
                &GameMetadata {
                    game_id,
                    source: "manual".into(),
                    title: Some("旧标题".into()),
                    updated_at: Db::now(),
                    ..Default::default()
                },
            )
        })
        .expect("save manual");

        let mut merged = db
            .with(|c| load_game_metadata(c, game_id))
            .expect("load old")
            .expect("old meta exists");
        merged.source = "steam".into();
        merged.updated_at = Db::now();

        let game_uuid = format!("test-conflict-cancel-{}", std::process::id());
        let session = PendingMetaSession {
            game_id,
            repository_id: repo_id,
            game_uuid: game_uuid.clone(),
            staging_dir: dir.join("staging_conflict_cancel"),
            merged_auto: merged,
            candidate_new: GameMetadata {
                game_id,
                source: "steam".into(),
                title: Some("新标题".into()),
                updated_at: Db::now(),
                ..Default::default()
            },
            conflict_keys: vec!["title".into()],
        };
        cancel_conflict(&db, session).expect("cancel conflict");

        let saved = db
            .with(|c| load_game_metadata(c, game_id))
            .expect("load saved")
            .expect("saved meta exists");
        assert_eq!(saved.source, "steam", "取消落库后 source 也应是在线源");

        let _ = std::fs::remove_dir_all(game_meta_dir(repo_id, &game_uuid).expect("meta dir"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- v0.8.0：SakuMeta 仓库层迁移与路径前缀重写 ----

    #[test]
    fn migrate_game_meta_repo_moves_both_subtrees() {
        let base = std::env::temp_dir().join(format!("sakugame_meta_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("SakuMeta");
        let src_meta = root.join("1").join("g-uuid");
        std::fs::create_dir_all(src_meta.join("samples")).unwrap();
        std::fs::write(src_meta.join("cover.jpg"), b"cover").unwrap();
        std::fs::write(src_meta.join("samples").join("s1.jpg"), b"sample").unwrap();
        let src_notes = root
            .join("1")
            .join("user_notes")
            .join("g-uuid")
            .join("images");
        std::fs::create_dir_all(&src_notes).unwrap();
        std::fs::write(src_notes.join("n1.png"), b"note").unwrap();

        let map = migrate_game_meta_repo_in(&root, 1, 2, "g-uuid").unwrap();
        assert_eq!(map.len(), 3, "在线元数据 2 个文件 + 随笔配图 1 个文件都应记入映射");
        assert!(!root.join("1").join("g-uuid").exists());
        assert!(!root.join("1").join("user_notes").join("g-uuid").exists());
        assert_eq!(
            std::fs::read(root.join("2").join("g-uuid").join("cover.jpg")).unwrap(),
            b"cover"
        );
        assert_eq!(
            std::fs::read(
                root.join("2")
                    .join("g-uuid")
                    .join("samples")
                    .join("s1.jpg")
            )
            .unwrap(),
            b"sample"
        );
        assert_eq!(
            std::fs::read(
                root.join("2")
                    .join("g-uuid")
                    .join("user_notes")
                    .join("images")
                    .join("n1.png")
            )
            .unwrap(),
            b"note"
        );

        // 再次迁移（源不存在）静默跳过
        migrate_game_meta_repo_in(&root, 1, 2, "g-uuid").unwrap();

        // 目标已存在时合并，且重名文件不覆盖、自动改名
        let src2 = root.join("1").join("g-uuid");
        std::fs::create_dir_all(&src2).unwrap();
        std::fs::write(src2.join("cover.jpg"), b"new-cover").unwrap();
        let moved = migrate_game_meta_repo_in(&root, 1, 2, "g-uuid").unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(
            std::fs::read(root.join("2").join("g-uuid").join("cover.jpg")).unwrap(),
            b"cover",
            "既有目标文件不得被覆盖"
        );
        let (old_path, new_path) = moved[0].clone();
        assert_eq!(std::fs::read(&new_path).unwrap(), b"new-cover");
        assert!(Path::new(&new_path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("cover_"));

        // 回滚映射把文件搬回原路径
        rollback_tree_moves(&[(old_path.clone(), new_path.clone())]);
        assert_eq!(std::fs::read(&old_path).unwrap(), b"new-cover");
        assert!(!Path::new(&new_path).exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rewrite_saku_meta_path_prefix_cases() {
        assert_eq!(
            rewrite_saku_meta_path_prefix(r"G:\App\SakuMeta\1\abc-uuid\cover.jpg", 1, 2, None),
            r"G:\App\SakuMeta\2\abc-uuid\cover.jpg"
        );
        assert_eq!(
            rewrite_saku_meta_path_prefix(
                r"G:\App\SakuMeta\1\user_notes\abc-uuid\images\n1.png",
                1,
                2,
                Some(("abc-uuid", "dst-uuid"))
            ),
            r"G:\App\SakuMeta\2\user_notes\dst-uuid\images\n1.png"
        );
        assert_eq!(
            rewrite_saku_meta_path_prefix("/x/SakuMeta/1/u/cover.jpg", 1, 2, None),
            "/x/SakuMeta/2/u/cover.jpg"
        );
        // 不误伤编号前缀：repo 12 不等于 repo 1
        let other = r"G:\App\SakuMeta\12\abc\cover.jpg";
        assert_eq!(
            rewrite_saku_meta_path_prefix(other, 1, 2, None),
            other
        );
        // 非 SakuMeta 路径原样返回
        assert_eq!(
            rewrite_saku_meta_path_prefix(r"C:\pics\cover.jpg", 1, 2, None),
            r"C:\pics\cover.jpg"
        );
    }

    #[test]
    fn validate_online_image_url_cases() {
        assert!(validate_online_image_url("https://cdnimg.hxcy.top/uploads/2026/11/a.webp").is_ok());
        assert!(validate_online_image_url("  http://example.com/a.png  ").is_ok());
        assert!(validate_online_image_url("").is_err());
        assert!(validate_online_image_url("   ").is_err());
        assert!(validate_online_image_url("file:///C:/test.png").is_err());
        assert!(validate_online_image_url("ftp://example.com/a.png").is_err());
        assert!(validate_online_image_url("https:///no-host.png").is_err());
    }

    #[test]
    fn extract_origin_referer_cases() {
        assert_eq!(
            extract_origin_referer("https://cdnimg.hxcy.top/uploads/2026/11/a.webp?x=1").as_deref(),
            Some("https://cdnimg.hxcy.top/")
        );
        assert_eq!(
            extract_origin_referer("http://127.0.0.1:8080/img/test").as_deref(),
            Some("http://127.0.0.1:8080/")
        );
    }

    #[test]
    fn detect_image_ext_from_magic_cases() {
        assert_eq!(detect_image_ext_from_magic(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(
            detect_image_ext_from_magic(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some("png")
        );
        assert_eq!(
            detect_image_ext_from_magic(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("webp")
        );
        assert_eq!(detect_image_ext_from_magic(b"GIF87a..."), Some("gif"));
        assert_eq!(detect_image_ext_from_magic(b"GIF89a..."), Some("gif"));
        assert_eq!(detect_image_ext_from_magic(b"BM\x00\x00"), Some("bmp"));
        assert_eq!(detect_image_ext_from_magic(b"<html><body>403</body></html>"), None);
    }

    #[test]
    fn resolve_downloaded_image_ext_cases() {
        // 魔数优先于错误后缀
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        assert_eq!(
            resolve_downloaded_image_ext(webp, Some("image/jpeg"), "https://a.com/pic.jpg").unwrap(),
            "webp"
        );
        // 无后缀 URL 通过魔数识别
        assert_eq!(
            resolve_downloaded_image_ext(
                &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
                None,
                "https://a.com/image?id=123"
            )
            .unwrap(),
            "png"
        );
        // HTML 错误页拒绝
        assert!(resolve_downloaded_image_ext(
            b"  <!DOCTYPE html><html></html>",
            Some("text/html"),
            "https://a.com/a.webp"
        )
        .is_err());
    }

    #[test]
    fn migrate_legacy_user_notes_layout_moves_files_and_rewrites_db() {
        let base = std::env::temp_dir().join(format!("sakugame_un_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let db = Db::open(&base.join("test.db")).unwrap();
        let root = base.join("SakuMeta");
        let legacy_img = root.join("1").join("g-uuid").join("images");
        let old_dir = root.join("1").join("user_notes").join("g-uuid").join("images");
        let _ = legacy_img;
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_file = old_dir.join("n1.png");
        std::fs::write(&old_file, b"PNGDATA").unwrap();

        let notes_json = serde_json::to_string(&vec![MetadataDetailSection {
            heading: Some("笔记".into()),
            body: "正文".into(),
            images: vec![MetadataImageAsset {
                url: old_file.to_string_lossy().to_string(),
                local_path: Some(old_file.to_string_lossy().to_string()),
            }],
            markdown: false,
        }])
        .unwrap();

        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'r','Game','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,status,game_uuid,user_notes_json,created_at,updated_at)
                 VALUES(1,1,'G','standard','G',0,'ok','g-uuid',?1,'x','x')",
                params![notes_json],
            )?;
            Ok(())
        })
        .unwrap();

        let moved = migrate_legacy_user_notes_layout_in(&db, &root).unwrap();
        assert_eq!(moved, 1);
        assert!(!root.join("1").join("user_notes").exists());
        let expected_new = root
            .join("1")
            .join("g-uuid")
            .join("user_notes")
            .join("images")
            .join("n1.png");
        assert_eq!(std::fs::read(&expected_new).unwrap(), b"PNGDATA");

        let db_json: String = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT user_notes_json FROM games WHERE id=1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let parsed: Vec<MetadataDetailSection> = serde_json::from_str(&db_json).unwrap();
        assert_eq!(
            parsed[0].images[0].local_path.as_deref(),
            Some(expected_new.to_string_lossy().as_ref())
        );
        assert_eq!(parsed[0].images[0].url, expected_new.to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn steam_bbcode_converts_markdown_and_caps_images() {
        let raw = r#"
[h1]Major Update v2.0[/h1]
[h2]Highlights[/h2]
[b]Bold[/b] and [i]Italic[/i] and [url=https://example.com]Patch Link[/url]
[list]
[*] First item
[*] Second item
[/list]
[previewyoutube=abc123;full][/previewyoutube]
[img]{STEAM_CLAN_IMAGE}/111/a.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/b.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/c.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/d.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/e.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/f.png[/img]
[img]{STEAM_CLAN_IMAGE}/111/g.png[/img]
"#;
        let (md, images) = steam_bbcode_to_markdown(raw);
        assert!(md.contains("# Major Update v2.0"));
        assert!(md.contains("## Highlights"));
        assert!(md.contains("**Bold**"));
        assert!(md.contains("*Italic*"));
        assert!(md.contains("[Patch Link](https://example.com)"));
        assert!(md.contains("- First item"));
        assert!(!md.contains("previewyoutube"));
        assert!(!md.contains("[img]"));
        assert_eq!(images.len(), 6);
        assert_eq!(
            images[0].url,
            "https://clan.fastly.steamstatic.com/images/111/a.png"
        );
    }

    #[test]
    fn steam_bbcode_extracts_img_src_attr_and_strips_p_tags() {
        let raw = r#"[p][img src="{STEAM_CLAN_IMAGE}/45974186/03a2d780243b5d4940f8cd0ff8bcdf0be772ab9b.png"][/img][/p][p]ㅤ[/p][p align="start"]各位阴阳师，大家好！[/p][p]第二段[/p][h3]ㅤ
[b]【问题修复与优化】[/b][/h3][list][*][p]修复剖面图中灵力卵的动画与数量计算。[/p][/*][/list]"#;
        let (md, images) = steam_bbcode_to_markdown(raw);
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].url,
            "https://clan.fastly.steamstatic.com/images/45974186/03a2d780243b5d4940f8cd0ff8bcdf0be772ab9b.png"
        );
        assert!(!md.contains("[p"));
        assert!(!md.contains("[/p]"));
        assert!(!md.contains("[img"));
        assert!(!md.contains("[/img]"));
        assert!(!md.contains("[/*]"));
        assert!(md.contains("### **【问题修复与优化】**"));
        assert!(md.contains("- 修复剖面图中灵力卵的动画与数量计算。"));
        assert!(!md.contains("\n-\n"));
    }

    #[test]
    fn merge_changelog_dedup_keeps_unique_entries() {
        let mut target = vec![MetadataChangelogItem {
            version: Some("1.1.0".into()),
            date: Some("2026-01-01".into()),
            body: "Old note".into(),
            markdown: false,
            images: Vec::new(),
        }];
        let incoming = vec![
            MetadataChangelogItem {
                version: Some("1.2.0".into()),
                date: Some("2026-02-01".into()),
                body: "New note".into(),
                markdown: true,
                images: vec![MetadataImageAsset {
                    url: "https://example.com/1.png".into(),
                    local_path: Some("C:/src/1.png".into()),
                }],
            },
            MetadataChangelogItem {
                version: Some(" 1.1.0 ".into()),
                date: Some("2026-01-01".into()),
                body: " Old note ".into(),
                markdown: true,
                images: Vec::new(),
            },
        ];
        let added = merge_changelog_dedup(&mut target, &incoming);
        assert_eq!(added, vec![0]);
        assert_eq!(target.len(), 2);
        assert_eq!(target[0].version.as_deref(), Some("1.2.0"));
        assert_eq!(target[1].version.as_deref(), Some("1.1.0"));
    }

    fn make_test_task(slot: ImageDownloadSlot, name: &str, required: bool) -> ImageDownloadTask {
        ImageDownloadTask {
            slot,
            url: format!("https://example.com/{name}"),
            dest: PathBuf::from(format!("staging/{name}")),
            required,
            is_video_thumb: matches!(slot, ImageDownloadSlot::VideoThumb(_)),
        }
    }

    #[test]
    fn image_download_pool_completes_all_tasks_and_reports_progress() {
        let tasks = vec![
            make_test_task(ImageDownloadSlot::Cover, "cover.jpg", true),
            make_test_task(ImageDownloadSlot::Sample(0), "smp_0.jpg", false),
            make_test_task(ImageDownloadSlot::Detail { sec: 0, img: 1 }, "det_1.jpg", false),
            make_test_task(ImageDownloadSlot::Changelog { item: 0, img: 0 }, "chg_1.jpg", false),
            make_test_task(ImageDownloadSlot::VideoThumb(0), "pv_0_thumb.jpg", false),
        ];
        let cancel = AtomicBool::new(false);
        let mut progress_events = Vec::new();
        let outcome = run_image_download_tasks(
            &tasks,
            &cancel,
            tasks.len(),
            |_task, _cancel| Ok(true),
            |done, total, is_vt| progress_events.push((done, total, is_vt)),
        );
        match outcome {
            ImageDownloadOutcome::Completed(paths) => {
                assert_eq!(paths.len(), 5);
                assert!(paths.iter().any(|(s, p)| *s == ImageDownloadSlot::Cover && p.ends_with("cover.jpg")));
                assert!(paths.iter().any(|(s, _)| *s == ImageDownloadSlot::VideoThumb(0)));
            }
            _ => panic!("expected Completed"),
        }
        assert_eq!(progress_events.len(), 5);
        assert!(progress_events.iter().all(|(_, total, _)| *total == 5));
        let mut done_nums: Vec<usize> = progress_events.iter().map(|(d, _, _)| *d).collect();
        done_nums.sort();
        assert_eq!(done_nums, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn image_download_pool_ignores_optional_failures() {
        let tasks = vec![
            make_test_task(ImageDownloadSlot::Cover, "cover.jpg", true),
            make_test_task(ImageDownloadSlot::Sample(0), "fail_smp.jpg", false),
            make_test_task(ImageDownloadSlot::Sample(1), "ok_smp.jpg", false),
        ];
        let cancel = AtomicBool::new(false);
        let mut progress_count = 0usize;
        let outcome = run_image_download_tasks(
            &tasks,
            &cancel,
            tasks.len(),
            |task, _cancel| {
                if task.url.contains("fail_smp") {
                    Err(AppError::Network("timeout".into()))
                } else {
                    Ok(true)
                }
            },
            |_done, _total, _is_vt| progress_count += 1,
        );
        match outcome {
            ImageDownloadOutcome::Completed(paths) => {
                assert_eq!(paths.len(), 2);
                assert!(!paths.iter().any(|(s, _)| *s == ImageDownloadSlot::Sample(0)));
            }
            _ => panic!("expected Completed despite optional failure"),
        }
        assert_eq!(progress_count, 3);
    }

    #[test]
    fn image_download_pool_aborts_on_required_failure() {
        let tasks = vec![
            make_test_task(ImageDownloadSlot::Cover, "cover.jpg", true),
            make_test_task(ImageDownloadSlot::Sample(0), "smp_0.jpg", false),
            make_test_task(ImageDownloadSlot::Sample(1), "smp_1.jpg", false),
        ];
        let cancel = AtomicBool::new(false);
        let outcome = run_image_download_tasks(
            &tasks,
            &cancel,
            tasks.len(),
            |task, _cancel| {
                if task.required {
                    Err(AppError::Network("cover 404".into()))
                } else {
                    Ok(true)
                }
            },
            |_done, _total, _is_vt| {},
        );
        match outcome {
            ImageDownloadOutcome::Failed(AppError::Network(msg)) => {
                assert!(msg.contains("cover 404"));
            }
            _ => panic!("expected Failed on required task"),
        }
    }

    #[test]
    fn image_download_pool_stops_when_cancelled() {
        let tasks: Vec<ImageDownloadTask> = (0..12)
            .map(|i| make_test_task(ImageDownloadSlot::Sample(i), &format!("smp_{i}.jpg"), false))
            .collect();
        let cancel = AtomicBool::new(false);
        let executed = AtomicUsize::new(0);
        let outcome = run_image_download_tasks(
            &tasks,
            &cancel,
            tasks.len(),
            |_task, cancel_flag| {
                executed.fetch_add(1, Ordering::SeqCst);
                cancel_flag.store(true, Ordering::SeqCst);
                Ok(false)
            },
            |_done, _total, _is_vt| {},
        );
        assert!(matches!(outcome, ImageDownloadOutcome::Cancelled));
        assert!(executed.load(Ordering::SeqCst) < tasks.len());
    }

    #[test]
    fn compute_speed_bps_handles_normal_zero_and_empty_elapsed() {
        assert_eq!(compute_speed_bps(1024, 500), 2048);
        assert_eq!(compute_speed_bps(0, 500), 0);
        assert_eq!(compute_speed_bps(4096, 0), 0);
    }

    #[test]
    fn download_metrics_active_guard_tracks_and_resets_on_drop() {
        let metrics = DownloadMetrics::new("正在下载图片 0 / 2");
        assert_eq!(metrics.active_count.load(Ordering::SeqCst), 0);
        {
            let _g1 = ActiveGuard::new(&metrics);
            assert_eq!(metrics.active_count.load(Ordering::SeqCst), 1);
            {
                let _g2 = ActiveGuard::new(&metrics);
                assert_eq!(metrics.active_count.load(Ordering::SeqCst), 2);
                metrics.downloaded_bytes.fetch_add(1536, Ordering::SeqCst);
            }
            assert_eq!(metrics.active_count.load(Ordering::SeqCst), 1);
        }
        assert_eq!(metrics.active_count.load(Ordering::SeqCst), 0);
        assert_eq!(metrics.downloaded_bytes.load(Ordering::SeqCst), 1536);
    }
}
