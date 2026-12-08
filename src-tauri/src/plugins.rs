//! v0.4.0 扩展插槽引擎（Phase B）：`SakuPlugin/` 扫描、词表/映射合并、Python 短进程 JSON CLI 执行器。
//!
//! 协议见规格 §3.2 / §3.3：
//! - 目录：`<SakuMeta 同级>/SakuPlugin/<dir>/plugin.json`，仅一级子目录，忽略 `.` / `_` 前缀
//! - 清单：`schema_version` / `id` / `name` / `version` / `description` / `capabilities` / `settings_schema`
//! - CLI：`<python> [-3] -X utf8 <script> [args]`，stdin 1 行 JSON，stdout 末行 JSON，stderr 日志
//! - 状态：`settings` 表 `plugin_enabled_<id>`（首次扫描默认 `"1"`）/ `plugin_config_<id>` / `plugin_python_path`

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::catalog::{
    mapped_targets, set_active_catalog, set_dynamic_mappings, Genre, TagMappingEntry,
};
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::metadata::saku_meta_root;
use crate::models::{GameMetadata, MetadataSearchItem, NetworkConfig, SearchHint};

/// 插件清单协议版本（`plugin.json` 的 `schema_version`）。
pub const SCHEMA_VERSION: u32 = 1;
/// `search` 调用超时（规格 §3.3）。
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(25);
/// `fetch` 调用超时（规格 §3.3）。
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(40);

// ---------------------------------------------------------------------------
// plugin.json 清单结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubSourceDef {
    pub id: String,
    #[serde(default)]
    pub badge: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderEntry {
    pub script: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderDef {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub sub_sources: Vec<SubSourceDef>,
    #[serde(default)]
    pub url_patterns: Vec<String>,
    #[serde(default)]
    pub id_patterns: Vec<String>,
    pub entry: ProviderEntry,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogCapability {
    #[serde(default)]
    pub badge: String,
    pub tags_file: String,
    #[serde(default)]
    pub mappings_file: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub catalog: Option<CatalogCapability>,
    #[serde(default)]
    pub providers: Vec<ProviderDef>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginSettingDef {
    pub key: String,
    pub label: String,
    /// `text` | `password` | `boolean`
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub default: Value,
    #[serde(default)]
    pub placeholder: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default)]
    pub settings_schema: Vec<PluginSettingDef>,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// 插件 `catalog_tags.json` 的单条词条（规格 §3.2）。
#[derive(Debug, Clone, Deserialize)]
struct PluginTag {
    id: String,
    name: String,
    #[serde(default)]
    category: String,
    #[serde(default = "default_scope")]
    scope: String,
    #[serde(default)]
    aliases: Vec<String>,
}

fn default_scope() -> String {
    "core".to_string()
}

// ---------------------------------------------------------------------------
// 运行期注册表
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ActivePlugin {
    id: String,
    name: String,
    dir: PathBuf,
    manifest: PluginManifest,
    enabled: bool,
}

#[derive(Debug, Clone)]
struct ActiveProvider {
    plugin_id: String,
    plugin_name: String,
    dir: PathBuf,
    provider: ProviderDef,
}

#[derive(Debug, Clone, Default)]
struct Registry {
    plugins: Vec<ActivePlugin>,
    providers: Vec<ActiveProvider>,
}

fn registry() -> &'static RwLock<Registry> {
    static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Registry::default()))
}

