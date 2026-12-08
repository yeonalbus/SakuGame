//! v0.3.0：DLsite 在线元数据爬取、媒体本地化、冲突比对与生命周期管理。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regex::Regex;
use reqwest::blocking::Client;
use reqwest::Proxy;
use rusqlite::{params, Connection, OptionalExtension};
use scraper::{Html, Selector};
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

pub fn cleanup_repo_meta(repo_id: i64) {
    if let Ok(dir) = repo_meta_dir(repo_id) {
        if dir.exists() {
            let _ = fs::remove_dir_all(scanner::extend_path(&dir));
        }
    }
}

pub fn cleanup_game_meta(repo_id: i64, game_uuid: &str) {
    if game_uuid.trim().is_empty() {
        return;
    }
    if let Ok(dir) = game_meta_dir(repo_id, game_uuid) {
        if dir.exists() {
            let _ = fs::remove_dir_all(scanner::extend_path(&dir));
        }
    }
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

// ---------------------------------------------------------------------------
// DLsite 搜索
// ---------------------------------------------------------------------------

pub fn is_dlsite_workno(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let re = Regex::new(r"(?i)^((?:RJ|VJ|BJ)\d{6,8})$").ok()?;
    re.captures(trimmed).map(|c| c[1].to_uppercase())
}

fn fix_protocol_url(raw: &str) -> String {
    let s = raw.trim().trim_matches('\'').trim_matches('"');
    if s.starts_with("//") {
        format!("https:{s}")
    } else {
        s.to_string()
    }
}

pub fn search_dlsite(cfg: &NetworkConfig, keyword: &str) -> AppResult<Vec<MetadataSearchItem>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err(AppError::InvalidInput("请输入搜索关键词或作品编号".into()));
    }
    let client = build_client(cfg, 20)?;

    // 1. 精确编号直查
    if let Some(workno) = is_dlsite_workno(kw) {
        let url = format!(
            "https://www.dlsite.com/maniax/api/=/product.json?workno={}&locale=zh_CN",
            urlencoding::encode(&workno)
        );
        let resp = client
            .get(&url)
            .send()
            .map_err(|e| AppError::Network(format!("请求 DLsite 失败: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::Network(format!(
                "DLsite 返回状态码 {}",
                resp.status()
            )));
        }
        let arr: Vec<Value> = resp
            .json()
            .map_err(|e| AppError::Network(format!("解析 DLsite 响应失败: {e}")))?;
        let Some(first) = arr.first() else {
            return Ok(Vec::new());
        };
        let title = first
            .get("work_name")
            .and_then(|v| v.as_str())
            .unwrap_or(&workno)
            .to_string();
        let maker = first
            .get("maker_name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let wtype = first
            .get("work_type_string")
            .and_then(|v| v.as_str())
            .or_else(|| first.get("work_type").and_then(|v| v.as_str()))
            .map(|s| s.to_string());
        let thumb = first
            .get("image_thumb")
            .and_then(|v| v.as_str())
            .map(fix_protocol_url);
        let intro = first
            .get("intro_s")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        return Ok(vec![MetadataSearchItem {
            workno,
            title,
            maker_name: maker,
            work_type: wtype,
            thumb_url: thumb,
            intro,
            source: "dlsite".to_string(),
        }]);
    }

    // 2. 关键词列表搜索（fsr show_type/1）
    let url = format!(
        "https://www.dlsite.com/maniax/fsr/=/keyword/{}/order/trend/per_page/20/show_type/1/locale/zh_CN",
        urlencoding::encode(kw)
    );
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| AppError::Network(format!("请求 DLsite 搜索页失败: {e}")))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "DLsite 搜索返回状态码 {}",
            resp.status()
        )));
    }
    let html = resp
        .text()
        .map_err(|e| AppError::Network(format!("读取搜索响应失败: {e}")))?;
    Ok(parse_fsr_search_html(&html))
}