fn snapshot_registry() -> Registry {
    registry()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// 插件根目录：与 `SakuMeta` 同级（规格 §1.2）。
pub fn plugin_root() -> AppResult<PathBuf> {
    let meta = saku_meta_root()?;
    Ok(meta
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or(meta)
        .join("SakuPlugin"))
}

// ---------------------------------------------------------------------------
// 运行期日志缓存（内存；重启即清空）
// ---------------------------------------------------------------------------

fn logs() -> &'static RwLock<HashMap<String, String>> {
    static LOGS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    LOGS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn record_log(plugin_id: &str, text: String) {
    if let Ok(mut guard) = logs().write() {
        let entry = guard.entry(plugin_id.to_string()).or_default();
        if !entry.is_empty() {
            entry.push('\n');
        }
        entry.push_str(&text);
        if entry.len() > 16 * 1024 {
            let cut = entry.len() - 16 * 1024;
            let boundary = entry[cut..].find('\n').map(|i| cut + i + 1).unwrap_or(cut);
            entry.drain(..boundary);
        }
    }
}

/// 插件最近一次执行的日志（stderr + 状态行）。
pub fn last_log(plugin_id: &str) -> Option<String> {
    logs()
        .read()
        .ok()
        .and_then(|guard| guard.get(plugin_id).cloned())
}

// ---------------------------------------------------------------------------
// 前端 DTO
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub dir: String,
    pub enabled: bool,
    pub error: Option<String>,
    pub catalog: Option<CatalogInfo>,
    pub providers: Vec<ProviderInfo>,
    pub settings_schema: Vec<PluginSettingDef>,
    /// 插件私有配置（`plugin_config_<id>`，未设置时为空对象；前端以 `settings_schema.default` 兜底）
    pub config: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogInfo {
    pub badge: String,
    pub tags: usize,
    pub mappings: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub id: String,
    pub label: String,
    pub plugin_id: String,
    pub sub_sources: Vec<SubSourceInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubSourceInfo {
    pub id: String,
    pub badge: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PythonStatus {
    pub available: bool,
    pub program: String,
    pub prefix_args: Vec<String>,
    pub version: String,
    pub custom: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TagInfo {
    pub id: String,
    pub name: String,
    pub plugin: Option<String>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInfo {
    pub key: String,
    pub label: String,
    pub scope: String,
    pub plugin_id: Option<String>,
    pub badge: Option<String>,
    pub tags: Vec<TagInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveCatalogDto {
    pub groups: Vec<GroupInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDto {
    pub id: String,
    pub label: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub badge: Option<String>,
    pub sub_sources: Vec<SubSourceInfo>,
    pub url_patterns: Vec<String>,
    pub id_patterns: Vec<String>,
}

// ---------------------------------------------------------------------------
// 扫描与注册
// ---------------------------------------------------------------------------

static LAST_INFOS: OnceLock<RwLock<Vec<PluginInfo>>> = OnceLock::new();

fn last_infos() -> &'static RwLock<Vec<PluginInfo>> {
    LAST_INFOS.get_or_init(|| RwLock::new(Vec::new()))
}

/// 最近一次扫描结果（不重新扫描；启动后未扫描时为空）。
pub fn list() -> Vec<PluginInfo> {
    last_infos()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// 扫描插件根目录并重建激活词表 / 映射 / provider 注册表。
pub fn scan(db: &Db) -> AppResult<Vec<PluginInfo>> {
    let root = plugin_root()?;
    fs::create_dir_all(&root)?;
    scan_root(db, &root)
}

/// 可注入根目录的扫描实现（单测用临时目录）。
pub(crate) fn scan_root(db: &Db, root: &Path) -> AppResult<Vec<PluginInfo>> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let mut plugins: Vec<ActivePlugin> = Vec::new();
    let mut infos: Vec<PluginInfo> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for dir in dirs {
        let dir_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if dir_name.starts_with('.') || dir_name.starts_with('_') {
            continue;
        }
        let manifest_path = dir.join("plugin.json");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest = match load_manifest(&manifest_path) {
            Ok(m) => m,
            Err(err) => {
                infos.push(error_info(&dir_name, &dir, err));
                continue;
            }
        };
        if manifest.schema_version != SCHEMA_VERSION {
            infos.push(error_info(
                &manifest.id,
                &dir,
                format!("schema_version={} 不受支持（期望 {SCHEMA_VERSION}）", manifest.schema_version),
            ));
            continue;
        }
        if !seen.insert(manifest.id.clone()) {
            infos.push(error_info(&manifest.id, &dir, "插件 id 冲突，已跳过".into()));
            continue;
        }
        // 首次扫描默认启用（规格 §3.4）
        let key = format!("plugin_enabled_{}", manifest.id);
        let enabled = match db.get_setting(&key)? {
            Some(v) => v == "1",
            None => {
                db.set_setting(&key, "1")?;
                true
            }
        };
        // 词表文件存在性预检（缺失只在卡片标错，启用时不阻断）
        let mut catalog = None;
        let mut error = None;
        if let Some(cap) = &manifest.capabilities.catalog {
            let tags_path = dir.join(&cap.tags_file);
            if !tags_path.is_file() {
                error = Some(format!("词表文件缺失：{}", tags_path.display()));
            } else {
                let tags = read_plugin_tags(&tags_path, &manifest.id)?;
                let mappings = cap
                    .mappings_file
                    .as_ref()
                    .and_then(|f| fs::read_to_string(dir.join(f)).ok())
                    .and_then(|s| serde_json::from_str::<HashMap<String, HashMap<String, Value>>>(&s).ok())
                    .map(|m| m.values().map(|v| v.len()).sum::<usize>())
                    .unwrap_or(0);
                catalog = Some(CatalogInfo {
                    badge: if cap.badge.is_empty() {
                        manifest.name.clone()
                    } else {
                        cap.badge.clone()
                    },
                    tags: tags.len(),
                    mappings,
                });
            }
        }
        plugins.push(ActivePlugin {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            dir: dir.clone(),
            manifest,
            enabled,
        });
        let config = plugin_config(db, &plugins[plugins.len() - 1].id)?;
        infos.push(plugin_info(&plugins[plugins.len() - 1], catalog, error, config));
    }

    rebuild_active(db, &plugins)?;

    // 注册表：全部解析成功的插件 + 仅启用插件的 providers
    let providers = plugins
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| {
            p.manifest.capabilities.providers.iter().map(move |provider| ActiveProvider {
                plugin_id: p.id.clone(),
                plugin_name: p.name.clone(),
                dir: p.dir.clone(),
                provider: provider.clone(),
            })
        })
        .collect::<Vec<_>>();
    if let Ok(mut guard) = registry().write() {
        *guard = Registry { plugins, providers };
    }

    infos.sort_by(|a, b| a.id.cmp(&b.id));
    if let Ok(mut guard) = last_infos().write() {
        *guard = infos.clone();
    }
    Ok(infos)
}

fn load_manifest(path: &Path) -> Result<PluginManifest, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("读取 plugin.json 失败: {e}"))?;
    let manifest: PluginManifest =
        serde_json::from_str(&text).map_err(|e| format!("plugin.json 解析失败: {e}"))?;
    if manifest.id.trim().is_empty() {
        return Err("plugin.json 缺少 id".into());
    }
    Ok(manifest)
}

fn read_plugin_tags(path: &Path, plugin_id: &str) -> AppResult<Vec<PluginTag>> {
    let text = fs::read_to_string(path)?;
    let list: Vec<PluginTag> = serde_json::from_str(&text).map_err(|e| {
        AppError::InvalidInput(format!("插件 {plugin_id} 的词表文件解析失败: {e}"))
    })?;
    Ok(list)
}

fn plugin_info(
    plugin: &ActivePlugin,
    catalog: Option<CatalogInfo>,
    error: Option<String>,
    config: Value,
) -> PluginInfo {
    PluginInfo {
        id: plugin.id.clone(),
        name: plugin.name.clone(),
        version: plugin.manifest.version.clone(),
        description: plugin.manifest.description.clone(),
        dir: plugin.dir.to_string_lossy().to_string(),
        enabled: plugin.enabled,
        error,
        catalog,
        providers: plugin
            .manifest
            .capabilities
            .providers
            .iter()
            .map(|p| ProviderInfo {
                id: p.id.clone(),
                label: p.label.clone(),
                plugin_id: plugin.id.clone(),
                sub_sources: p
                    .sub_sources
                    .iter()
                    .map(|s| SubSourceInfo {
                        id: s.id.clone(),
                        badge: s.badge.clone(),
                    })
                    .collect(),
            })
            .collect(),
        settings_schema: plugin.manifest.settings_schema.clone(),
        config,
    }
}

fn error_info(id: &str, dir: &Path, message: String) -> PluginInfo {
    PluginInfo {
        id: id.to_string(),
        name: id.to_string(),
        version: String::new(),
        description: String::new(),
        dir: dir.to_string_lossy().to_string(),
        enabled: false,
        error: Some(message),
        catalog: None,
        providers: Vec::new(),
        settings_schema: Vec::new(),
        config: json!({}),
    }
}

// ---------------------------------------------------------------------------
// 词表 / 映射合并
// ---------------------------------------------------------------------------

fn rebuild_active(_db: &Db, plugins: &[ActivePlugin]) -> AppResult<()> {
    let core = crate::catalog::core_catalog().clone();
    let mut genre_seen: HashSet<String> = core.genres.iter().map(|g| g.id.clone()).collect();
    let mut extra_genres: Vec<Genre> = Vec::new();
    let mut mappings: HashMap<String, HashMap<String, TagMappingEntry>> = HashMap::new();

    for plugin in plugins.iter().filter(|p| p.enabled) {
        let Some(cap) = &plugin.manifest.capabilities.catalog else {
            continue;
        };
        let tags_path = plugin.dir.join(&cap.tags_file);
        let Ok(tags) = read_plugin_tags(&tags_path, &plugin.id) else {
            record_log(&plugin.id, format!("读取词表失败：{}", tags_path.display()));
            continue;
        };
        let mut merged = 0usize;
        for tag in tags {
            if tag.scope == "extra" {
                record_log(
                    &plugin.id,
                    format!("跳过女性向词条 {} {}（插件不得提供 extra scope）", tag.id, tag.name),
                );
                continue;
            }
            if !genre_seen.insert(tag.id.clone()) {
                record_log(
                    &plugin.id,
                    format!("跳过与已有词表冲突的词条 {} {}", tag.id, tag.name),
                );
                continue;
            }
            extra_genres.push(Genre {
                id: tag.id,
                category: tag.category,
                scope: tag.scope,
                is_extra_zone: false,
                name: tag.name,
                compliance_name: String::new(),
                ja_name: String::new(),
                en_name: String::new(),
                aliases: tag.aliases,
                plugin: Some(plugin.id.clone()),
            });
            merged += 1;
        }
        if let Some(file) = &cap.mappings_file {
            if let Ok(text) = fs::read_to_string(plugin.dir.join(file)) {
                if let Ok(table) =
                    serde_json::from_str::<HashMap<String, HashMap<String, TagMappingEntry>>>(&text)
                {
                    for (key, items) in table {
                        mappings.entry(key).or_default().extend(items);
                    }
                }
            }
        }
        if merged > 0 {
            record_log(&plugin.id, format!("合并 {merged} 条扩展词条"));
        }
    }

    set_active_catalog(core.with_extra_genres(extra_genres));
    set_dynamic_mappings(mappings);
    Ok(())
}

/// 按主源 / 子源 id 查找已启用插件的数据源（返回 `(plugin_id, provider, plugin_dir, manifest)`）。
pub fn find_provider(source: &str) -> Option<(String, ProviderDef, PathBuf, PluginManifest)> {
    let reg = snapshot_registry();
    let provider = reg
        .providers
        .iter()
        .find(|p| {
            p.provider.id == source || p.provider.sub_sources.iter().any(|s| s.id == source)
        })?
        .clone();
    let manifest = reg
        .plugins
        .iter()
        .find(|p| p.id == provider.plugin_id)?
        .manifest
        .clone();
    Some((provider.plugin_id, provider.provider, provider.dir, manifest))
}

/// 主源 id（供跨源覆盖判断）：插件 provider / 子源 → 主 provider id。
pub fn provider_main_source(source: &str) -> Option<String> {
    find_provider(source).map(|(_, provider, _, _)| provider.id)
}

/// 已启用插件的 provider 列表（数据源胶囊用）。
pub fn active_providers() -> Vec<ProviderDto> {
    let reg = snapshot_registry();
    let mut out = Vec::new();
    for provider in &reg.providers {
        let plugin = reg.plugins.iter().find(|p| p.id == provider.plugin_id);
        out.push(ProviderDto {
            id: provider.provider.id.clone(),
            label: provider.provider.label.clone(),
            plugin_id: provider.plugin_id.clone(),
            plugin_name: provider.plugin_name.clone(),
            badge: plugin.and_then(|p| p.manifest.capabilities.catalog.as_ref()).map(|c| {
                if c.badge.is_empty() {
                    provider.plugin_name.clone()
                } else {
                    c.badge.clone()
                }
            }),
            sub_sources: provider
                .provider
                .sub_sources
                .iter()
                .map(|s| SubSourceInfo {
                    id: s.id.clone(),
                    badge: s.badge.clone(),
                })
                .collect(),
            url_patterns: provider.provider.url_patterns.clone(),
            id_patterns: provider.provider.id_patterns.clone(),
        });
    }
    out
}

/// 激活词表 DTO（分组 + 词条），供前端「设置 - 扩展插槽」与编辑弹窗使用。
pub fn active_catalog_dto() -> ActiveCatalogDto {
    let catalog = crate::catalog::catalog();
    let reg = snapshot_registry();
    let mut group_order: Vec<String> = catalog
        .core_groups
        .iter()
        .chain(catalog.r18_groups.iter())
        .cloned()
        .collect();
    let mut group_map: HashMap<String, GroupInfo> = HashMap::new();
    for genre in &catalog.genres {
        if genre.scope == "extra" {
            continue;
        }
        if !group_map.contains_key(&genre.category) {
            if !group_order.contains(&genre.category) {
                group_order.push(genre.category.clone());
            }
            group_map.insert(
                genre.category.clone(),
                GroupInfo {
                    key: genre.category.clone(),
                    label: genre.category.clone(),
                    scope: genre.scope.clone(),
                    plugin_id: None,
                    badge: None,
                    tags: Vec::new(),
                },
            );
        }
        let group = group_map.get_mut(&genre.category).unwrap();
        if let Some(plugin_id) = &genre.plugin {
            let badge = plugin_badge(&reg, plugin_id);
            if group.plugin_id.is_none() {
                group.plugin_id = Some(plugin_id.clone());
                group.badge = Some(badge);
            } else if group.plugin_id.as_deref() != Some(plugin_id.as_str()) {
                // 组内混合来源：不挂单一插件徽章
                group.plugin_id = None;
                group.badge = None;
            }
        }
        group.tags.push(TagInfo {
            id: genre.id.clone(),
            name: genre.name.clone(),
            plugin: genre.plugin.clone(),
            aliases: genre.aliases.clone(),
        });
    }
    let groups = group_order
        .into_iter()
        .filter_map(|key| group_map.remove(&key))
        .collect();
    ActiveCatalogDto { groups }
}

fn plugin_badge(reg: &Registry, plugin_id: &str) -> String {
    reg.plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .and_then(|p| p.manifest.capabilities.catalog.as_ref())
        .map(|c| {
            if c.badge.is_empty() {
                plugin_name(reg, plugin_id)
            } else {
                c.badge.clone()
            }
        })
        .unwrap_or_else(|| plugin_name(reg, plugin_id))
}

fn plugin_name(reg: &Registry, plugin_id: &str) -> String {
    reg.plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| plugin_id.to_string())
}

// ---------------------------------------------------------------------------
// Python 探测
// ---------------------------------------------------------------------------

static PYTHON_CACHE: OnceLock<RwLock<Option<PythonStatus>>> = OnceLock::new();

fn python_cache() -> &'static RwLock<Option<PythonStatus>> {
    PYTHON_CACHE.get_or_init(|| RwLock::new(None))
}

/// 清空进程级 Python 探测缓存（修改自定义路径或手动刷新时调用）。
pub fn invalidate_python_cache() {
    if let Ok(mut guard) = python_cache().write() {
        *guard = None;
    }
}

/// 自动探测 Python（`python` → Windows `py -3`），支持 `settings.plugin_python_path` 覆盖。
/// 结果缓存在进程内存中，避免每次进入设置页或搜索/抓取都重复拉起子进程。
pub fn detect_python(db: &Db) -> AppResult<PythonStatus> {
    if let Ok(guard) = python_cache().read() {
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
    }
    let status = probe_python(db)?;
    if let Ok(mut guard) = python_cache().write() {
        *guard = Some(status.clone());
    }
    Ok(status)
}

/// 强制清空缓存并重新探测 Python 环境（用户点「重新扫描」或修改路径时使用）。
pub fn detect_python_fresh(db: &Db) -> AppResult<PythonStatus> {
    invalidate_python_cache();
    detect_python(db)
}

fn probe_python(db: &Db) -> AppResult<PythonStatus> {
    let custom = db.get_setting("plugin_python_path")?.unwrap_or_default();
    let custom = custom.trim().to_string();
    let has_custom = !custom.is_empty();
    let candidates: Vec<(String, Vec<String>, bool)> = if custom.is_empty() {
        vec![
            ("python".to_string(), Vec::new(), false),
            ("py".to_string(), vec!["-3".to_string()], false),
        ]
    } else {
        vec![(custom.clone(), Vec::new(), true)]
    };
    for (program, prefix, is_custom) in candidates {
        if let Some(version) = probe_version(&program, &prefix) {
            return Ok(PythonStatus {
                available: true,
                program,
                prefix_args: prefix,
                version,
                custom: is_custom,
            });
        }
    }
    Ok(PythonStatus {
        available: false,
        program: custom,
        prefix_args: Vec::new(),
        version: String::new(),
        custom: has_custom,
    })
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn probe_version(program: &str, prefix: &[String]) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(prefix)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    hide_console_window(&mut cmd);
    let output = cmd.output().ok()?;
    let text = if output.stdout.is_empty() {
        String::from_utf8_lossy(&output.stderr).to_string()
    } else {
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    text.trim()
        .strip_prefix("Python ")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------------------
// CLI 执行器
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct CliOutput {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
    pub timed_out: bool,
}

/// 启动插件短进程：`<python> [-3] -X utf8 <script> [args]`，stdin 1 行 JSON，stdout/stderr 收集。
pub fn run_cli(
    python: &PythonStatus,
    entry: &ProviderEntry,
    dir: &Path,
    input: &str,
    timeout: Duration,
) -> AppResult<CliOutput> {
    if !python.available {
        return Err(AppError::InvalidInput(
            "未检测到 Python，扩展插槽的数据源功能不可用（可在设置中指定解释器路径）".into(),
        ));
    }
    let script = dir.join(&entry.script);
    if !script.is_file() {
        return Err(AppError::InvalidInput(format!(
            "插件脚本不存在：{}",
            script.display()
        )));
    }
    let mut cmd = Command::new(&python.program);
    cmd.args(&python.prefix_args);
    cmd.arg("-X").arg("utf8").arg(&script);
    cmd.args(&entry.args);
    cmd.current_dir(dir);
    cmd.env("PYTHONIOENCODING", "utf-8");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    hide_console_window(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Internal(format!("启动插件进程失败（{}）: {e}", python.program)))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
        let _ = stdin.write_all(b"\n");
    }
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Internal("读取插件 stdout 失败".into()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| AppError::Internal("读取插件 stderr 失败".into()))?;
    let out_handle = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.take(8 * 1024 * 1024).read_to_string(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.take(512 * 1024).read_to_string(&mut buf);
        buf
    });

    let start = Instant::now();
    let mut code = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                code = status.code();
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    #[cfg(windows)]
                    {
                        let mut kill_cmd = Command::new("taskkill");
                        kill_cmd
                            .args(["/PID", &child.id().to_string(), "/T", "/F"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        hide_console_window(&mut kill_cmd);
                        let _ = kill_cmd.status();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(AppError::Internal(format!("等待插件进程失败: {e}"))),
        }
    }
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(CliOutput {
        ok: code == Some(0) && !timed_out,
        stdout,
        stderr,
        code,
        timed_out,
    })
}

/// 从 stdout 取最后一行有效 JSON（容忍插件在 stdout 打日志）。
pub(crate) fn parse_last_json(stdout: &str) -> AppResult<Value> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                return Ok(value);
            }
        }
    }
    Err(AppError::Internal(
        "插件未返回有效 JSON（stdout 最后一行不是 JSON 对象）".into(),
    ))
}

fn record_cli_log(plugin_id: &str, action: &str, out: &CliOutput) {
    let mut text = format!(
        "[{action}] exit={:?} timed_out={}\n",
        out.code, out.timed_out
    );
    if !out.stderr.trim().is_empty() {
        text.push_str("--- stderr ---\n");
        text.push_str(out.stderr.trim());
        text.push('\n');
    }
    if let Ok(mut guard) = logs().write() {
        if text.len() > 16 * 1024 {
            text.truncate(16 * 1024);
        }
        guard.insert(plugin_id.to_string(), text);
    }
}

fn cli_error(label: &str, out: &CliOutput) -> AppError {
    if out.timed_out {
        return AppError::Network(format!("{label} 执行超时，已强制结束插件进程"));
    }
    let tail = out
        .stderr
        .lines()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    AppError::Network(format!(
        "{label} 执行失败（退出码 {:?}）{}\n{}",
        out.code,
        if tail.is_empty() { "" } else { ":" },
        tail
    ))
}

// ---------------------------------------------------------------------------
// 插件配置
// ---------------------------------------------------------------------------

fn plugin_config(db: &Db, plugin_id: &str) -> AppResult<Value> {
    let raw = db
        .get_setting(&format!("plugin_config_{plugin_id}"))?
        .unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_str(&raw).unwrap_or_else(|_| json!({})))
}