pub fn parse_fsr_search_html(html: &str) -> Vec<MetadataSearchItem> {
    let doc = Html::parse_document(html);
    let row_sel = Selector::parse("table.n_worklist tr").unwrap();
    let pid_sel = Selector::parse("[data-product_id]").unwrap();
    let title_sel = Selector::parse(".work_name a").unwrap();
    let maker_sel = Selector::parse(".maker_name a").unwrap();
    let type_sel = Selector::parse(".work_category a, .work_type a").unwrap();
    let intro_sel = Selector::parse(".work_text").unwrap();
    let img_sel = Selector::parse("img").unwrap();

    let url_re = Regex::new(r"//img\.dlsite\.jp/[^'\s\)]+").unwrap();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for row in doc.select(&row_sel) {
        let Some(pid_el) = row.select(&pid_sel).next() else {
            continue;
        };
        let Some(pid) = pid_el.value().attr("data-product_id") else {
            continue;
        };
        let workno = pid.trim().to_uppercase();
        if workno.is_empty() || !seen.insert(workno.clone()) {
            continue;
        }

        let title = row
            .select(&title_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| workno.clone());
        let maker_name = row
            .select(&maker_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty());
        let work_type = row
            .select(&type_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty());
        let intro = row
            .select(&intro_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty());

        let mut thumb_url = None;
        for img in row.select(&img_sel) {
            if let Some(v_src) = img.value().attr(":src") {
                if let Some(m) = url_re.find(v_src) {
                    thumb_url = Some(fix_protocol_url(m.as_str()));
                    break;
                }
            }
            if let Some(src) = img.value().attr("data-src").or_else(|| img.value().attr("src")) {
                if !src.starts_with("data:") && src.contains("dlsite") {
                    thumb_url = Some(fix_protocol_url(src));
                    break;
                }
            }
        }

        out.push(MetadataSearchItem {
            workno,
            title,
            maker_name,
            work_type,
            thumb_url,
            intro,
            source: "dlsite".to_string(),
        });
        if out.len() >= 20 {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DLsite 详情解析（product.json + info/ajax + __NUXT_DATA__）
// ---------------------------------------------------------------------------

/// 将 Nuxt 3 `<script id="__NUXT_DATA__">` 的 devalue 扁平数组解包为标准 JSON Value
pub fn unpack_nuxt_devalue(raw_json: &str) -> Option<Value> {
    let arr: Vec<Value> = serde_json::from_str(raw_json).ok()?;
    if arr.is_empty() {
        return None;
    }
    let mut visiting = HashSet::new();
    Some(resolve_devalue_idx(&arr, 0, &mut visiting, 0))
}

fn resolve_devalue_idx(
    arr: &[Value],
    idx: usize,
    visiting: &mut HashSet<usize>,
    depth: usize,
) -> Value {
    if idx >= arr.len() || depth > 40 || !visiting.insert(idx) {
        return Value::Null;
    }
    let res = resolve_devalue_val(arr, &arr[idx], visiting, depth + 1);
    visiting.remove(&idx);
    res
}

fn resolve_devalue_val(
    arr: &[Value],
    val: &Value,
    visiting: &mut HashSet<usize>,
    depth: usize,
) -> Value {
    if depth > 40 {
        return Value::Null;
    }
    match val {
        Value::Array(items) => {
            // Nuxt devalue 特殊标记包装：["ShallowReactive", idx] / ["Reactive", idx] / ["Ref", idx] / ["Set", ...]
            if items.len() == 2 {
                if let Some(tag) = items[0].as_str() {
                    if matches!(tag, "ShallowReactive" | "Reactive" | "Ref" | "ShallowRef") {
                        if let Some(target_idx) = items[1].as_u64() {
                            return resolve_devalue_idx(arr, target_idx as usize, visiting, depth);
                        }
                    }
                }
            }
            let out: Vec<Value> = items
                .iter()
                .map(|it| match it.as_u64() {
                    Some(i) => resolve_devalue_idx(arr, i as usize, visiting, depth),
                    None => resolve_devalue_val(arr, it, visiting, depth + 1),
                })
                .collect();
            Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let resolved = match v.as_u64() {
                    Some(i) => resolve_devalue_idx(arr, i as usize, visiting, depth),
                    None => resolve_devalue_val(arr, v, visiting, depth + 1),
                };
                out.insert(k.clone(), resolved);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn strip_html_tags(input: &str) -> String {
    let with_newlines = input
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n")
        .replace("</p>", "\n");
    let frag = Html::parse_fragment(&with_newlines);
    frag.root_element()
        .text()
        .collect::<String>()
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_nuxt_rich_content(
    html: &str,
) -> (
    Vec<MetadataDetailSection>,
    Vec<MetadataChangelogItem>,
    Vec<MetadataVideoAsset>,
) {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("script#__NUXT_DATA__").unwrap();
    let Some(script) = doc.select(&sel).next() else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let raw = script.text().collect::<String>();
    let Some(root) = unpack_nuxt_devalue(&raw) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };

    let mut details = Vec::new();
    let mut changelog = Vec::new();
    let mut videos = Vec::new();
    let mut seen_video_urls = HashSet::new();

    collect_from_nuxt_value(
        &root,
        &mut details,
        &mut changelog,
        &mut videos,
        &mut seen_video_urls,
        0,
    );
    (details, changelog, videos)
}

fn collect_from_nuxt_value(
    val: &Value,
    details: &mut Vec<MetadataDetailSection>,
    changelog: &mut Vec<MetadataChangelogItem>,
    videos: &mut Vec<MetadataVideoAsset>,
    seen_videos: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    match val {
        Value::Object(map) => {
            // 1. introductions（长图文详情段落数组：真实结构为 { type, title, body: [{ intro, image_info: { url } }] }）
            if details.is_empty() {
                if let Some(Value::Array(intros)) = map.get("introductions") {
                    for item in intros {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let mut heading = obj
                            .get("title")
                            .or_else(|| obj.get("heading"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());

                        if let Some(Value::Array(body_items)) = obj.get("body") {
                            for b_item in body_items {
                                let Some(b_obj) = b_item.as_object() else {
                                    continue;
                                };
                                let raw_text = b_obj
                                    .get("intro")
                                    .or_else(|| b_obj.get("description"))
                                    .or_else(|| b_obj.get("text"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let body = strip_html_tags(raw_text);

                                let mut images = Vec::new();
                                if let Some(u) = b_obj
                                    .get("image_info")
                                    .or_else(|| b_obj.get("image"))
                                    .and_then(|im| im.get("url"))
                                    .and_then(|x| x.as_str())
                                {
                                    let fixed = fix_protocol_url(u);
                                    if !fixed.is_empty() {
                                        images.push(MetadataImageAsset {
                                            url: fixed,
                                            local_path: None,
                                        });
                                    }
                                }
                                if let Some(Value::Array(imgs)) = b_obj.get("images") {
                                    for im in imgs {
                                        if let Some(u) = im
                                            .as_str()
                                            .or_else(|| im.get("url").and_then(|x| x.as_str()))
                                        {
                                            let fixed = fix_protocol_url(u);
                                            if !fixed.is_empty() {
                                                images.push(MetadataImageAsset {
                                                    url: fixed,
                                                    local_path: None,
                                                });
                                            }
                                        }
                                    }
                                }

                                if !body.is_empty() || !images.is_empty() {
                                    details.push(MetadataDetailSection {
                                        heading: heading.take(),
                                        body,
                                        images,
                                    });
                                }
                            }
                        } else {
                            // 兼容 body / description 为纯字符串的格式
                            let raw_body = obj
                                .get("description")
                                .or_else(|| obj.get("body"))
                                .or_else(|| obj.get("text"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let body = strip_html_tags(raw_body);
                            let mut images = Vec::new();
                            if let Some(Value::Array(imgs)) = obj.get("images") {
                                for im in imgs {
                                    if let Some(u) = im
                                        .as_str()
                                        .or_else(|| im.get("url").and_then(|x| x.as_str()))
                                    {
                                        let fixed = fix_protocol_url(u);
                                        if !fixed.is_empty() {
                                            images.push(MetadataImageAsset {
                                                url: fixed,
                                                local_path: None,
                                            });
                                        }
                                    }
                                }
                            }
                            if !body.is_empty() || !images.is_empty() {
                                details.push(MetadataDetailSection {
                                    heading,
                                    body,
                                    images,
                                });
                            }
                        }
                    }
                }
            }

            // 2. notice_list / updates（更新日志）
            if changelog.is_empty() {
                if let Some(Value::Array(notices)) =
                    map.get("notice_list").or_else(|| map.get("updates"))
                {
                    for item in notices {
                        if let Some(obj) = item.as_object() {
                            let ver = obj
                                .get("version")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            let date = obj
                                .get("date")
                                .or_else(|| obj.get("regist_date"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            let body = obj
                                .get("description")
                                .or_else(|| obj.get("body"))
                                .or_else(|| obj.get("text"))
                                .and_then(|v| v.as_str())
                                .map(strip_html_tags)
                                .unwrap_or_default();
                            if !body.is_empty() {
                                changelog.push(MetadataChangelogItem {
                                    version: ver,
                                    date,
                                    body,
                                });
                            }
                        }
                    }
                }
            }

            // 3. movies / video
            for key in ["movies", "video", "videos"] {
                if let Some(v) = map.get(key) {
                    extract_videos_from_val(v, videos, seen_videos);
                }
            }

            for (_, v) in map {
                collect_from_nuxt_value(v, details, changelog, videos, seen_videos, depth + 1);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_from_nuxt_value(v, details, changelog, videos, seen_videos, depth + 1);
            }
        }
        _ => {}
    }
}

/// 从视频候选对象里取封面字段（`thumb` / `thumbnail` / `poster`，含 `*_url` 变体）。
///
/// 仅接受合法 http(s) 地址，为未来 Steam / NUXT 数据源复用。
fn extract_video_thumb_url(obj: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["thumb_url", "thumbnail_url", "thumb", "thumbnail", "poster"] {
        let Some(raw) = obj.get(key).and_then(|x| x.as_str()) else {
            continue;
        };
        let fixed = fix_protocol_url(raw);
        if fixed.starts_with("http://") || fixed.starts_with("https://") {
            return Some(fixed);
        }
    }
    None
}

fn extract_videos_from_val(
    v: &Value,
    videos: &mut Vec<MetadataVideoAsset>,
    seen: &mut HashSet<String>,
) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                extract_videos_from_val(item, videos, seen);
            }
        }
        Value::Object(obj) => {
            let url = obj
                .get("url")
                .or_else(|| obj.get("src"))
                .or_else(|| obj.get("video_url"))
                .and_then(|x| x.as_str())
                .map(fix_protocol_url);
            if let Some(u) = url {
                if u.is_empty() {
                    return;
                }
                let thumb_url = extract_video_thumb_url(obj);
                if seen.insert(u.clone()) {
                    let title = obj
                        .get("title")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string());
                    videos.push(MetadataVideoAsset {
                        url: u,
                        local_path: None,
                        title,
                        thumb_url,
                        thumb_local: None,
                    });
                } else if thumb_url.is_some() {
                    // 同一视频被多处命中（NUXT 递归遍历）：给已有条目补填封面
                    if let Some(existing) = videos.iter_mut().find(|x| x.url == u) {
                        if existing.thumb_url.is_none() {
                            existing.thumb_url = thumb_url;
                        }
                    }
                }
            }
        }
        Value::String(s) => {
            let fixed = fix_protocol_url(s);
            if (fixed.contains("http://") || fixed.contains("https://")) && seen.insert(fixed.clone()) {
                videos.push(MetadataVideoAsset {
                    url: fixed,
                    local_path: None,
                    title: None,
                    thumb_url: None,
                    thumb_local: None,
                });
            }
        }
        _ => {}
    }
}

fn parse_creators(prod: &Value) -> MetadataCreators {
    let mut out = MetadataCreators::default();
    if let Some(obj) = prod.get("creaters").and_then(|v| v.as_object()) {
        for (key, target) in [
            ("illust_by", &mut out.illust_by),
            ("scenario_by", &mut out.scenario_by),
            ("voice_by", &mut out.voice_by),
            ("music_by", &mut out.music_by),
        ] {
            if let Some(Value::Array(arr)) = obj.get(key) {
                for item in arr {
                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                        let t = name.trim();
                        if !t.is_empty() && !target.iter().any(|x| x == t) {
                            target.push(t.to_string());
                        }
                    }
                }
            }
        }
    }
    // 同人区偶发平铺字段兜底
    for (key, target) in [
        ("original_illust", &mut out.illust_by),
        ("scenario_by", &mut out.scenario_by),
        ("voice_by", &mut out.voice_by),
        ("music_by", &mut out.music_by),
    ] {
        if target.is_empty() {
            if let Some(s) = prod.get(key).and_then(|v| v.as_str()) {
                for part in s.split(&[',', '、', '/'][..]) {
                    let t = part.trim();
                    if !t.is_empty() && !target.iter().any(|x| x == t) {
                        target.push(t.to_string());
                    }
                }
            }
        }
    }
    out
}

fn parse_revisions_json(val: &Value) -> Vec<MetadataChangelogItem> {
    let Some(list) = val.get("list").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let date = obj
            .get("release_date")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let version = obj
            .get("content_update_type")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .filter(|s| !s.is_empty());
        let body = obj
            .get("info")
            .and_then(|v| v.as_str())
            .map(strip_html_tags)
            .unwrap_or_default();
        if !body.is_empty() || date.is_some() || version.is_some() {
            out.push(MetadataChangelogItem {
                version,
                date,
                body,
            });
        }
    }
    out
}

fn fetch_dlsite_revisions(client: &Client, site_id: &str, workno: &str) -> Vec<MetadataChangelogItem> {
    let mut all = Vec::new();
    let site = if site_id.trim().is_empty() {
        "maniax"
    } else {
        site_id.trim()
    };
    for page in 1..=5 {
        let url = format!(
            "https://www.dlsite.com/api/product/{}/fetchRevision?product_id={}&page={}",
            urlencoding::encode(site),
            urlencoding::encode(workno),
            page
        );
        let Ok(resp) = client.get(&url).send() else {
            break;
        };
        if !resp.status().is_success() {
            break;
        }
        let Ok(val) = resp.json::<Value>() else {
            break;
        };
        let items = parse_revisions_json(&val);
        let count = items.len();
        if count == 0 {
            break;
        }
        all.extend(items);
        if count < 10 {
            break;
        }
    }
    all
}

// ---------------------------------------------------------------------------
// Chobit 试看视频（DLsite 详情页 #chobit_trial_box 的动态嵌入源）
// ---------------------------------------------------------------------------

/// 规范化 Chobit 侧返回的媒体地址：补全协议相对（`//`）与站内相对路径（`/`）。
fn normalize_chobit_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('\'').trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let fixed = if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        format!("https://chobit.cc{trimmed}")
    } else {
        fix_protocol_url(trimmed)
    };
    if fixed.starts_with("http://") || fixed.starts_with("https://") {
        Some(fixed)
    } else {
        None
    }
}

/// 校验 embed_url：必须为 https 且 host 为 `chobit.cc` 或其子域。
fn is_chobit_embed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "chobit.cc" || host.ends_with(".chobit.cc")
}

/// 从 Chobit embed 页 HTML 解析最高画质的视频直链（保留旧签名，内部复用 [`parse_chobit_embed_media`]）。
///
/// 生产路径统一走 [`parse_chobit_embed_media`]（同时拿封面），此函数仅保留给既有单测。
#[allow(dead_code)]
fn parse_chobit_embed_html(html: &str) -> Option<String> {
    parse_chobit_embed_media(html).map(|(url, _)| url)
}

/// 解析 Chobit embed 页的「视频直链 + 视频封面缩略图」。
///
/// 视频直链：`data-height` 最大 → 同高时带 `data-default` → 第一条有效 `<source>`
/// → `meta[itemprop="contentUrl"]` 兜底。
/// 缩略图：`meta[itemprop="thumbnailUrl"]`（无裁切原图）→ `div.video-js[data-poster]`
/// → `video[data-poster]`；均规范化后仍不可用则为 `None`。
fn parse_chobit_embed_media(html: &str) -> Option<(String, Option<String>)> {
    let doc = Html::parse_document(html);
    let url = parse_chobit_video_url(&doc)?;
    Some((url, parse_chobit_embed_thumb(&doc)))
}

/// 视频封面缩略图：优先无裁切原图 `meta[itemprop="thumbnailUrl"]`，
/// 其次播放器封面 `data-poster`（video.js 皮肤 / 原生 video 两处）。
fn parse_chobit_embed_thumb(doc: &Html) -> Option<String> {
    let meta_sel = Selector::parse("meta[itemprop=\"thumbnailUrl\"]").ok()?;
    if let Some(thumb) = doc
        .select(&meta_sel)
        .find_map(|n| n.value().attr("content"))
        .and_then(normalize_chobit_media_url)
    {
        return Some(thumb);
    }
    for sel in ["div.video-js[data-poster]", "video[data-poster]"] {
        let Ok(sel) = Selector::parse(sel) else {
            continue;
        };
        if let Some(thumb) = doc
            .select(&sel)
            .find_map(|n| n.value().attr("data-poster"))
            .and_then(normalize_chobit_media_url)
        {
            return Some(thumb);
        }
    }
    None
}

/// 从已解析的文档中挑出最高画质视频直链。
fn parse_chobit_video_url(doc: &Html) -> Option<String> {
    let src_sel = Selector::parse("source[src]").ok()?;
    let mut best: Option<((i64, bool), String)> = None;
    for node in doc.select(&src_sel) {
        let Some(raw) = node.value().attr("src") else {
            continue;
        };
        let Some(url) = normalize_chobit_media_url(raw) else {
            continue;
        };
        let type_is_video = node
            .value()
            .attr("type")
            .map(|t| t.trim().to_ascii_lowercase().starts_with("video/"))
            .unwrap_or(false);
        let lower = url.to_ascii_lowercase();
        let ext_is_video = lower.contains(".mp4") || lower.contains(".webm");
        if !type_is_video && !ext_is_video {
            continue;
        }
        let height = node
            .value()
            .attr("data-height")
            .and_then(|h| h.trim().parse::<i64>().ok())
            .unwrap_or(-1);
        let has_default = node.value().attr("data-default").is_some();
        let score = (height, has_default);
        // 严格大于才替换：同分保留先出现的 <source>
        best = match best {
            None => Some((score, url)),
            Some((cur, _)) if score > cur => Some((score, url)),
            cur => cur,
        };
    }
    if let Some((_, url)) = best {
        return Some(url);
    }

    let meta_sel = Selector::parse("meta[itemprop=\"contentUrl\"]").ok()?;
    doc.select(&meta_sel)
        .find_map(|n| n.value().attr("content"))
        .and_then(normalize_chobit_media_url)
}

/// 从 Chobit 官方试看服务抓取该作品的视频直链。
///
/// 仅接受 `file_type == "video"`（音声作品的 audio 试听必须排除）。
/// 任何网络错误、非 200、解析失败均不报错、不阻断主元数据抓取。
fn fetch_chobit_videos(client: &Client, workno: &str) -> Vec<MetadataVideoAsset> {
    let api_url = format!(
        "https://chobit.cc/api/v1/dlsite/embed?workno={}",
        urlencoding::encode(workno)
    );
    let resp = match client.get(&api_url).send() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[chobit] 请求 embed API 失败 ({workno}): {e}");
            return Vec::new();
        }
    };
    if !resp.status().is_success() {
        eprintln!("[chobit] embed API 返回状态码 {} ({workno})", resp.status());
        return Vec::new();
    }
    let val: Value = match resp.json() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[chobit] 解析 embed API JSON 失败 ({workno}): {e}");
            return Vec::new();
        }
    };
    let Some(works) = val.get("works").and_then(|w| w.as_array()) else {
        return Vec::new();
    };

    let mut out: Vec<MetadataVideoAsset> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for work in works {
        let file_type = work
            .get("file_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !file_type.eq_ignore_ascii_case("video") {
            continue;
        }
        let Some(raw_embed) = work.get("embed_url").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(embed_url) = normalize_chobit_media_url(raw_embed) else {
            continue;
        };
        if !is_chobit_embed_url(&embed_url) {
            eprintln!("[chobit] 跳过非 chobit.cc 域名的 embed_url: {embed_url}");
            continue;
        }
        let html = match client.get(&embed_url).send() {
            Ok(r) if r.status().is_success() => match r.text() {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("[chobit] 读取 embed 页失败 ({embed_url}): {e}");
                    continue;
                }
            },
            Ok(r) => {
                eprintln!("[chobit] embed 页返回状态码 {} ({embed_url})", r.status());
                continue;
            }
            Err(e) => {
                eprintln!("[chobit] 请求 embed 页失败 ({embed_url}): {e}");
                continue;
            }
        };
        let Some((url, embed_thumb)) = parse_chobit_embed_media(&html) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let title = work
            .get("work_name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        // embed 页没给封面时，退到 API JSON 的 thumb 字段
        let thumb_url = embed_thumb.or_else(|| {
            work.get("thumb")
                .or_else(|| work.get("thumbnail"))
                .and_then(|v| v.as_str())
                .and_then(normalize_chobit_media_url)
        });
        out.push(MetadataVideoAsset {
            url,
            local_path: None,
            title,
            thumb_url,
            thumb_local: None,
        });
    }
    out
}