fn build_config(db: &Db, manifest: &PluginManifest) -> AppResult<Value> {
    let mut map = serde_json::Map::new();
    for def in &manifest.settings_schema {
        map.insert(def.key.clone(), def.default.clone());
    }
    if let Ok(Value::Object(saved)) = plugin_config(db, &manifest.id) {
        for (key, value) in saved {
            map.insert(key, value);
        }
    }
    Ok(Value::Object(map))
}

fn network_json(cfg: &NetworkConfig) -> Value {
    let proxy = if cfg.proxy_mode == "manual" {
        cfg.proxy_addr.trim().to_string()
    } else {
        String::new()
    };
    json!({ "proxy": proxy, "allow_insecure_tls": cfg.allow_insecure_tls })
}

// ---------------------------------------------------------------------------
// search / fetch 接入
// ---------------------------------------------------------------------------

/// 插件搜索：`source` 命中已启用插件的数据源时返回 `Some(items)`，否则 `None`（走内置源）。
pub fn search_via_plugin(
    db: &Db,
    source: &str,
    keyword: &str,
    cfg: &NetworkConfig,
) -> AppResult<Option<Vec<MetadataSearchItem>>> {
    let Some((plugin_id, provider, dir, manifest)) = find_provider(source) else {
        return Ok(None);
    };
    let python = detect_python(db)?;
    let config = build_config(db, &manifest)?;
    let request = json!({
        "schema_version": SCHEMA_VERSION,
        "action": "search",
        "provider": provider.id,
        "keyword": keyword,
        "network": network_json(cfg),
        "config": config,
    });
    let out = run_cli(
        &python,
        &provider.entry,
        &dir,
        &request.to_string(),
        SEARCH_TIMEOUT,
    )?;
    record_cli_log(&plugin_id, "search", &out);
    if !out.ok {
        return Err(cli_error(&format!("插件「{}」", manifest.name), &out));
    }
    let value = parse_last_json(&out.stdout)?;
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("插件返回 ok=false");
        return Err(AppError::Network(format!(
            "插件「{}」搜索失败: {err}",
            manifest.name
        )));
    }
    let items = value
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out_items = Vec::with_capacity(items.len());
    for item in items {
        let Some(workno) = item.get("workno").and_then(|v| v.as_str()) else {
            continue;
        };
        if workno.trim().is_empty() {
            continue;
        }
        out_items.push(MetadataSearchItem {
            workno: workno.trim().to_string(),
            title: item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            maker_name: item
                .get("maker_name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            work_type: item
                .get("work_type")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            thumb_url: item
                .get("thumb_url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            intro: item
                .get("intro")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            source: item
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or(&provider.id)
                .to_string(),
        });
    }
    Ok(Some(out_items))
}

/// 插件抓取：`source` 命中已启用插件的数据源时返回 `Some((metadata, force_download_video))`。
pub fn fetch_via_plugin(
    db: &Db,
    game_id: i64,
    source: &str,
    workno: &str,
    cfg: &NetworkConfig,
) -> AppResult<Option<(GameMetadata, bool)>> {
    let Some((plugin_id, provider, dir, manifest)) = find_provider(source) else {
        return Ok(None);
    };
    let python = detect_python(db)?;
    let config = build_config(db, &manifest)?;
    let request = json!({
        "schema_version": SCHEMA_VERSION,
        "action": "fetch",
        "provider": source,
        "workno": workno,
        "network": network_json(cfg),
        "config": config,
    });
    let out = run_cli(
        &python,
        &provider.entry,
        &dir,
        &request.to_string(),
        FETCH_TIMEOUT,
    )?;
    record_cli_log(&plugin_id, "fetch", &out);
    if !out.ok {
        return Err(cli_error(&format!("插件「{}」", manifest.name), &out));
    }
    let value = parse_last_json(&out.stdout)?;
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("插件返回 ok=false");
        return Err(AppError::Network(format!(
            "插件「{}」抓取失败: {err}",
            manifest.name
        )));
    }
    let Some(meta_value) = value.get("metadata") else {
        return Err(AppError::Internal(format!(
            "插件「{}」 fetch 响应缺少 metadata",
            manifest.name
        )));
    };
    let meta = parse_plugin_metadata(game_id, meta_value, source, &plugin_id)?;
    let force = value
        .get("force_download_video")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(Some((meta, force)))
}