fn scrape_dlsite_work(
    cfg: &NetworkConfig,
    game_id: i64,
    workno: &str,
) -> AppResult<GameMetadata> {
    let client = build_client(cfg, 25)?;
    let workno = workno.trim().to_uppercase();

    // 1. product.json
    let prod_url = format!(
        "https://www.dlsite.com/maniax/api/=/product.json?workno={}&locale=zh_CN",
        urlencoding::encode(&workno)
    );
    let prod_resp = client
        .get(&prod_url)
        .send()
        .map_err(|e| AppError::Network(format!("获取 DLsite 商品 JSON 失败: {e}")))?;
    if !prod_resp.status().is_success() {
        return Err(AppError::Network(format!(
            "DLsite product.json 返回状态码 {}",
            prod_resp.status()
        )));
    }
    let arr: Vec<Value> = prod_resp
        .json()
        .map_err(|e| AppError::Network(format!("解析 product.json 失败: {e}")))?;
    let prod = arr
        .into_iter()
        .next()
        .ok_or_else(|| AppError::InvalidInput(format!("未在 DLsite 找到作品 {workno}")))?;

    // 2. product/info/ajax（精确评分 & 系列名，失败不阻断）
    let ajax_url = format!(
        "https://www.dlsite.com/maniax/product/info/ajax?product_id={}",
        urlencoding::encode(&workno)
    );
    let ajax_node: Option<Value> = client
        .get(&ajax_url)
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok())
        .and_then(|j| j.get(&workno).cloned().or(Some(j)));

    // 3. 详情页 HTML __NUXT_DATA__（长图文、更新说明兜底、视频；失败时用 intro_s 兜底）
    let detail_url = format!(
        "https://www.dlsite.com/maniax/work/=/product_id/{}.html",
        urlencoding::encode(&workno)
    );
    let (mut details, nuxt_changelog, mut videos) = match client.get(&detail_url).send() {
        Ok(r) if r.status().is_success() => match r.text() {
            Ok(html) => extract_nuxt_rich_content(&html),
            Err(_) => (Vec::new(), Vec::new(), Vec::new()),
        },
        _ => (Vec::new(), Vec::new(), Vec::new()),
    };

    // 4. 更新情報接口（/api/product/{site_id}/fetchRevision?product_id=...&page=1）
    let site_id = prod
        .get("site_id")
        .and_then(|v| v.as_str())
        .unwrap_or("maniax");
    let revisions = fetch_dlsite_revisions(&client, site_id, &workno);
    let changelog = if !revisions.is_empty() {
        revisions
    } else {
        nuxt_changelog
    };

    if details.is_empty() {
        if let Some(intro) = prod.get("intro_s").and_then(|v| v.as_str()) {
            let trimmed = intro.trim();
            if !trimmed.is_empty() {
                details.push(MetadataDetailSection {
                    heading: Some("作品内容".to_string()),
                    body: trimmed.to_string(),
                    images: Vec::new(),
                });
            }
        }
    }

    let mut seen: HashSet<String> = videos.iter().map(|v| v.url.clone()).collect();
    if let Some(m) = prod.get("movies") {
        extract_videos_from_val(m, &mut videos, &mut seen);
    }
    // Chobit 试看视频作为独立来源追加（DLsite 的 __NUXT_DATA__ / movies 常为空）
    for v in fetch_chobit_videos(&client, &workno) {
        if seen.insert(v.url.clone()) {
            videos.push(v);
        }
    }

    let title = prod
        .get("work_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string());
    // v0.4.0：作品类型优先取短码查规范词表（`work_type_string` 多语言字串易漂移，规格 L3.3）
    let catalog = crate::catalog::catalog();
    let work_type = prod
        .get("work_type")
        .and_then(|v| v.as_str())
        .and_then(|code| catalog.work_type_name(code))
        .map(str::to_string)
        .or_else(|| {
            prod.get("work_type_string")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| catalog.is_work_type_name(s))
                .map(str::to_string)
        });
    let age_category = prod.get("age_category").and_then(|v| v.as_i64()).map(|n| {
        match n {
            1 => "全年龄".to_string(),
            2 => "R15".to_string(),
            3 => "R18".to_string(),
            _ => n.to_string(),
        }
    });
    let series_name = ajax_node
        .as_ref()
        .and_then(|n| n.get("title_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let maker_name = prod
        .get("maker_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string());
    let maker_id = prod
        .get("maker_id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string());
    let release_date = prod
        .get("regist_date")
        .and_then(|v| v.as_str())
        .map(|s| s.split(' ').next().unwrap_or(s).to_string());

    let rating = ajax_node
        .as_ref()
        .and_then(|n| n.get("rate_average_2dp"))
        .and_then(|v| v.as_f64())
        .or_else(|| {
            prod.get("rate_average_star")
                .and_then(|v| v.as_f64())
                .map(|x| x / 10.0)
        });

    let tags = prod
        .get("genres")
        .and_then(|v| v.as_array())
        .map(|arr| {
            // v0.4.0：统一落 DLsite `genre_id`（补零至 3 位），并校验词表存在性；
            // 不在 408 项词表内的 ID 直接丢弃，守住有限集不膨胀底线（规格 L3.4-2）。
            let mut out: Vec<String> = Vec::new();
            for genre in arr {
                let Some(id) = genre.get("id").and_then(|v| v.as_i64()) else {
                    continue;
                };
                let gid = format!("{id:03}");
                if catalog.genre(&gid).is_none() {
                    continue;
                }
                if !out.iter().any(|x| x == &gid) {
                    out.push(gid);
                }
            }
            out
        })
        .unwrap_or_default();

    let cover_url = prod
        .get("image_main")
        .and_then(|v| v.get("url").or(Some(v)))
        .and_then(|v| v.as_str())
        .map(fix_protocol_url);
    let thumb_url = prod
        .get("image_thumb")
        .and_then(|v| v.as_str())
        .map(fix_protocol_url);

    let samples = prod
        .get("image_samples")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("url").and_then(|u| u.as_str()))
                .map(|u| MetadataImageAsset {
                    url: fix_protocol_url(u),
                    local_path: None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(GameMetadata {
        game_id,
        source: "dlsite".to_string(),
        workno: Some(workno),
        title,
        work_type,
        age_category,
        series_name,
        maker_name,
        maker_id,
        release_date,
        rating,
        tags,
        raw_tags: Vec::new(),
        creators: parse_creators(&prod),
        details,
        changelog,
        cover_url,
        cover_local: None,
        thumb_url,
        thumb_local: None,
        samples,
        videos,
        updated_at: Db::now(),
    })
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
    let tip = tip_re.captures(html)?.get(1)?.as_str();
    // 英文：`84% of the 625 user reviews...`；中文：`16 篇用户评测中有 75% 为好评`
    let pct_re = Regex::new(r"(\d{1,3})%(?:\s*为好评|\s*of\s+the)").ok()?;
    let pct: f64 = pct_re.captures(tip)?.get(1)?.as_str().parse().ok()?;
    if pct > 100.0 {
        None
    } else {
        Some(pct / 20.0)
    }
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

/// Steam 长简介（HTML）→ 详情段落 + 内嵌插图 URL（图片本地化由抓取管线负责）。
///
/// Steam `detailed_description` 为无 `<h2>` 分节约定的富文本，统一收成一节；
/// 正文去标签、图片按出现顺序保留（`data:` 内联图丢弃）。
pub fn parse_steam_detailed_description(html: &str) -> Vec<MetadataDetailSection> {
    let trimmed = html.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let doc = Html::parse_fragment(trimmed);
    let img_sel = Selector::parse("img").unwrap();
    let images: Vec<MetadataImageAsset> = doc
        .select(&img_sel)
        .filter_map(|el| el.value().attr("src").or_else(|| el.value().attr("data-src")))
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty() && !u.starts_with("data:"))
        .map(|url| MetadataImageAsset {
            url: fix_protocol_url(&url),
            local_path: None,
        })
        .collect();
    let body = strip_html_tags(trimmed).trim().to_string();
    if body.is_empty() && images.is_empty() {
        return Vec::new();
    }
    vec![MetadataDetailSection {
        heading: Some("作品介绍".to_string()),
        body,
        images,
    }]
}

/// Steam 详情抓取（Phase 4 只做解析与映射，媒体本地化在 Phase 6 的抓取管线接入）。
pub fn fetch_steam_detail(cfg: &NetworkConfig, game_id: i64, appid: &str) -> AppResult<GameMetadata> {
    let client = build_client(cfg, 30)?;
    let data = fetch_steam_appdetails(&client, appid)?.ok_or_else(|| {
        AppError::InvalidInput("未找到该 Steam 应用或接口未返回数据".into())
    })?;

    // 商店页 HTML：标签（tagid + 中文名）与好评率
    let store_url = format!("https://store.steampowered.com/app/{appid}/");
    let store = match client
        .get(&store_url)
        .header("Cookie", STEAM_MATURE_COOKIE)
        .send()
    {
        Ok(resp) if resp.status().is_success() => match resp.text() {
            Ok(html) => parse_steam_store_html(&html),
            Err(_) => SteamStorePage::default(),
        },
        _ => SteamStorePage::default(),
    };

    Ok(build_steam_metadata(game_id, appid, &data, &store))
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
        updated_at: Db::now(),
    }
}

// ---------------------------------------------------------------------------
// v0.4.0：FANZA 双商城数据源（DL 版 / 通販版）
// ---------------------------------------------------------------------------

/// FANZA 年龄确认 Cookie（domain `.dmm.co.jp`；不带会被 302 到年龄确认页）
const FANZA_COOKIE: &str = "age_check_done=1; ckcy=1; cklg=ja";

/// FANZA 商城（决定解析器与视频策略）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanzaKind {
    /// `dlsoft.dmm.co.jp` 下载版：`.m3u8` 在线流式，不下载视频
    Dl,
    /// `www.dmm.co.jp/mono/pcgame` 通販版：带 token 的 `.mp4` 直链，强制本地下载
    Mono,
}

impl FanzaKind {
    pub fn source(self) -> &'static str {
        match self {
            FanzaKind::Dl => "fanza_dl",
            FanzaKind::Mono => "fanza_mono",
        }
    }
}

/// DL 版详情页解析结果（纯数据，便于离线单测）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FanzaDlDetail {
    pub title: String,
    pub cover_url: Option<String>,
    pub samples: Vec<String>,
    pub video_url: Option<String>,
    pub video_poster: Option<String>,
    pub tags: Vec<(String, String)>,
    pub brand: Option<String>,
    pub illust: Vec<String>,
    pub scenario: Vec<String>,
    pub voice: Vec<String>,
    pub series: Option<String>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub rating: Option<f64>,
    pub description: Option<String>,
}

/// 通販版详情页解析结果
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FanzaMonoDetail {
    pub title: String,
    pub cover_url: Option<String>,
    pub samples: Vec<String>,
    pub video_url: Option<String>,
    pub tags: Vec<(String, String)>,
    pub brand: Option<String>,
    pub illust: Vec<String>,
    pub scenario: Vec<String>,
    pub voice: Vec<String>,
    pub series: Option<String>,
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub description: Option<String>,
}