fn parse_plugin_metadata(
    game_id: i64,
    raw: &Value,
    default_source: &str,
    plugin_id: &str,
) -> AppResult<GameMetadata> {
    let text = |key: &str| {
        raw.get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };
    let mut meta = GameMetadata {
        game_id,
        source: text("source").unwrap_or_else(|| default_source.to_string()),
        workno: text("workno"),
        title: text("title"),
        work_type: text("work_type"),
        age_category: text("age_category"),
        series_name: text("series_name"),
        maker_name: text("maker_name"),
        maker_id: text("maker_id"),
        release_date: text("release_date"),
        rating: raw.get("rating").and_then(|v| v.as_f64()),
        updated_at: Db::now(),
        ..Default::default()
    };
    // 标题缺失时回退 workno，保证落库可用
    if meta.title.as_deref().unwrap_or("").trim().is_empty() {
        meta.title = meta.workno.clone();
    }
    let source_key = if meta.source.is_empty() {
        default_source.to_string()
    } else {
        meta.source.clone()
    };
    if let Some(tags) = raw.get("tags").and_then(|v| v.as_array()) {
        let mut seen: HashSet<String> = HashSet::new();
        for tag in tags {
            let Some(id) = tag.as_str() else {
                continue;
            };
            if crate::catalog::catalog().genre(id).is_some() {
                if seen.insert(id.to_string()) {
                    meta.tags.push(id.to_string());
                }
                continue;
            }
            for target in mapped_targets(&source_key, id) {
                if seen.insert(target.clone()) {
                    meta.tags.push(target);
                }
            }
        }
    }
    if let Some(raw_tags) = raw.get("raw_tags").and_then(|v| v.as_array()) {
        for tag in raw_tags {
            if let Some(name) = tag.as_str() {
                let name = name.trim();
                if !name.is_empty() && !meta.raw_tags.iter().any(|x| x == name) {
                    meta.raw_tags.push(name.to_string());
                }
            }
        }
    }
    if let Some(creators) = raw.get("creators") {
        meta.creators = serde_json::from_value(creators.clone()).unwrap_or_default();
    }
    if let Some(details) = raw.get("details") {
        meta.details = serde_json::from_value(details.clone()).unwrap_or_default();
    }
    if let Some(changelog) = raw.get("changelog") {
        meta.changelog = serde_json::from_value(changelog.clone()).unwrap_or_default();
    }
    if let Some(samples) = raw.get("samples") {
        meta.samples = serde_json::from_value(samples.clone()).unwrap_or_default();
    }
    if let Some(videos) = raw.get("videos") {
        meta.videos = serde_json::from_value(videos.clone()).unwrap_or_default();
    }
    meta.cover_url = text("cover_url");
    meta.thumb_url = text("thumb_url");
    let _ = plugin_id;
    Ok(meta)
}