/// 按 `/`、`／`、`・` 拆分多人字段（声优 / 原画 / 剧本）
fn split_names(raw: &str) -> Vec<String> {
    raw.split(|c| c == '/' || c == '／' || c == '・' || c == '、')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// HTML 属性反转义（`gaEventVideoStart` 的 onclick 里 `&quot;` 包裹 JSON）
fn html_unescape(raw: &str) -> String {
    raw.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 解析「行 → (标签, 值列表)」：兼容 DL 版的 div 行与通販版的 table 行。
fn parse_row_pairs(doc: &Html, row_selector: &str) -> Vec<(String, Vec<String>)> {
    let Ok(row_sel) = Selector::parse(row_selector) else {
        return Vec::new();
    };
    let Ok(cell_sel) = Selector::parse("div, span, dt, dd, td, th") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in doc.select(&row_sel) {
        let cells: Vec<String> = row
            .select(&cell_sel)
            .map(|e| e.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cells.len() >= 2 {
            out.push((cells[0].clone(), cells[1..].to_vec()));
        }
    }
    out
}

fn field_of(pairs: &[(String, Vec<String>)], keys: &[&str]) -> Option<String> {
    for (label, values) in pairs {
        if keys.iter().any(|k| label.contains(k)) {
            let joined = values.join(" / ");
            if !joined.is_empty() {
                return Some(joined);
            }
        }
    }
    None
}

fn names_of(pairs: &[(String, Vec<String>)], keys: &[&str]) -> Vec<String> {
    field_of(pairs, keys).map(|s| split_names(&s)).unwrap_or_default()
}

/// 收集标签链接：`(平台标签 ID, 展示名)`
///
/// - DL 版：`a[href*="keyword="]` → `keyword=(\d+)`
/// - 通販版：`a[href*="article=keyword"]` → `id=(\d+)`
fn collect_fanza_tag_links(doc: &Html, href_marker: &str, id_pattern: &str) -> Vec<(String, String)> {
    let Ok(link_sel) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let Ok(id_re) = Regex::new(id_pattern) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for a in doc.select(&link_sel) {
        let href = a.value().attr("href").unwrap_or("");
        if !href.contains(href_marker) {
            continue;
        }
        let Some(cap) = id_re.captures(href) else {
            continue;
        };
        let id = cap[1].to_string();
        let name = a.text().collect::<String>().trim().to_string();
        if name.is_empty() {
            continue;
        }
        if !out.iter().any(|(i, _)| i == &id) {
            out.push((id, name));
        }
    }
    out
}

/// 收集 `pics.dmm.co.jp` 样本图（按文件名 `js-\d+` / `jp-\d+` 识别，`jp-` 优先）
fn collect_fanza_sample_urls(doc: &Html, prefer: &str, fallback: Option<&str>) -> Vec<String> {
    let Ok(img_sel) = Selector::parse("img[src]") else {
        return Vec::new();
    };
    let Ok(prefer_re) = Regex::new(&format!(r"{prefer}\d+\.jpg")) else {
        return Vec::new();
    };
    let fallback_re = fallback.and_then(|p| Regex::new(&format!(r"{p}\d+\.jpg")).ok());
    let mut preferred: Vec<String> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for img in doc.select(&img_sel) {
        let src = img.value().attr("src").unwrap_or("").trim();
        if !src.contains("pics.dmm.co.jp") {
            continue;
        }
        let normalized = fix_protocol_url(src);
        if prefer_re.is_match(src) {
            if !preferred.contains(&normalized) {
                preferred.push(normalized);
            }
        } else if fallback_re
            .as_ref()
            .map(|re| re.is_match(src))
            .unwrap_or(false)
            && !other.contains(&normalized)
        {
            other.push(normalized);
        }
    }
    if preferred.is_empty() {
        other
    } else {
        preferred
    }
}

/// 解析 FANZA DL 版详情页（`dlsoft.dmm.co.jp/detail/{cid}/`）
pub fn parse_fanza_dl_detail(html: &str) -> FanzaDlDetail {
    let doc = Html::parse_document(html);
    let mut detail = FanzaDlDetail::default();

    if let Ok(sel) = Selector::parse("h1") {
        if let Some(h) = doc.select(&sel).next() {
            detail.title = h.text().collect::<String>().trim().to_string();
        }
    }

    // JSON-LD Product：标题 / 封面 / 简介 / 评分
    if let Ok(sel) = Selector::parse(r#"script[type="application/ld+json"]"#) {
        for node in doc.select(&sel) {
            let raw = node.text().collect::<String>();
            let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if value.get("@type").and_then(|t| t.as_str()) != Some("Product") {
                continue;
            }
            if detail.cover_url.is_none() {
                detail.cover_url = value
                    .get("image")
                    .and_then(|v| v.as_str())
                    .map(fix_protocol_url);
            }
            if detail.rating.is_none() {
                detail.rating = value
                    .get("aggregateRating")
                    .and_then(|r| r.get("ratingValue"))
                    .and_then(|v| v.as_f64());
            }
            if detail.description.is_none() {
                detail.description = value
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if detail.title.is_empty() {
                if let Some(name) = value.get("name").and_then(|v| v.as_str()) {
                    detail.title = name.trim().to_string();
                }
            }
        }
    }

    let pairs =
        parse_row_pairs(&doc, "div.contentsDetailTop__tableRow, div.contentsDetailBottom__tableRow");
    detail.brand = field_of(&pairs, &["ブランド"]);
    detail.series = field_of(&pairs, &["シリーズ"]);
    detail.illust = names_of(&pairs, &["原画"]);
    detail.scenario = names_of(&pairs, &["シナリオ"]);
    detail.voice = names_of(&pairs, &["声優"]);
    detail.release_date = field_of(&pairs, &["ダウンロード版配信開始日", "配信開始日", "発売日"])
        .map(|s| s.split(' ').next().unwrap_or(&s).to_string())
        .filter(|s| !s.is_empty());
    detail.genre = field_of(&pairs, &["ゲームジャンル"]);

    detail.tags = collect_fanza_tag_links(&doc, "keyword=", r"keyword=(\d+)");

    // 样本图：大图 jp- 优先，回退 js-
    detail.samples = collect_fanza_sample_urls(&doc, "jp-", Some("js-"));

    // 试看视频：.sample-video 的 data-sample-src（.m3u8）/ data-sample-poster（封面）
    if let Ok(sel) = Selector::parse(".sample-video") {
        if let Some(node) = doc.select(&sel).next() {
            detail.video_url = node
                .value()
                .attr("data-sample-src")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(fix_protocol_url);
            detail.video_poster = node
                .value()
                .attr("data-sample-poster")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(fix_protocol_url);
        }
    }

    detail
}

/// 从 `gaEventVideoStart('{"video_url":"...mp4",...}')` 中提取直链 mp4
fn parse_fanza_mono_video_url(html: &str) -> Option<String> {
    let re = Regex::new(r"gaEventVideoStart\('(\{[^']*?\})'").ok()?;
    let raw = re.captures(html)?.get(1)?.as_str();
    let decoded = html_unescape(raw);
    let value: Value = serde_json::from_str(&decoded).ok()?;
    value
        .get("video_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fix_protocol_url)
}

/// 解析 FANZA 通販版详情页（`www.dmm.co.jp/mono/pcgame/-/detail/=/cid={cid}/`）
pub fn parse_fanza_mono_detail(html: &str) -> FanzaMonoDetail {
    let doc = Html::parse_document(html);
    let mut detail = FanzaMonoDetail::default();

    if let Ok(sel) = Selector::parse("h1") {
        if let Some(h) = doc.select(&sel).next() {
            detail.title = h.text().collect::<String>().trim().to_string();
        }
    }

    let pairs = parse_row_pairs(&doc, "table.mg-b20 tr");
    detail.brand = field_of(&pairs, &["ブランド"]);
    detail.series = field_of(&pairs, &["シリーズ"]);
    detail.illust = names_of(&pairs, &["原画"]);
    detail.scenario = names_of(&pairs, &["シナリオ"]);
    // 通販属性表只有「ボイス：あり」这类有无标记，声优名单只在「声優」行
    detail.voice = names_of(&pairs, &["声優"]);
    detail.release_date = field_of(&pairs, &["発売日", "配信開始日"])
        .map(|s| s.split(' ').next().unwrap_or(&s).to_string())
        .filter(|s| !s.is_empty());
    detail.genre = field_of(&pairs, &["ゲームジャンル"]);

    if let Ok(sel) = Selector::parse(".mg-b20.lh4") {
        let mut parts: Vec<String> = Vec::new();
        for node in doc.select(&sel) {
            let text = node.text().collect::<String>().trim().to_string();
            if !text.is_empty() {
                parts.push(text);
            }
        }
        let joined = parts.join("\n").trim().to_string();
        if !joined.is_empty() {
            detail.description = Some(joined);
        }
    }

    detail.tags = collect_fanza_tag_links(&doc, "article=keyword", r"id=(\d+)");

    // 封面与样本图：#sample-image-block 第一张为封面（ps.jpg），其余为样本
    if let Ok(sel) = Selector::parse("#sample-image-block img") {
        let mut images: Vec<String> = Vec::new();
        for img in doc.select(&sel) {
            let src = img.value().attr("src").unwrap_or("").trim();
            if src.is_empty() {
                continue;
            }
            let normalized = fix_protocol_url(src);
            if !images.contains(&normalized) {
                images.push(normalized);
            }
        }
        if !images.is_empty() {
            let mut iter = images.into_iter();
            detail.cover_url = iter.next();
            detail.samples = iter.collect();
        }
    }

    detail.video_url = parse_fanza_mono_video_url(html);

    detail
}

/// DL 版详情 → 统一 GameMetadata
fn build_fanza_dl_metadata(game_id: i64, cid: &str, detail: &FanzaDlDetail) -> GameMetadata {
    let tag_names: Vec<String> = detail.tags.iter().map(|(_, name)| name.clone()).collect();
    let tag_name_refs: Vec<&str> = tag_names.iter().map(String::as_str).collect();
    let merged = crate::catalog::merge_platform_tags(crate::catalog::PlatformSource::FanzaDl, &detail.tags);
    let age_category = crate::catalog::fanza_age_category(&tag_name_refs, Some(&detail.title));
    let work_type = detail
        .genre
        .as_deref()
        .map(crate::catalog::fanza_work_type)
        .unwrap_or("其他游戏");

    let videos: Vec<MetadataVideoAsset> = match detail.video_url.as_deref() {
        Some(url) => vec![MetadataVideoAsset {
            url: url.to_string(),
            local_path: None,
            title: Some("PV 宣传片".to_string()),
            thumb_url: detail.video_poster.clone(),
            thumb_local: None,
        }],
        None => Vec::new(),
    };
    let details = section_from_description(&detail.description);

    GameMetadata {
        game_id,
        source: FanzaKind::Dl.source().to_string(),
        workno: Some(cid.to_string()),
        title: Some(detail.title.trim().to_string()).filter(|s| !s.is_empty()),
        work_type: Some(work_type.to_string()),
        age_category: Some(age_category.to_string()),
        series_name: detail.series.clone(),
        maker_name: detail.brand.clone(),
        maker_id: None,
        release_date: detail.release_date.clone(),
        rating: detail.rating,
        tags: merged.tags,
        raw_tags: merged.raw_tags,
        creators: MetadataCreators {
            illust_by: detail.illust.clone(),
            scenario_by: detail.scenario.clone(),
            voice_by: detail.voice.clone(),
            music_by: Vec::new(),
        },
        details,
        changelog: Vec::new(),
        cover_url: detail.cover_url.clone(),
        cover_local: None,
        thumb_url: None,
        thumb_local: None,
        samples: detail
            .samples
            .iter()
            .map(|url| MetadataImageAsset {
                url: url.clone(),
                local_path: None,
            })
            .collect(),
        videos,
        updated_at: Db::now(),
    }
}

/// 通販版详情 → 统一 GameMetadata
fn build_fanza_mono_metadata(game_id: i64, cid: &str, detail: &FanzaMonoDetail) -> GameMetadata {
    let tag_names: Vec<String> = detail.tags.iter().map(|(_, name)| name.clone()).collect();
    let tag_name_refs: Vec<&str> = tag_names.iter().map(String::as_str).collect();
    let merged =
        crate::catalog::merge_platform_tags(crate::catalog::PlatformSource::FanzaMono, &detail.tags);
    let age_category = crate::catalog::fanza_age_category(&tag_name_refs, Some(&detail.title));
    let work_type = detail
        .genre
        .as_deref()
        .map(crate::catalog::fanza_work_type)
        .unwrap_or("其他游戏");

    let videos: Vec<MetadataVideoAsset> = match detail.video_url.as_deref() {
        Some(url) => vec![MetadataVideoAsset {
            url: url.to_string(),
            local_path: None,
            title: Some("PV 宣传片".to_string()),
            thumb_url: None,
            thumb_local: None,
        }],
        None => Vec::new(),
    };
    let details = section_from_description(&detail.description);

    GameMetadata {
        game_id,
        source: FanzaKind::Mono.source().to_string(),
        workno: Some(cid.to_string()),
        title: Some(detail.title.trim().to_string()).filter(|s| !s.is_empty()),
        work_type: Some(work_type.to_string()),
        age_category: Some(age_category.to_string()),
        series_name: detail.series.clone().filter(|s| s != "----"),
        maker_name: detail.brand.clone(),
        maker_id: None,
        release_date: detail.release_date.clone(),
        rating: None,
        tags: merged.tags,
        raw_tags: merged.raw_tags,
        creators: MetadataCreators {
            illust_by: detail.illust.clone(),
            scenario_by: detail.scenario.clone(),
            voice_by: detail.voice.clone(),
            music_by: Vec::new(),
        },
        details,
        changelog: Vec::new(),
        cover_url: detail.cover_url.clone(),
        cover_local: None,
        thumb_url: None,
        thumb_local: None,
        samples: detail
            .samples
            .iter()
            .map(|url| MetadataImageAsset {
                url: url.clone(),
                local_path: None,
            })
            .collect(),
        videos,
        updated_at: Db::now(),
    }
}

fn section_from_description(description: &Option<String>) -> Vec<MetadataDetailSection> {
    match description {
        Some(text) if !text.trim().is_empty() => vec![MetadataDetailSection {
            heading: Some("作品介绍".to_string()),
            body: text.trim().to_string(),
            images: Vec::new(),
        }],
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// v0.4.0：FANZA 搜索（URL 分流 / 裸 CID 探测 / 并发双路关键词）
// ---------------------------------------------------------------------------

/// 裸 CID 识别：`^[a-zA-Z0-9_]{5,20}$` 且必须同时含字母与数字（规格 L3.2）
pub fn is_fanza_cid(input: &str) -> Option<String> {
    let text = input.trim();
    let Ok(re) = Regex::new(r"^[a-zA-Z0-9_]{5,20}$") else {
        return None;
    };
    if !re.is_match(text) {
        return None;
    }
    let has_alpha = text.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = text.chars().any(|c| c.is_ascii_digit());
    if has_alpha && has_digit {
        Some(text.to_string())
    } else {
        None
    }
}

/// 详情页 URL 分流：`dlsoft.dmm.co.jp/detail/{cid}` / `dmm.co.jp/mono/pcgame/-/detail/=/cid={cid}`
pub fn fanza_detail_kind_from_url(input: &str) -> Option<(FanzaKind, String)> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let dl = Regex::new(r"dlsoft\.dmm\.co\.jp/detail/([a-zA-Z0-9_]+)").ok()?;
    if let Some(cap) = dl.captures(text) {
        return Some((FanzaKind::Dl, cap[1].to_string()));
    }
    let mono = Regex::new(r"dmm\.co\.jp/mono/pcgame/-/detail/=/cid=([a-zA-Z0-9_]+)").ok()?;
    mono.captures(text)
        .map(|cap| (FanzaKind::Mono, cap[1].to_string()))
}

fn fanza_meta_item(
    kind: FanzaKind,
    cid: &str,
    title: &str,
    thumb: Option<&str>,
    intro: Option<&str>,
) -> MetadataSearchItem {
    MetadataSearchItem {
        workno: cid.to_string(),
        title: title.trim().to_string(),
        maker_name: None,
        work_type: None,
        thumb_url: thumb.map(str::to_string),
        intro: intro.map(str::to_string),
        source: kind.source().to_string(),
    }
}

fn fanza_detail_url(kind: FanzaKind, cid: &str) -> String {
    match kind {
        FanzaKind::Dl => format!("https://dlsoft.dmm.co.jp/detail/{cid}/"),
        FanzaKind::Mono => format!("https://www.dmm.co.jp/mono/pcgame/-/detail/=/cid={cid}/"),
    }
}

/// 直查详情页拿到候选卡片（用于 URL / 裸 CID 精确直查）
fn fanza_direct_lookup(
    client: &Client,
    kind: FanzaKind,
    cid: &str,
) -> AppResult<MetadataSearchItem> {
    let url = fanza_detail_url(kind, cid);
    let resp = client
        .get(&url)
        .header("Cookie", FANZA_COOKIE)
        .send()
        .map_err(|e| steam_network_err("FANZA 详情请求失败", e))?;
    if !resp.status().is_success() {
        return Err(AppError::InvalidInput(format!("未找到 FANZA 商品 {cid}")));
    }
    let html = resp
        .text()
        .map_err(|e| steam_network_err("FANZA 详情读取失败", e))?;
    let (title, thumb, intro) = match kind {
        FanzaKind::Dl => {
            let detail = parse_fanza_dl_detail(&html);
            let thumb = detail.cover_url.clone();
            let intro = detail.description.clone();
            (detail.title, thumb, intro)
        }
        FanzaKind::Mono => {
            let detail = parse_fanza_mono_detail(&html);
            let thumb = detail.cover_url.clone();
            let intro = detail.description.clone();
            (detail.title, thumb, intro)
        }
    };
    if title.trim().is_empty() {
        return Err(AppError::InvalidInput(format!("未找到 FANZA 商品 {cid}")));
    }
    Ok(fanza_meta_item(
        kind,
        cid,
        &title,
        thumb.as_deref(),
        intro.as_deref(),
    ))
}

/// 解析 FANZA DL 搜索结果页（`li.productListItem`）
pub fn parse_fanza_dl_search(html: &str) -> Vec<MetadataSearchItem> {
    let doc = Html::parse_document(html);
    let Ok(item_sel) = Selector::parse("li.productListItem") else {
        return Vec::new();
    };
    let Ok(link_sel) = Selector::parse(r#"a[href*="/detail/"]"#) else {
        return Vec::new();
    };
    let Ok(img_sel) = Selector::parse("img") else {
        return Vec::new();
    };
    let Ok(cid_re) = Regex::new(r"/detail/([a-zA-Z0-9_]+)") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for li in doc.select(&item_sel) {
        let Some(a) = li.select(&link_sel).next() else {
            continue;
        };
        let href = a.value().attr("href").unwrap_or("");
        let Some(cap) = cid_re.captures(href) else {
            continue;
        };
        let cid = cap[1].to_string();
        let img = li.select(&img_sel).next();
        let title = a
            .value()
            .attr("title")
            .map(str::to_string)
            .or_else(|| {
                img.and_then(|i| i.value().attr("alt"))
                    .map(str::to_string)
            })
            .or_else(|| {
                let text = a.text().collect::<String>().trim().to_string();
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            })
            .unwrap_or_default();
        if title.trim().is_empty() {
            continue;
        }
        let thumb = img
            .and_then(|i| i.value().attr("src"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(fix_protocol_url);
        if !out.iter().any(|item: &MetadataSearchItem| item.workno == cid) {
            out.push(fanza_meta_item(
                FanzaKind::Dl,
                &cid,
                &title,
                thumb.as_deref(),
                None,
            ));
        }
    }
    out
}

/// 解析 FANZA 通販搜索结果页（`#list li`）
pub fn parse_fanza_mono_search(html: &str) -> Vec<MetadataSearchItem> {
    let doc = Html::parse_document(html);
    let Ok(item_sel) = Selector::parse("#list li") else {
        return Vec::new();
    };
    let Ok(link_sel) = Selector::parse(r#"a[href*="cid="]"#) else {
        return Vec::new();
    };
    let Ok(img_sel) = Selector::parse("img") else {
        return Vec::new();
    };
    let Ok(cid_re) = Regex::new(r"cid=([a-zA-Z0-9_]+)") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for li in doc.select(&item_sel) {
        let Some(a) = li.select(&link_sel).next() else {
            continue;
        };
        let href = a.value().attr("href").unwrap_or("");
        let Some(cap) = cid_re.captures(href) else {
            continue;
        };
        let cid = cap[1].to_string();
        let img = li.select(&img_sel).next();
        let title = a
            .value()
            .attr("title")
            .map(str::to_string)
            .or_else(|| {
                img.and_then(|i| i.value().attr("alt"))
                    .map(str::to_string)
            })
            .or_else(|| {
                let text = a.text().collect::<String>().trim().to_string();
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            })
            .unwrap_or_default();
        if title.trim().is_empty() {
            continue;
        }
        let thumb = img
            .and_then(|i| i.value().attr("src"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(fix_protocol_url);
        if !out.iter().any(|item: &MetadataSearchItem| item.workno == cid) {
            out.push(fanza_meta_item(
                FanzaKind::Mono,
                &cid,
                &title,
                thumb.as_deref(),
                None,
            ));
        }
    }
    out
}

fn search_fanza_dl(client: &Client, term: &str) -> AppResult<Vec<MetadataSearchItem>> {
    let url = format!("https://dlsoft.dmm.co.jp/list/?searchstr={term}");
    let resp = client
        .get(&url)
        .header("Cookie", FANZA_COOKIE)
        .send()
        .map_err(|e| steam_network_err("FANZA DL 搜索请求失败", e))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "FANZA DL 搜索返回 HTTP {}",
            resp.status()
        )));
    }
    let html = resp
        .text()
        .map_err(|e| steam_network_err("FANZA DL 搜索读取失败", e))?;
    Ok(parse_fanza_dl_search(&html))
}

fn search_fanza_mono(client: &Client, term: &str) -> AppResult<Vec<MetadataSearchItem>> {
    let url = format!("https://www.dmm.co.jp/mono/pcgame/-/search/=/searchstr={term}/");
    let resp = client
        .get(&url)
        .header("Cookie", FANZA_COOKIE)
        .send()
        .map_err(|e| steam_network_err("FANZA 通販搜索请求失败", e))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "FANZA 通販搜索返回 HTTP {}",
            resp.status()
        )));
    }
    let html = resp
        .text()
        .map_err(|e| steam_network_err("FANZA 通販搜索读取失败", e))?;
    Ok(parse_fanza_mono_search(&html))
}

/// FANZA 搜索（规格 L2.1 / L3.2）：URL 分流 → 裸 CID 双路探测 → 关键词并发双路。
///
/// 单路失败容错：一路超时/报错而另一路成功时返回成功那路（失败路写 stderr 日志）；
/// 合并排序固定 **DL 版置前、通販版置后**。
pub fn search_fanza(cfg: &NetworkConfig, keyword: &str) -> AppResult<Vec<MetadataSearchItem>> {
    let client = build_client(cfg, 25)?;

    // 1. 详情页 URL 精确直查
    if let Some((kind, cid)) = fanza_detail_kind_from_url(keyword) {
        return Ok(vec![fanza_direct_lookup(&client, kind, &cid)?]);
    }

    // 2. 裸 CID：先 DL 再通販，均 404 则降级关键词搜索
    if let Some(cid) = is_fanza_cid(keyword) {
        if let Ok(item) = fanza_direct_lookup(&client, FanzaKind::Dl, &cid) {
            return Ok(vec![item]);
        }
        if let Ok(item) = fanza_direct_lookup(&client, FanzaKind::Mono, &cid) {
            return Ok(vec![item]);
        }
    }

    // 3. 关键词并发双路
    let term = urlencoding::encode(keyword.trim()).to_string();
    let (dl_res, mono_res) = std::thread::scope(|scope| {
        let dl = scope.spawn(|| search_fanza_dl(&client, &term));
        let mono = scope.spawn(|| search_fanza_mono(&client, &term));
        (dl.join().ok(), mono.join().ok())
    });

    let mut dl_items = Vec::new();
    let mut dl_err: Option<AppError> = None;
    match dl_res {
        Some(Ok(items)) => dl_items = items,
        Some(Err(err)) => {
            eprintln!("FANZA DL 搜索失败：{err}");
            dl_err = Some(err);
        }
        None => eprintln!("FANZA DL 搜索线程异常终止"),
    }
    let mut mono_items = Vec::new();
    let mut mono_err: Option<AppError> = None;
    match mono_res {
        Some(Ok(items)) => mono_items = items,
        Some(Err(err)) => {
            eprintln!("FANZA 通販搜索失败：{err}");
            mono_err = Some(err);
        }
        None => eprintln!("FANZA 通販搜索线程异常终止"),
    }

    if dl_items.is_empty() && mono_items.is_empty() {
        // 两路都失败时把错误抛出（都成功但无结果则返回空列表）
        if let Some(err) = dl_err.or(mono_err) {
            return Err(err);
        }
        return Ok(Vec::new());
    }

    // DL 版置前、通販版置后
    let mut out = dl_items;
    out.extend(mono_items);
    Ok(out)
}

/// FANZA DL 版详情抓取（视频为 `.m3u8`，不下载，仅保留 URL 与封面）
pub fn fetch_fanza_dl_detail(cfg: &NetworkConfig, game_id: i64, cid: &str) -> AppResult<GameMetadata> {
    let client = build_client(cfg, 30)?;
    let url = fanza_detail_url(FanzaKind::Dl, cid);
    let resp = client
        .get(&url)
        .header("Cookie", FANZA_COOKIE)
        .send()
        .map_err(|e| steam_network_err("FANZA DL 详情请求失败", e))?;
    if !resp.status().is_success() {
        return Err(AppError::InvalidInput(format!("未找到 FANZA DL 商品 {cid}")));
    }
    let html = resp
        .text()
        .map_err(|e| steam_network_err("FANZA DL 详情读取失败", e))?;
    let detail = parse_fanza_dl_detail(&html);
    if detail.title.trim().is_empty() {
        return Err(AppError::InvalidInput(format!("FANZA DL 详情解析失败：{cid}")));
    }
    Ok(build_fanza_dl_metadata(game_id, cid, &detail))
}

/// FANZA 通販版详情抓取（视频为带 token 的 `.mp4` 直链，抓取管线须强制下载）
pub fn fetch_fanza_mono_detail(
    cfg: &NetworkConfig,
    game_id: i64,
    cid: &str,
) -> AppResult<GameMetadata> {
    let client = build_client(cfg, 30)?;
    let url = fanza_detail_url(FanzaKind::Mono, cid);
    let resp = client
        .get(&url)
        .header("Cookie", FANZA_COOKIE)
        .send()
        .map_err(|e| steam_network_err("FANZA 通販详情请求失败", e))?;
    if !resp.status().is_success() {
        return Err(AppError::InvalidInput(format!("未找到 FANZA 通販商品 {cid}")));
    }
    let html = resp
        .text()
        .map_err(|e| steam_network_err("FANZA 通販详情读取失败", e))?;
    let detail = parse_fanza_mono_detail(&html);
    if detail.title.trim().is_empty() {
        return Err(AppError::InvalidInput(format!(
            "FANZA 通販详情解析失败：{cid}"
        )));
    }
    Ok(build_fanza_mono_metadata(game_id, cid, &detail))
}

/// 通販版视频强制下载判定（规格 L3.5：忽略「下载视频」开关，防 token 过期）
pub fn fanza_mono_forces_video_download(meta: &GameMetadata) -> bool {
    meta.source == FanzaKind::Mono.source()
        && meta
            .videos
            .iter()
            .any(|v| v.url.to_ascii_lowercase().contains(".mp4"))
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
/// 优先级：`steam_appid.txt` → `RJ/VJ/BJ` → `ST/Steam/AppID` 数字 → `CID/DMM` → 清洗目录名。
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

    // 2. 目录名含 DLsite 作品编号
    if let Ok(re) = Regex::new(r"(?i)(?:RJ|VJ|BJ)\d{6,8}") {
        if let Some(m) = re.find(&folder) {
            return Ok(SearchHint {
                suggested_source: Some("dlsite".into()),
                query: m.as_str().to_ascii_uppercase(),
                auto_search: true,
            });
        }
    }

    // 3. 目录名含 Steam AppID（ST4419990 / Steam_4419990 / AppID4419990）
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

    // 4. 目录名含 FANZA CID（CID_akbs_0126 / DMM_akbs_0126）
    if let Ok(re) = Regex::new(r"(?i)(?:CID[=_]?|DMM[=_]?)([a-z0-9_]{5,20})") {
        if let Some(cap) = re.captures(&folder) {
            return Ok(SearchHint {
                suggested_source: Some("fanza".into()),
                query: cap[1].to_string(),
                auto_search: true,
            });
        }
    }

    // 5. v0.4.0：已启用插件 provider 的 `id_patterns` / `url_patterns` 动态匹配（规格 §2.4）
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

/// 统一搜索入口（Phase 6）：内置 `dlsite` / `steam` / `fanza`（fanza = DL + 通販双路）；
/// v0.4.0 起 `source` 命中已启用插件 provider 时改由插件 Python CLI 执行（规格 §3.3）。
pub fn search_metadata(
    db: &Db,
    cfg: &NetworkConfig,
    source: &str,
    keyword: &str,
) -> AppResult<Vec<MetadataSearchItem>> {
    if let Some(items) = crate::plugins::search_via_plugin(db, source, keyword, cfg)? {
        return Ok(items);
    }
    match source {
        "steam" => search_steam(cfg, keyword),
        "fanza" => search_fanza(cfg, keyword),
        _ => search_dlsite(cfg, keyword),
    }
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
    fetch_and_prepare(app, db, game_id, source, workno, force_overwrite, cancel)
}

// ---------------------------------------------------------------------------
// 数据库读写 & 冲突比对
// ---------------------------------------------------------------------------

pub fn load_game_metadata(conn: &Connection, game_id: i64) -> AppResult<Option<GameMetadata>> {
    let row = conn
        .query_row(
            "SELECT source, workno, title, work_type, age_category, series_name, maker_name, maker_id,
                    release_date, rating, tags_json, raw_tags_json, creators_json, details_json, changelog_json,
                    cover_url, cover_local, thumb_url, thumb_local, samples_json, videos_json, updated_at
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
                    updated_at: r.get(21)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub fn save_game_metadata(conn: &Connection, meta: &GameMetadata) -> AppResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO game_metadata(
            game_id, source, workno, title, work_type, age_category, series_name, maker_name, maker_id,
            release_date, rating, tags_json, raw_tags_json, creators_json, details_json, changelog_json,
            cover_url, cover_local, thumb_url, thumb_local, samples_json, videos_json, updated_at
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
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
            meta.updated_at,
        ],
    )?;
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
                "作品类型「{value}」不在 DLsite 25 项规范词表内"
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
    let preserved: Vec<String> = meta
        .tags
        .iter()
        .filter(|id| catalog.is_hidden_tag(id))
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
        })
        .collect();
    meta.changelog = patch
        .changelog
        .iter()
        .map(|item| MetadataChangelogItem {
            version: trim_opt(&item.version),
            date: trim_opt(&item.date),
            body: item.body.clone(),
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
    };
    fs::create_dir_all(scanner::extend_path(&dir))?;
    let dest = dir.join(name);
    if dest.exists() {
        let _ = fs::remove_file(scanner::extend_path(&dest));
    }
    fs::copy(scanner::extend_path(source), scanner::extend_path(&dest))?;
    Ok(dest.to_string_lossy().to_string())
}

/// 清理不再被引用的图集文件：详情配图 / 样本图目录，以及根目录下旧的 `cover.*`。
/// 其它目录（videos / thumb / staging）与用户目录外的文件绝不动。
pub fn cleanup_unused_media(repo_id: i64, game_uuid: &str, keep: &HashSet<String>) -> usize {
    let Ok(meta_dir) = game_meta_dir(repo_id, game_uuid) else {
        return 0;
    };
    let mut removed = 0usize;
    // v0.4.0：跨源覆盖时旧视频 / 视频缩略图也要清理，避免磁盘残留
    for sub in [DETAIL_IMAGE_DIR, SAMPLE_IMAGE_DIR, "videos"] {
        let dir = meta_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(scanner::extend_path(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() || keep.contains(&path.to_string_lossy().to_string()) {
                continue;
            }
            if fs::remove_file(scanner::extend_path(&path)).is_ok() {
                removed += 1;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(scanner::extend_path(&meta_dir)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name.starts_with("cover.") || name.starts_with("thumb.")) {
                continue;
            }
            if keep.contains(&path.to_string_lossy().to_string()) {
                continue;
            }
            if fs::remove_file(scanner::extend_path(&path)).is_ok() {
                removed += 1;
            }
        }
    }
    removed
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

    // changelog
    let ch_cmp = if new.changelog.is_empty() {
        FieldCompare::SkipSame
    } else if old.changelog.is_empty() {
        FieldCompare::AutoFill
    } else if old.changelog == new.changelog {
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

// ---------------------------------------------------------------------------
// 媒体下载（先入 .staging/<session_id>/，支持取消）
// ---------------------------------------------------------------------------

fn emit_progress(app: &AppHandle, game_id: i64, stage: &str, done: usize, total: usize) {
    let _ = app.emit(
        "metadata://progress",
        MetadataProgressEvent {
            game_id,
            stage: stage.to_string(),
            done,
            total,
        },
    );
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

fn download_to_file(
    client: &Client,
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> AppResult<bool> {
    if cancel.load(Ordering::SeqCst) {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(scanner::extend_path(parent))?;
    }
    let resp = client
        .get(url)
        .send()
        .map_err(|e| AppError::Network(format!("下载资源失败 ({url}): {e}")))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "下载资源返回 {} ({url})",
            resp.status()
        )));
    }
    let bytes = resp
        .bytes()
        .map_err(|e| AppError::Network(format!("读取资源流失败: {e}")))?;
    if cancel.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let mut f = fs::File::create(scanner::extend_path(dest))?;
    f.write_all(&bytes)?;
    Ok(true)
}

pub fn fetch_and_prepare(
    app: &AppHandle,
    db: &Db,
    game_id: i64,
    source: &str,
    workno: &str,
    force_overwrite: bool,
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

    // ── 按数据源抓取（内置 dlsite / steam / fanza_dl / fanza_mono；v0.4.0 起支持插件 provider）──
    let mut plugin_force_video = false;
    let mut new_meta = match crate::plugins::find_provider(source) {
        Some(_) => {
            let (meta, force) = crate::plugins::fetch_via_plugin(db, game_id, source, workno, &cfg)?
                .ok_or_else(|| AppError::Internal("插件数据源在抓取过程中被禁用".into()))?;
            plugin_force_video = force;
            meta
        }
        None => match source {
            "steam" => fetch_steam_detail(&cfg, game_id, workno)?,
            "fanza_dl" => fetch_fanza_dl_detail(&cfg, game_id, workno)?,
            "fanza_mono" => fetch_fanza_mono_detail(&cfg, game_id, workno)?,
            _ => scrape_dlsite_work(&cfg, game_id, workno)?,
        },
    };

    // 跨主源（dlsite / steam / fanza 三大类之间）必须整条覆盖：前端确认后传 force_overwrite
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
    let need_video_thumbs = need("videos");
    // 通販版带 token 的 .mp4 直链强制下载（防过期），无视「下载视频」开关；
    // v0.4.0：插件 fetch 的 `force_download_video` 同样强制下载。
    let force_videos = fanza_mono_forces_video_download(&new_meta) || plugin_force_video;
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

    let client = build_client(&cfg, 45)?;
    let mut done = 0usize;

    let abort_cleanup = |st_dir: &Path| {
        let _ = fs::remove_dir_all(scanner::extend_path(st_dir));
    };

    // 下载封面
    if need_cover {
        if let Some(url) = &new_meta.cover_url {
            done += 1;
            emit_progress(
                app,
                game_id,
                &format!("正在下载图片 {done} / {total_downloads}"),
                done,
                total_downloads.max(1),
            );
            let ext = ext_from_url(url, "jpg");
            let dest = staging_dir.join(format!("cover.{ext}"));
            match download_to_file(&client, url, &dest, cancel) {
                Ok(true) => new_meta.cover_local = Some(dest.to_string_lossy().to_string()),
                Ok(false) => {
                    abort_cleanup(&staging_dir);
                    return Ok((cancelled_outcome(), None));
                }
                Err(e) => {
                    abort_cleanup(&staging_dir);
                    return Err(e);
                }
            }
        }
    }

    // 下载缩略图
    if need_thumb {
        if let Some(url) = &new_meta.thumb_url {
            done += 1;
            emit_progress(
                app,
                game_id,
                &format!("正在下载图片 {done} / {total_downloads}"),
                done,
                total_downloads.max(1),
            );
            let ext = ext_from_url(url, "jpg");
            let dest = staging_dir.join(format!("thumb.{ext}"));
            match download_to_file(&client, url, &dest, cancel) {
                Ok(true) => new_meta.thumb_local = Some(dest.to_string_lossy().to_string()),
                Ok(false) => {
                    abort_cleanup(&staging_dir);
                    return Ok((cancelled_outcome(), None));
                }
                Err(e) => {
                    abort_cleanup(&staging_dir);
                    return Err(e);
                }
            }
        }
    }

    // 下载样本图
    if need_samples {
        for (i, smp) in new_meta.samples.iter_mut().enumerate() {
            done += 1;
            emit_progress(
                app,
                game_id,
                &format!("正在下载图片 {done} / {total_downloads}"),
                done,
                total_downloads.max(1),
            );
            let ext = ext_from_url(&smp.url, "jpg");
            let dest = staging_dir.join("samples").join(format!("smp_{i}.{ext}"));
            match download_to_file(&client, &smp.url, &dest, cancel) {
                Ok(true) => smp.local_path = Some(dest.to_string_lossy().to_string()),
                Ok(false) => {
                    abort_cleanup(&staging_dir);
                    return Ok((cancelled_outcome(), None));
                }
                Err(_) => {} // 单张样本图失败不阻断整体
            }
        }
    }

    // 下载详情内嵌图（全量本地化）
    if need_details {
        let mut img_idx = 0usize;
        for sec in &mut new_meta.details {
            for im in &mut sec.images {
                done += 1;
                img_idx += 1;
                emit_progress(
                    app,
                    game_id,
                    &format!("正在下载图片 {done} / {total_downloads}"),
                    done,
                    total_downloads.max(1),
                );
                let ext = ext_from_url(&im.url, "jpg");
                let dest = staging_dir
                    .join("detail_images")
                    .join(format!("det_{img_idx}.{ext}"));
                match download_to_file(&client, &im.url, &dest, cancel) {
                    Ok(true) => im.local_path = Some(dest.to_string_lossy().to_string()),
                    Ok(false) => {
                        abort_cleanup(&staging_dir);
                        return Ok((cancelled_outcome(), None));
                    }
                    Err(_) => {}
                }
            }
        }
    }

    // 视频封面缩略图（几十 KB 小图）：不受「下载视频到本地」开关控制，
    // 离线 / 未下视频本体时也能秒出封面；单张失败不阻断整体。
    if need_video_thumbs {
        for (i, vid) in new_meta.videos.iter_mut().enumerate() {
            let Some(thumb_url) = vid.thumb_url.clone() else {
                continue;
            };
            done += 1;
            emit_progress(
                app,
                game_id,
                &format!("正在下载视频封面 {done} / {total_downloads}"),
                done,
                total_downloads.max(1),
            );
            let ext = ext_from_url(&thumb_url, "jpg");
            let dest = staging_dir
                .join("videos")
                .join(format!("pv_{i}_thumb.{ext}"));
            match download_to_file(&client, &thumb_url, &dest, cancel) {
                Ok(true) => vid.thumb_local = Some(dest.to_string_lossy().to_string()),
                Ok(false) => {
                    abort_cleanup(&staging_dir);
                    return Ok((cancelled_outcome(), None));
                }
                Err(_) => {} // 缩略图下载失败不阻断整体
            }
        }
    }

    // 可选下载视频到本地（视频体积可达数十 MB，单独用长超时 client，避免 45s 总超时被掐断）
    if need_videos && !new_meta.videos.is_empty() {
        let video_client = build_client(&cfg, 300)?;
        for (i, vid) in new_meta.videos.iter_mut().enumerate() {
            done += 1;
            emit_progress(
                app,
                game_id,
                &format!("正在下载视频 {done} / {total_downloads}"),
                done,
                total_downloads.max(1),
            );
            let lower = vid.url.to_lowercase();
            if lower.contains(".mp4") || lower.contains(".webm") {
                let ext = ext_from_url(&vid.url, "mp4");
                let dest = staging_dir.join("videos").join(format!("pv_{i}.{ext}"));
                match download_to_file(&video_client, &vid.url, &dest, cancel) {
                    Ok(true) => vid.local_path = Some(dest.to_string_lossy().to_string()),
                    Ok(false) => {
                        abort_cleanup(&staging_dir);
                        return Ok((cancelled_outcome(), None));
                    }
                    Err(_) => {}
                }
            }
        }
    }

    // ── 跨主源整条覆盖：跳过 compare，直接把新元数据写入并清理旧磁盘缓存 ──
    if overwrite {
        let mut final_meta = new_meta.clone();
        for key in ["cover", "thumb", "samples", "details", "videos"] {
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

/// 数据源 → 主源（跨源覆盖判定用：`dlsite` / `steam` / `fanza` 三大类）
/// 跨源覆盖判断用的「主源」：内置 `steam` / `fanza*` / `dlsite`（含 `manual`）；
/// v0.4.0 起插件 provider / 子源 → 其主 provider id（规格 §3.3）。
pub fn main_source(source: &str) -> String {
    match source {
        "steam" => "steam".to_string(),
        "dlsite" | "manual" => "dlsite".to_string(),
        s if s.starts_with("fanza") => "fanza".to_string(),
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
        "changelog" => target.changelog = new_meta.changelog.clone(),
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
        "rating" => "精确评分",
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
    fn test_is_dlsite_workno() {
        assert_eq!(is_dlsite_workno("rj01452332"), Some("RJ01452332".into()));
        assert_eq!(is_dlsite_workno("  VJ011095 "), Some("VJ011095".into()));
        assert_eq!(is_dlsite_workno("TinkerBell"), None);
    }

    #[test]
    fn test_unpack_nuxt_devalue() {
        let raw = r#"[["ShallowReactive",1],{"data":2},["ShallowReactive",3],{"title":4,"introductions":5},"测试标题",[6],{"title":7,"body":8},"世界观",[9],{"intro":10,"image_info":11},"第一行<br />第二行",{"url":12},"//img.dlsite.jp/modpub/images2/parts/test.jpg"]"#;
        let v = unpack_nuxt_devalue(raw).expect("devalue should unpack");
        let (details, _, _) = extract_nuxt_rich_content(&format!(
            r#"<html><script id="__NUXT_DATA__">{raw}</script></html>"#
        ));
        assert!(v.is_object());
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].heading.as_deref(), Some("世界观"));
        assert_eq!(details[0].body, "第一行\n第二行");
        assert_eq!(details[0].images.len(), 1);
        assert_eq!(
            details[0].images[0].url,
            "https://img.dlsite.jp/modpub/images2/parts/test.jpg"
        );
    }

    #[test]
    fn test_compare_metadata_rules() {
        let old = GameMetadata {
            game_id: 1,
            source: "dlsite".into(),
            workno: Some("RJ01452332".into()),
            title: Some("旧标题".into()),
            maker_name: None,
            tags: vec!["RPG".into()],
            ..Default::default()
        };
        let new = GameMetadata {
            game_id: 1,
            source: "dlsite".into(),
            workno: Some("RJ01452332".into()), // 相同 -> SkipSame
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
            source: "dlsite".into(),
            videos: vec![vid("https://file.chobit.cc/a/x.mp4")],
            ..Default::default()
        };
        let new = GameMetadata {
            game_id: 1,
            source: "dlsite".into(),
            videos: vec![vid("https://file.chobit.cc/a/x.mp4")],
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
        let legacy = r#"[{"url":"https://file.chobit.cc/a/x.mp4","local_path":null,"title":"PV"}]"#;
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
            source: "dlsite".into(),
            videos,
            ..Default::default()
        };
        let url = "https://file.chobit.cc/a/x.mp4";
        let thumb = "https://file.chobit.cc/a/x_thumb.jpg";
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
        let new = mk(vec![vid(url, Some("https://file.chobit.cc/a/x_thumb2.jpg"), None)]);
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
            source: "dlsite".into(),
            videos: vec![MetadataVideoAsset {
                url: "https://file.chobit.cc/a/x.mp4".into(),
                local_path: Some(old_video.to_string_lossy().to_string()),
                title: None,
                thumb_url: None,
                thumb_local: None,
            }],
            ..Default::default()
        };
        let new_meta = GameMetadata {
            game_id: 1,
            source: "dlsite".into(),
            videos: vec![MetadataVideoAsset {
                url: "https://file.chobit.cc/a/x.mp4".into(),
                local_path: None, // 关闭开关后新数据没有本地视频
                title: Some("PV".into()),
                thumb_url: Some("https://file.chobit.cc/a/x_thumb.jpg".into()),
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

    #[test]
    fn test_parse_chobit_embed_media_thumb_sources() {
        // 1) meta[itemprop="thumbnailUrl"] 优先（无裁切原图），胜过 data-poster
        let html = r#"<html><head><meta itemprop="thumbnailUrl" content="https://file.chobit.cc/a/thumb_meta.jpg"></head><body>
        <div class="video-js" data-poster="https://file.chobit.cc/a/thumb_poster.jpg">
        <video><source src="https://file.chobit.cc/a/x.mp4" type="video/mp4"></video></div>
        </body></html>"#;
        let (url, thumb) = parse_chobit_embed_media(html).expect("video + thumb");
        assert_eq!(url, "https://file.chobit.cc/a/x.mp4");
        assert_eq!(thumb.as_deref(), Some("https://file.chobit.cc/a/thumb_meta.jpg"));

        // 2) 无 meta 时取 video.js 容器 data-poster
        let html = r#"<div class="video-js" data-poster="https://file.chobit.cc/a/p.jpg">
        <video><source src="//file.chobit.cc/a/x.mp4" type="video/mp4"></video></div>"#;
        let (_, thumb) = parse_chobit_embed_media(html).unwrap();
        assert_eq!(thumb.as_deref(), Some("https://file.chobit.cc/a/p.jpg"));

        // 3) 再退到原生 video 的 data-poster，站内相对路径补全 chobit.cc
        let html = r#"<video data-poster="/contents/a/p2.jpg"><source src="https://file.chobit.cc/a/x.mp4" type="video/mp4"></video>"#;
        let (_, thumb) = parse_chobit_embed_media(html).unwrap();
        assert_eq!(thumb.as_deref(), Some("https://chobit.cc/contents/a/p2.jpg"));

        // 4) 无任何封面：视频直链仍可用，thumb 为 None（前端走首帧兜底）
        let html = r#"<video><source src="https://file.chobit.cc/a/x.mp4" type="video/mp4"></video>"#;
        let (url, thumb) = parse_chobit_embed_media(html).unwrap();
        assert_eq!(url, "https://file.chobit.cc/a/x.mp4");
        assert!(thumb.is_none());

        // 5) 没有视频 → 整体 None
        assert!(parse_chobit_embed_media("<div>没有试看内容</div>").is_none());
    }

    #[test]
    fn test_extract_videos_from_val_reads_thumb_fields() {
        let raw: Value = serde_json::from_str(
            r#"{"movies":[
                {"url":"https://cdn.example.com/a.mp4","title":"PV1","thumbnail":"//cdn.example.com/a.jpg"},
                {"url":"https://cdn.example.com/b.mp4","poster":"https://cdn.example.com/b.jpg"},
                {"url":"https://cdn.example.com/c.mp4"},
                {"url":"https://cdn.example.com/a.mp4","thumb":"https://cdn.example.com/a2.jpg"}
            ]}"#,
        )
        .unwrap();
        let mut videos: Vec<MetadataVideoAsset> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        extract_videos_from_val(&raw["movies"], &mut videos, &mut seen);

        assert_eq!(videos.len(), 3);
        assert_eq!(
            videos[0].thumb_url.as_deref(),
            Some("https://cdn.example.com/a.jpg")
        );
        assert_eq!(
            videos[1].thumb_url.as_deref(),
            Some("https://cdn.example.com/b.jpg")
        );
        assert_eq!(videos[2].thumb_url, None);
        // 重复命中的同 URL 不新增条目，但会补填缺失封面
        assert_eq!(videos.len(), 3);
    }

    #[test]
    fn test_parse_chobit_embed_html_picks_highest_height() {
        // 真实形态：低画質 360p / 中画質 480p（data-default 为 HTML 实体编码）/ 720p
        let html = r#"<html><body><video id="v">
<source src="https://file.chobit.cc/contents/a/x_360.mp4" type="video/mp4" data-res="低画質 (360p)" data-width="254" data-height="360">
<source src="https://file.chobit.cc/contents/a/x_480.mp4" type="video/mp4" data-width="340" data-height="480" data-default=&quot;true&quot;>
<source src="https://file.chobit.cc/contents/a/x_720.mp4" type="video/mp4" data-width="1280" data-height="720">
</video></body></html>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/contents/a/x_720.mp4")
        );
    }

    #[test]
    fn test_parse_chobit_embed_html_prefers_default_on_tie() {
        // 同画质：带 data-default 的优先（实体编码的 &quot;true&quot; 也要被识别）
        let html = r#"<video>
<source src="https://file.chobit.cc/a/plain.mp4" type="video/mp4" data-height="480">
<source src="https://file.chobit.cc/a/default.mp4" type="video/mp4" data-height="480" data-default=&quot;true&quot;>
</video>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/a/default.mp4")
        );
        // 均无 data-height 时同样优先 data-default
        let html = r#"<video>
<source src="https://file.chobit.cc/a/first.mp4" type="video/mp4">
<source src="https://file.chobit.cc/a/second.mp4" type="video/mp4" data-default="true">
</video>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/a/second.mp4")
        );
    }

    #[test]
    fn test_parse_chobit_embed_html_fallbacks() {
        // 无 data-height 且无 data-default → 取第一条有效 source
        let html = r#"<video><source src="https://file.chobit.cc/a/first.mp4" type="video/mp4"><source src="https://file.chobit.cc/a/second.mp4" type="video/mp4"></video>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/a/first.mp4")
        );
        // 站内相对路径补全为 https://chobit.cc/...
        let html = r#"<video><source src="/contents/a/rel.mp4" type="video/mp4"></video>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://chobit.cc/contents/a/rel.mp4")
        );
        // 协议相对 // → 补 https:
        let html = r#"<video><source src="//file.chobit.cc/a/p.mp4" type="video/mp4"></video>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/a/p.mp4")
        );
    }

    #[test]
    fn test_parse_chobit_embed_html_meta_fallback() {
        let html = r#"<html><head><meta itemprop="contentUrl" content="https://file.chobit.cc/a/meta.mp4"></head><body></body></html>"#;
        assert_eq!(
            parse_chobit_embed_html(html).as_deref(),
            Some("https://file.chobit.cc/a/meta.mp4")
        );
    }

    #[test]
    fn test_parse_chobit_embed_html_no_video() {
        // 音声作品只有音频 source：不得被当作视频
        let html = r#"<video><source src="https://file.chobit.cc/a/x.mp3" type="audio/mpeg"></video>"#;
        assert_eq!(parse_chobit_embed_html(html), None);
        let html = r#"<html><body><p>没有试看内容</p><video></video></body></html>"#;
        assert_eq!(parse_chobit_embed_html(html), None);
    }

    #[test]
    fn test_is_chobit_embed_url() {
        assert!(is_chobit_embed_url(
            "https://chobit.cc/embed/3fbm9/7002hop1?dlsite=1"
        ));
        assert!(is_chobit_embed_url("https://www.chobit.cc/embed/abc"));
        assert!(is_chobit_embed_url("https://chobit.cc:443/embed/abc"));
        assert!(!is_chobit_embed_url("http://chobit.cc/embed/abc")); // 必须 https
        assert!(!is_chobit_embed_url("https://chobit.cc.evil.com/embed/abc"));
        assert!(!is_chobit_embed_url("https://notchobit.cc/embed/abc"));
    }

    #[test]
    fn test_parse_fsr_search_html() {
        let html = r##"
        <table class="n_worklist">
          <tr>
            <td><div data-product_id="RJ01452332"></div><img :src="is_show ? '//img.dlsite.jp/a.jpg' : ''" /></td>
            <td><div class="work_name"><a href="#">星穹边境</a></div><div class="maker_name"><a href="#">月夜鸦</a></div><div class="work_text">简介文本</div></td>
          </tr>
        </table>"##;
        let items = parse_fsr_search_html(html);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].workno, "RJ01452332");
        assert_eq!(items[0].title, "星穹边境");
        assert_eq!(items[0].thumb_url.as_deref(), Some("https://img.dlsite.jp/a.jpg"));
    }

    #[test]
    fn test_parse_revisions_json() {
        let raw: Value = serde_json::from_str(
            r#"{"success":true,"list":[{"release_date":"2026年01月31日","content_update_type":["内容追加"],"info":"Ver1.10:シーン追加(+9シーン)"},{"release_date":"2025年12月15日","content_update_type":["誤字脱字修正","不具合修正"],"info":"誤字修正<br />進行不能修正"}]}"#,
        )
        .unwrap();
        let items = parse_revisions_json(&raw);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].date.as_deref(), Some("2026年01月31日"));
        assert_eq!(items[0].version.as_deref(), Some("内容追加"));
        assert_eq!(items[0].body, "Ver1.10:シーン追加(+9シーン)");
        assert_eq!(items[1].version.as_deref(), Some("誤字脱字修正 / 不具合修正"));
        assert_eq!(items[1].body, "誤字修正\n進行不能修正");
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
                 VALUES(?1, 'RJ00000001', 'standard', '扫描名', 'RJ00000001', 0, 'ok', 'now', 'now')",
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
                    tags: vec!["326".into()],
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
            tags: vec!["326".into(), "999".into(), "精神支配".into(), "脏标签".into()],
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
        assert_eq!(meta.tags, vec!["326"], "非法 id / 别名应归一化或丢弃");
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
                    tags: vec!["326".into(), "053".into(), "651".into()],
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
            tags: vec!["326".into(), "053".into(), "健全".into()],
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
        assert_eq!(meta.tags, vec!["326"], "extra 词条不应作为新标签落库");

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
            workno: Some("RJ00000002".into()),
            work_type: Some("冒险".into()),
            age_category: Some("全年龄".into()),
            tags: vec!["326".into(), "洗脑".into(), "精神支配".into(), "".into()],
            details: vec![MetadataDetailSection {
                heading: Some("■あらすじ".into()),
                body: "正文".into(),
                images: vec![MetadataImageAsset {
                    url: String::new(),
                    local_path: Some("C:/meta/x.png".into()),
                }],
            }],
            changelog: vec![MetadataChangelogItem {
                version: Some("Ver1.1".into()),
                date: Some("2026-01-31".into()),
                body: "追加".into(),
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
        assert_eq!(meta.workno.as_deref(), Some("RJ00000002"));
        // v0.4.0：标签统一归一化为 DLsite genre_id（旧中文名 / 合规别名可转换，重复与空值去掉）
        assert_eq!(meta.tags, vec!["326".to_string()]);
        assert!(meta.raw_tags.is_empty(), "DLsite 手动补丁不带原始标签");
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
        assert_eq!(code.as_deref(), Some("RJ00000002"));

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
                    url: "https://img.dlsite.jp/x.jpg".into(),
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
        assert_eq!(loaded.samples[1].url, "https://img.dlsite.jp/x.jpg");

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
        assert_eq!(is_steam_appid("RJ01452332"), None);
        assert_eq!(is_steam_appid("123"), None, "3 位数字不算 AppID");
        assert_eq!(is_steam_appid(""), None);
    }

    #[test]
    fn test_parse_steam_store_html() {
        let page = parse_steam_store_html(STEAM_STORE_HTML);
        assert_eq!(page.tags.len(), 7);
        assert_eq!(page.tags[0], (21, "冒险".to_string()));
        assert_eq!(page.tags[5], (9130, "动漫色情".to_string()));
        assert_eq!(page.rating, Some(3.75), "75% 好评率 → 3.75 分");
    }

    #[test]
    fn test_steam_rating_both_locales() {
        let zh = r#"<span data-tooltip-html="此游戏的 16 篇用户评测中有 75% 为好评。"></span>"#;
        assert_eq!(parse_steam_store_html(zh).rating, Some(3.75));
        let en = r#"<span data-tooltip-html="84% of the 625 user reviews for this game are positive."></span>"#;
        assert_eq!(parse_steam_store_html(en).rating, Some(4.2));
        // 无 tooltip / 无百分号 → 无评分
        assert_eq!(parse_steam_store_html("<div>无评测</div>").rating, None);
    }

    #[test]
    fn test_parse_steam_detailed_description() {
        let sections = parse_steam_detailed_description(
            "<h2>故事</h2><p>正文内容</p><img src=\"https://cdn/a.jpg\"><img src=\"data:image/png;base64,x\">",
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].heading.as_deref(), Some("作品介绍"));
        assert!(sections[0].body.contains("正文内容"));
        assert_eq!(sections[0].images.len(), 1, "data: 内联图应被丢弃");
        assert_eq!(sections[0].images[0].url, "https://cdn/a.jpg");
        assert!(parse_steam_detailed_description("   ").is_empty());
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
        assert_eq!(meta.age_category.as_deref(), Some("R18"), "色情内容/动漫色情标签 → R18");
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
        assert_eq!(mk("[]", "12095:色情内容").age_category.as_deref(), Some("R18"));
        assert_eq!(mk("[1]", "").age_category.as_deref(), Some("R15"));
        assert_eq!(mk("[]", "6650:裸露").age_category.as_deref(), Some("R15"));
        assert_eq!(mk("[]", "").age_category.as_deref(), Some("全年龄"));
    }

    // -----------------------------------------------------------------------
    // v0.4.0：FANZA 双商城解析（内联夹具，取自 _local 真实页面裁剪）
    // -----------------------------------------------------------------------

    const FANZA_DL_HTML: &str = r#"