/// 目录名 / 输入文本匹配已启用插件 providers 的 `id_patterns` / `url_patterns`。
pub fn match_provider_patterns(input: &str) -> AppResult<Option<SearchHint>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let reg = snapshot_registry();
    for provider in &reg.providers {
        for pattern in &provider.provider.id_patterns {
            if let Ok(re) = regex::Regex::new(pattern) {
                if re.is_match(trimmed) {
                    return Ok(Some(SearchHint {
                        suggested_source: Some(provider.provider.id.clone()),
                        query: trimmed.to_string(),
                        auto_search: true,
                    }));
                }
            }
        }
    }
    for provider in &reg.providers {
        for pattern in &provider.provider.url_patterns {
            if let Ok(re) = regex::Regex::new(pattern) {
                if let Some(captures) = re.captures(trimmed) {
                    if let Some(m) = captures.get(1).or_else(|| captures.get(0)) {
                        return Ok(Some(SearchHint {
                            suggested_source: Some(provider.provider.id.clone()),
                            query: m.as_str().to_string(),
                            auto_search: true,
                        }));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试结束恢复全局激活词表 / 注册表 / 动态映射（panic 时同样执行）。
    struct RestoreGlobal;

    impl Drop for RestoreGlobal {
        fn drop(&mut self) {
            set_active_catalog((**crate::catalog::core_catalog()).clone());
            if let Ok(mut guard) = registry().write() {
                *guard = Registry::default();
            }
            set_dynamic_mappings(HashMap::new());
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "saku_plugin_{name}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_db(dir: &Path) -> Db {
        Db::open(&dir.join("test.db")).unwrap()
    }

    fn write_plugin(root: &Path, dir: &str, files: &[(&str, &str)]) -> PathBuf {
        let plugin_dir = root.join(dir);
        fs::create_dir_all(&plugin_dir).unwrap();
        for (name, content) in files {
            fs::write(plugin_dir.join(name), content).unwrap();
        }
        plugin_dir
    }

    fn python_or_skip(db: &Db) -> Option<PythonStatus> {
        let python = detect_python(db).unwrap();
        if !python.available {
            eprintln!("跳过：本机未检测到 Python");
            return None;
        }
        Some(python)
    }

    const MANIFEST: &str = r#"{
  "schema_version": 1,
  "id": "test-ext-pack",
  "name": "测试扩展包",
  "version": "0.1.0",
  "description": "单测用",
  "capabilities": {
    "catalog": { "badge": "测试插槽", "tags_file": "catalog_tags.json", "mappings_file": "catalog_mappings.json" },
    "providers": [
      {
        "id": "ext_source",
        "label": "测试源",
        "sub_sources": [{ "id": "ext_dl", "badge": "DL" }],
        "url_patterns": ["https?://example\\.com/detail/([a-z0-9_]+)"],
        "id_patterns": ["^(?i)(EX\\d{6,8})$"],
        "entry": { "script": "main.py", "args": [] }
      }
    ]
  },
  "settings_schema": [
    { "key": "cookie", "label": "凭证", "type": "password", "default": "" }
  ]
}"#;

    const TAGS: &str = r#"[
  { "id": "9001", "name": "测试扩展词", "category": "玩法与机制", "scope": "core", "aliases": ["测试词"] },
  { "id": "011", "name": "冲突词", "category": "玩法与机制", "scope": "core" },
  { "id": "9002", "name": "女性向词", "category": "角色", "scope": "extra" },
  { "id": "326", "name": "历史词", "category": "玩法与机制", "scope": "r18" },
  { "id": "206", "name": "历史词二", "category": "角色", "scope": "r18" }
]"#;

    const MAPPINGS: &str = r#"{
  "ext_dl": { "raw_tag_1": { "raw": "原始词", "targets": ["326"] } }
}"#;

    const MAIN_PY: &str = r#"import json
import sys

req = json.loads(sys.stdin.readline())
if req.get("action") == "search":
    print(json.dumps({
        "ok": True,
        "items": [{
            "workno": "EX123456",
            "source": "ext_dl",
            "title": "测试作品",
            "maker_name": "测试社",
            "work_type": "角色扮演",
            "thumb_url": "https://x/t.jpg",
            "intro": "简介",
        }],
        "error": None,
    }, ensure_ascii=False))
elif req.get("action") == "fetch":
    print(json.dumps({
        "ok": True,
        "metadata": {
            "source": "ext_dl",
            "workno": "EX123456",
            "title": "测试作品",
            "work_type": "角色扮演",
            "age_category": "R18",
            "tags": ["206", "9001", "raw_tag_1"],
            "raw_tags": ["原始词"],
            "cover_url": "https://x/c.jpg",
            "samples": [{ "url": "https://x/s.jpg" }],
            "videos": [{ "url": "https://x/v.m3u8", "title": "PV", "thumb_url": "https://x/v.jpg" }],
        },
        "force_download_video": True,
        "error": None,
    }, ensure_ascii=False))
else:
    print(json.dumps({ "ok": False, "error": "unknown action" }, ensure_ascii=False))
"#;

    #[test]
    fn scans_merges_and_reports_conflicts() {
        let _guard = RestoreGlobal;
        let root = temp_dir("scan");
        let db = temp_db(&root);
        write_plugin(
            &root,
            "test-ext-pack",
            &[
                ("plugin.json", MANIFEST),
                ("catalog_tags.json", TAGS),
                ("catalog_mappings.json", MAPPINGS),
            ],
        );
        let infos = scan_root(&db, &root).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id, "test-ext-pack");
        assert!(infos[0].enabled, "首次扫描应默认启用");
        assert_eq!(infos[0].catalog.as_ref().unwrap().tags, 5);

        let cat = crate::catalog::catalog();
        let g = cat.genre("9001").expect("插件词条应并入激活词表");
        assert_eq!(g.plugin.as_deref(), Some("test-ext-pack"));
        assert_eq!(cat.genre("011").unwrap().name, "运动/体育", "冲突 id 不得覆盖本体词条");
        assert!(cat.genre("9002").is_none(), "extra scope 词条不得合并");
        assert!(cat.genre("326").is_some(), "历史 R18 词条由插件补回");
        let log = last_log("test-ext-pack").unwrap_or_default();
        assert!(log.contains("冲突"), "应记录撞车日志：{log}");
        // 默认启用写入 settings
        assert_eq!(
            db.get_setting("plugin_enabled_test-ext-pack").unwrap().as_deref(),
            Some("1")
        );
        // provider 注册与主源解析
        assert!(find_provider("ext_source").is_some());
        assert!(find_provider("ext_dl").is_some());
        assert_eq!(provider_main_source("ext_dl").as_deref(), Some("ext_source"));
    }

    #[test]
    fn disabled_plugin_absent_from_providers() {
        let _guard = RestoreGlobal;
        let root = temp_dir("disabled");
        let db = temp_db(&root);
        write_plugin(
            &root,
            "test-ext-pack",
            &[("plugin.json", MANIFEST), ("catalog_tags.json", TAGS)],
        );
        db.set_setting("plugin_enabled_test-ext-pack", "0").unwrap();
        let infos = scan_root(&db, &root).unwrap();
        assert!(!infos[0].enabled);
        assert!(find_provider("ext_source").is_none(), "禁用插件不得注册数据源");
        assert!(crate::catalog::catalog().genre("9001").is_none(), "禁用插件词条不得合并");
    }

    #[test]
    fn cli_search_and_fetch() {
        let _guard = RestoreGlobal;
        let root = temp_dir("cli");
        let db = temp_db(&root);
        let Some(_python) = python_or_skip(&db) else {
            return;
        };
        write_plugin(
            &root,
            "test-ext-pack",
            &[
                ("plugin.json", MANIFEST),
                ("catalog_tags.json", TAGS),
                ("catalog_mappings.json", MAPPINGS),
                ("main.py", MAIN_PY),
            ],
        );
        scan_root(&db, &root).unwrap();
        let cfg = NetworkConfig {
            proxy_mode: "system".into(),
            proxy_addr: String::new(),
            download_video: false,
            allow_insecure_tls: false,
        };
        let items = search_via_plugin(&db, "ext_source", "测试", &cfg)
            .unwrap()
            .expect("命中插件 provider 时应走插件");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].workno, "EX123456");
        assert_eq!(items[0].source, "ext_dl");
        assert_eq!(items[0].title, "测试作品");

        let (meta, force) = fetch_via_plugin(&db, 1, "ext_dl", "EX123456", &cfg)
            .unwrap()
            .expect("命中插件子源时应走插件");
        assert!(force, "force_download_video 应透传");
        assert_eq!(meta.title.as_deref(), Some("测试作品"));
        assert_eq!(
            meta.tags,
            vec!["206".to_string(), "9001".to_string(), "326".to_string()],
            "标准 id 保留，原始 source_tag_id 经映射归一化"
        );
        assert_eq!(meta.raw_tags, vec!["原始词".to_string()]);
        assert_eq!(meta.cover_url.as_deref(), Some("https://x/c.jpg"));
        assert_eq!(meta.samples.len(), 1);
        assert_eq!(meta.videos.len(), 1);
        assert_eq!(meta.videos[0].title.as_deref(), Some("PV"));
        // 最近日志已记录
        assert!(last_log("test-ext-pack").is_some());
    }

    #[test]
    fn cli_timeout_kills_process() {
        let root = temp_dir("timeout");
        let db = temp_db(&root);
        let Some(python) = python_or_skip(&db) else {
            return;
        };
        let dir = temp_dir("timeout_plugin");
        fs::write(dir.join("slow.py"), "import time\ntime.sleep(5)\n").unwrap();
        let entry = ProviderEntry {
            script: "slow.py".into(),
            args: Vec::new(),
        };
        let start = Instant::now();
        let out = run_cli(&python, &entry, &dir, "{}", Duration::from_millis(200)).unwrap();
        assert!(out.timed_out, "超时应强杀进程");
        assert!(!out.ok);
        assert!(start.elapsed() < Duration::from_secs(4), "不应等待脚本自然结束");
    }

    #[test]
    fn parses_last_json_line() {
        let value = parse_last_json("日志\n{\"ok\": true}\n").unwrap();
        assert_eq!(value["ok"], true);
        assert!(parse_last_json("没有 JSON").is_err());
        assert!(parse_last_json("").is_err());
    }
}