<h1>Role player:小粥姉妹の粘膜ポトレ ぐりぐちゃLIVE！</h1>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"Product","name":"Role player:小粥姉妹の粘膜ポトレ ぐりぐちゃLIVE！","image":"https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126pl.jpg","description":"2025/11/10　以下更新内容にて、製品データの差し替えを行いました。","aggregateRating":{"@type":"AggregateRating","ratingValue":4.8,"ratingCount":139,"bestRating":5,"worstRating":1,"reviewCount":60}}</script>
<div class="contentsDetailTop__tableRow"><div>ブランド</div><div>あかべぇそふとつぅ</div></div>
<div class="contentsDetailBottom__tableRow"><div>原画</div><div>浅海朝美</div></div>
<div class="contentsDetailBottom__tableRow"><div>シナリオ</div><div>泰良則充</div></div>
<div class="contentsDetailBottom__tableRow"><div>声優</div><div>葵時緒</div><div>蒼乃むすび</div></div>
<div class="contentsDetailBottom__tableRow"><div>ゲームジャンル</div><div>ADV</div></div>
<div class="contentsDetailBottom__tableRow"><div>シリーズ</div><div>Role player</div></div>
<div class="contentsDetailBottom__tableRow"><div>ダウンロード版配信開始日</div><div>2021/06/25 00:00</div></div>
<div class="contentsDetailBottom__tableRow"><div>ジャンル</div><div><a href="https://dlsoft.dmm.co.jp/list/?keyword=7037">巨乳</a><a href="https://dlsoft.dmm.co.jp/list/?keyword=7041">姉・妹</a><a href="https://dlsoft.dmm.co.jp/list/?keyword=7267">セット商品</a></div></div>
<div class="sample-video" data-sample-src="https://contents.movie-api.games.dmm.com/movies/a/ak/akbs_0126/akbs_0126.m3u8" data-sample-poster="https://contents.movie-api.games.dmm.com/movies/a/ak/akbs_0126/akbs_0126-thumb.0000001.jpg"></div>
<img src="https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126jp-001.jpg">
<img src="https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126jp-002.jpg">
<img src="https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126js-001.jpg">
"#;

    const FANZA_MONO_HTML: &str = r#"
<h1>Role player:小粥姉妹の粘膜ポトレ ぐりぐちゃLIVE！ 通常版</h1>
<table class="mg-b20">
<tr><td>発売日：</td><td>2021/06/25</td></tr>
<tr><td>メディア：</td><td>DVD-ROM</td></tr>
<tr><td>シリーズ：</td><td>----</td></tr>
<tr><td>ブランド：</td><td>あかべぇそふとつぅ</td></tr>
<tr><td>ゲームジャンル：</td><td>破廉恥BODYのレイヤー姉妹とロールプレイHするアドベンチャー</td></tr>
<tr><td>原画：</td><td>浅海朝美</td></tr>
<tr><td>シナリオ：</td><td>泰良則充</td></tr>
<tr><td>ボイス：</td><td>あり</td></tr>
<tr><td>品番：</td><td>1194aka0050</td></tr>
</table>
<div class="mg-b20 lh4">性欲が溶け合うえっちな粘膜ロール</div>
<a href="https://www.dmm.co.jp/mono/pcgame/-/list/=/article=keyword/id=30057/">巨乳</a>
<a href="https://www.dmm.co.jp/mono/pcgame/-/list/=/article=keyword/id=30092/">寝取り・寝取られ</a>
<a href="https://www.dmm.co.jp/mono/pcgame/-/list/=/article=keyword/id=30033/">孕ませ</a>
<a href="https://www.dmm.co.jp/mono/pcgame/-/list/=/article=keyword/id=30154/">セット商品</a>
<div id="sample-image-block">
  <img src="https://pics.dmm.co.jp/digital/pcgame/1194aka0050/1194aka0050ps.jpg">
  <img src="https://pics.dmm.co.jp/digital/pcgame/1194aka0050/1194aka0052js-001.jpg">
  <img src="https://pics.dmm.co.jp/digital/pcgame/1194aka0050/1194aka0052js-002.jpg">
</div>
<a class="sample-video" href="javascript:void(0);" onclick="gaEventVideoStart('{&quot;video_provider&quot;:&quot;dmm&quot;,&quot;video_url&quot;:&quot;https:\/\/tencc3001.dmm.co.jp\/pv\/token\/1194aka0050_t_mhb_w.mp4&quot;,&quot;video_start_method&quot;:&quot;auto&quot;}','{&quot;via_info&quot;:&quot;sample&quot;}')">サンプル動画</a>
"#;

    #[test]
    fn test_parse_fanza_dl_detail() {
        let detail = parse_fanza_dl_detail(FANZA_DL_HTML);
        assert_eq!(detail.title, "Role player:小粥姉妹の粘膜ポトレ ぐりぐちゃLIVE！");
        assert_eq!(
            detail.cover_url.as_deref(),
            Some("https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126pl.jpg")
        );
        assert_eq!(detail.rating, Some(4.8));
        assert_eq!(detail.brand.as_deref(), Some("あかべぇそふとつぅ"));
        assert_eq!(detail.series.as_deref(), Some("Role player"));
        assert_eq!(detail.illust, vec!["浅海朝美"]);
        assert_eq!(detail.scenario, vec!["泰良則充"]);
        assert_eq!(detail.voice, vec!["葵時緒", "蒼乃むすび"]);
        assert_eq!(detail.release_date.as_deref(), Some("2021/06/25"));
        assert_eq!(detail.genre.as_deref(), Some("ADV"));
        assert!(detail.description.as_deref().unwrap_or("").contains("差し替え"));
        // 标签：3 项（含噪声 7267）
        assert_eq!(detail.tags.len(), 3);
        assert_eq!(detail.tags[0], ("7037".to_string(), "巨乳".to_string()));
        // 样本图：jp- 优先，js- 被排除
        assert_eq!(
            detail.samples,
            vec![
                "https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126jp-001.jpg".to_string(),
                "https://pics.dmm.co.jp/digital/pcgame/akbs_0126/akbs_0126jp-002.jpg".to_string(),
            ]
        );
        // 视频：m3u8 + poster
        assert!(detail
            .video_url
            .as_deref()
            .unwrap_or("")
            .ends_with("akbs_0126.m3u8"));
        assert!(detail
            .video_poster
            .as_deref()
            .unwrap_or("")
            .ends_with("akbs_0126-thumb.0000001.jpg"));
    }

    #[test]
    fn test_build_fanza_dl_metadata() {
        let detail = parse_fanza_dl_detail(FANZA_DL_HTML);
        let meta = build_fanza_dl_metadata(1, "akbs_0126", &detail);
        assert_eq!(meta.source, "fanza_dl");
        assert_eq!(meta.workno.as_deref(), Some("akbs_0126"));
        assert_eq!(meta.work_type.as_deref(), Some("冒险"), "ゲームジャンル ADV → 冒险");
        assert_eq!(meta.age_category.as_deref(), Some("R18"));
        assert_eq!(meta.rating, Some(4.8));
        assert_eq!(meta.maker_name.as_deref(), Some("あかべぇそふとつぅ"));
        assert_eq!(meta.series_name.as_deref(), Some("Role player"));
        // 7037 → 182；7041 → 220+212（一对多）；7267 噪声忽略
        assert_eq!(meta.tags, vec!["182", "220", "212"]);
        assert!(meta.raw_tags.is_empty(), "DL 版噪声标签不进 raw_tags");
        // 视频：HLS 不下载
        assert_eq!(meta.videos.len(), 1);
        assert!(meta.videos[0].url.ends_with(".m3u8"));
        assert!(meta.videos[0].local_path.is_none());
        assert!(meta.videos[0].thumb_url.is_some());
        // 样本图 2 张
        assert_eq!(meta.samples.len(), 2);
        // 声优两人
        assert_eq!(meta.creators.voice_by, vec!["葵時緒", "蒼乃むすび"]);
        assert_eq!(
            meta.details.first().map(|d| d.body.as_str()),
            detail.description.as_deref()
        );
    }

    #[test]
    fn test_parse_fanza_mono_detail() {
        let detail = parse_fanza_mono_detail(FANZA_MONO_HTML);
        assert_eq!(
            detail.title,
            "Role player:小粥姉妹の粘膜ポトレ ぐりぐちゃLIVE！ 通常版"
        );
        assert_eq!(detail.brand.as_deref(), Some("あかべぇそふとつぅ"));
        assert_eq!(detail.series.as_deref(), Some("----"));
        assert_eq!(detail.release_date.as_deref(), Some("2021/06/25"));
        assert!(
            detail.genre.as_deref().unwrap_or("").contains("アドベンチャー"),
            "通販ゲームジャンル为长句: {:?}",
            detail.genre
        );
        assert!(detail
            .description
            .as_deref()
            .unwrap_or("")
            .contains("性欲が溶け合う"));
        // 标签 4 项（含噪声 30154）
        assert_eq!(detail.tags.len(), 4);
        // 封面 = 第一张 ps.jpg，样本 = 其余
        assert_eq!(
            detail.cover_url.as_deref(),
            Some("https://pics.dmm.co.jp/digital/pcgame/1194aka0050/1194aka0050ps.jpg")
        );
        assert_eq!(detail.samples.len(), 2);
        // 视频：带 token 的 mp4 直链（从 gaEventVideoStart 的 JSON 里解出）
        assert_eq!(
            detail.video_url.as_deref(),
            Some("https://tencc3001.dmm.co.jp/pv/token/1194aka0050_t_mhb_w.mp4")
        );
        // 声优名单在通販页缺省（只有 ボイス：あり）
        assert!(detail.voice.is_empty());
    }

    #[test]
    fn test_build_fanza_mono_metadata() {
        let detail = parse_fanza_mono_detail(FANZA_MONO_HTML);
        let meta = build_fanza_mono_metadata(1, "1194aka0050", &detail);
        assert_eq!(meta.source, "fanza_mono");
        assert_eq!(meta.work_type.as_deref(), Some("冒险"), "长句含アドベンチャー");
        assert_eq!(meta.age_category.as_deref(), Some("R18"));
        assert!(meta.series_name.is_none(), "シリーズ=---- 应被过滤");
        // 30057 → 182；30092 → 048+302；30033 → 129；30154 噪声忽略
        assert_eq!(meta.tags, vec!["182", "048", "302", "129"]);
        assert!(meta.raw_tags.is_empty());
        // 通販 mp4 → 强制下载判定
        assert_eq!(meta.videos.len(), 1);
        assert!(meta.videos[0].url.contains(".mp4"));
        assert!(meta.videos[0].local_path.is_none(), "本地下载由抓取管线负责");
        assert!(
            fanza_mono_forces_video_download(&meta),
            "通販 mp4 应强制下载（忽略下载视频开关）"
        );
        // DL 版不强制下载
        let dl_detail = parse_fanza_dl_detail(FANZA_DL_HTML);
        let dl_meta = build_fanza_dl_metadata(1, "akbs_0126", &dl_detail);
        assert!(!fanza_mono_forces_video_download(&dl_meta));
    }

    #[test]
    fn test_is_fanza_cid() {
        assert_eq!(is_fanza_cid("akbs_0126").as_deref(), Some("akbs_0126"));
        assert_eq!(is_fanza_cid("1194aka0050").as_deref(), Some("1194aka0050"));
        assert_eq!(is_fanza_cid(" akbs_0126 ").as_deref(), Some("akbs_0126"));
        assert_eq!(is_fanza_cid("akbs"), None, "纯字母视为关键词");
        assert_eq!(is_fanza_cid("12345"), None, "纯数字视为关键词");
        assert_eq!(is_fanza_cid("a1"), None, "过短");
        assert_eq!(is_fanza_cid(""), None);
    }

    #[test]
    fn test_fanza_detail_kind_from_url() {
        assert_eq!(
            fanza_detail_kind_from_url("https://dlsoft.dmm.co.jp/detail/akbs_0126/"),
            Some((FanzaKind::Dl, "akbs_0126".to_string()))
        );
        assert_eq!(
            fanza_detail_kind_from_url(
                "https://www.dmm.co.jp/mono/pcgame/-/detail/=/cid=1194aka0050/"
            ),
            Some((FanzaKind::Mono, "1194aka0050".to_string()))
        );
        assert_eq!(fanza_detail_kind_from_url("akbs_0126"), None);
        assert_eq!(fanza_detail_kind_from_url("小粥姉妹"), None);
    }

    #[test]
    fn test_parse_fanza_searches() {
        let dl_html = r#"
<ul>
<li class="productListItem"><a href="https://dlsoft.dmm.co.jp/detail/akbs_0126/" title="Role player"><img src="https://pics.dmm.co.jp/x.jpg" alt="Role player"></a></li>
<li class="productListItem"><a href="https://dlsoft.dmm.co.jp/detail/akbs_9999/"><img src="https://pics.dmm.co.jp/y.jpg" alt="別作品"></a></li>
</ul>"#;
        let dl_items = parse_fanza_dl_search(dl_html);
        assert_eq!(dl_items.len(), 2);
        assert_eq!(dl_items[0].workno, "akbs_0126");
        assert_eq!(dl_items[0].title, "Role player");
        assert_eq!(dl_items[0].source, "fanza_dl");

        let mono_html = r#"
<div id="list"><ul>
<li><a href="https://www.dmm.co.jp/mono/pcgame/-/detail/=/cid=1194aka0050/"><img src="https://pics.dmm.co.jp/z.jpg" alt="通常版"></a></li>
</ul></div>"#;
        let mono_items = parse_fanza_mono_search(mono_html);
        assert_eq!(mono_items.len(), 1);
        assert_eq!(mono_items[0].workno, "1194aka0050");
        assert_eq!(mono_items[0].title, "通常版");
        assert_eq!(mono_items[0].source, "fanza_mono");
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
        assert_eq!(clean_folder_name("（同人）淫妖蟲 v2.0.1"), "淫妖蟲");
        assert_eq!(clean_folder_name("【RJ01452332】月夜鴉"), "月夜鴉");
        assert_eq!(clean_folder_name("Loop Queen"), "Loop Queen");
    }

    #[test]
    fn test_main_source_mapping() {
        assert_eq!(main_source("dlsite"), "dlsite");
        assert_eq!(main_source("steam"), "steam");
        assert_eq!(main_source("fanza_dl"), "fanza");
        assert_eq!(main_source("fanza_mono"), "fanza");
        assert_eq!(main_source("manual"), "dlsite");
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

        // 目录名含 DLsite 编号
        set_rel("RJ01452332");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source.as_deref(), Some("dlsite"));
        assert_eq!(hint.query, "RJ01452332");
        assert!(hint.auto_search);

        // ST 编号 → Steam
        set_rel("ST4419990");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source.as_deref(), Some("steam"));
        assert_eq!(hint.query, "4419990");
        assert!(hint.auto_search);

        // CID_ → FANZA
        set_rel("CID_akbs_0126");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source.as_deref(), Some("fanza"));
        assert_eq!(hint.query, "akbs_0126");
        assert!(hint.auto_search);

        // 无编号 → 清洗目录名
        set_rel("[汉化] 勇者伊尔米娜英雄传0 v1.0 [2G]");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(hint.suggested_source, None);
        assert_eq!(hint.query, "勇者伊尔米娜英雄传0");
        assert!(!hint.auto_search);

        // steam_appid.txt 优先于目录名编号
        let game_dir = dir.join("RJ01452332");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(game_dir.join("steam_appid.txt"), "4419990\n").unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE repositories SET relative_root=?1 WHERE id=1",
                params![dir.to_string_lossy().to_string()],
            )?;
            Ok(())
        })
        .unwrap();
        set_rel("RJ01452332");
        let hint = detect_game_search_hint(&db, game_id).unwrap();
        assert_eq!(
            hint.suggested_source.as_deref(),
            Some("steam"),
            "steam_appid.txt 应优先于目录名编号"
        );
        assert_eq!(hint.query, "4419990");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
