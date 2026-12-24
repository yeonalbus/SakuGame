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
    /// 可选覆盖所属数据源的更新日志展示样式（`"compact"` | `"article"`）
    #[serde(default, alias = "changelog_style")]
    pub changelog_style: Option<String>,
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
    /// 更新日志推荐展示样式：`"compact"`（默认） | `"article"`
    #[serde(default, alias = "changelogStyle")]
    pub changelog_style: Option<String>,
    #[serde(default)]
    pub sub_sources: Vec<SubSourceDef>,
    #[serde(default)]
    pub url_patterns: Vec<String>,
    #[serde(default)]
    pub id_patterns: Vec<String>,
    pub entry: ProviderEntry,
}

fn normalize_changelog_style(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("compact") => Some("compact".to_string()),
        Some("article") => Some("article".to_string()),
        _ => None,
    }
}

/// 存档探测插件能力声明（`capabilities.save_detectors`）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SaveDetectorDef {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub entry: ProviderEntry,
}

/// 引擎指纹探测单条候选路径（Python 插件 stdout JSON）
#[derive(Debug, Clone, Deserialize)]
pub struct SaveDetectorCandidate {
    pub root_label: String,
    #[serde(default)]
    pub top_dir: Option<String>,
    pub rel_path: String,
    pub full_path: String,
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// 引擎指纹探测返回结果（Python 插件 stdout JSON）
#[derive(Debug, Clone, Deserialize, Default)]
pub struct SaveDetectorOutcome {
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub save_in_game_dir: bool,
    #[serde(default)]
    pub candidates: Vec<SaveDetectorCandidate>,
}

/// 存档探测短进程硬超时（5 秒）
pub const SAVE_DETECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogCapability {
    #[serde(default)]
    pub badge: String,
    pub tags_file: String,
    #[serde(default)]
    pub mappings_file: Option<String>,
    /// 词云展示主色（可选 hex，如 `"#f48fb1"`；缺省由前端使用默认晴空蓝 `#6ca4ff`）
    #[serde(default)]
    pub color: Option<String>,
    /// 词云按分组精细配色（可选 `{ "分组名": "#hex" }`；未命中时回退 `color`）
    #[serde(default)]
    pub group_colors: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub catalog: Option<CatalogCapability>,
    #[serde(default)]
    pub providers: Vec<ProviderDef>,
    /// v0.7.0 v2：声明式启动包装器（协议 §2.1）
    #[serde(default)]
    pub launchers: Vec<LauncherDef>,
    /// 引擎静态指纹存档探测（`capabilities.save_detectors`）
    #[serde(default)]
    pub save_detectors: Vec<SaveDetectorDef>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginSettingDef {
    pub key: String,
    pub label: String,
    /// `text` | `password` | `boolean` | `file` | `select`（协议 §4）
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub default: Value,
    #[serde(default)]
    pub placeholder: String,
    /// `type == "file"`：文件选择过滤扩展名（如 `["exe"]`）
    #[serde(default)]
    pub file_filters: Vec<String>,
    /// `type == "select"`：静态下拉选项
    #[serde(default)]
    pub options: Vec<PluginSettingOption>,
}

/// `type == "select"` 的单个下拉选项（协议 §4）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginSettingOption {
    pub value: String,
    pub label: String,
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

// ---------------------------------------------------------------------------
// v0.7.0 v2 启动器插件（协议 §2）
// ---------------------------------------------------------------------------

/// 合法启动器分层（`env` 外 → `hook` 内 → `standalone` 独立互斥）。
pub const LAUNCHER_LAYERS: [&str; 3] = ["env", "hook", "standalone"];
/// 合法工作目录策略（协议 §2.3）。
pub const LAUNCHER_CWDS: [&str; 3] = ["exe_dir", "tool_dir", "version_dir"];
/// 合法游玩监控模式（协议 §2.4）。
pub const LAUNCHER_MONITOR_MODES: [&str; 2] = ["version_dir", "none"];

/// `capabilities.launchers` 数组元素（协议 §2.1）：声明式启动包装器。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LauncherDef {
    /// 插件内唯一 ID（主程序内部组合键为 `<plugin_id>:<launcher_id>`）
    pub id: String,
    /// 前端展示名称
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// `env` | `hook` | `standalone`（默认 `hook`）
    #[serde(default = "default_launcher_layer")]
    pub layer: String,
    /// 外部工具可执行文件路径模板（如 `"{{config.le_proc_path}}"`）
    pub executable: String,
    /// 参数列表：字面量模板或条件参数对象
    #[serde(default)]
    pub args: Vec<LauncherArgItem>,
    /// `exe_dir` | `tool_dir` | `version_dir`（默认 `exe_dir`）
    #[serde(default = "default_launcher_cwd")]
    pub cwd: String,
    /// 允许的游戏启动项扩展名白名单（小写、不含点）；空数组表示不限制
    #[serde(default)]
    pub supported_exts: Vec<String>,
    #[serde(default = "default_true")]
    pub require_game_exe: bool,
    /// 启动前必须非空的 `settings_schema` key 列表
    #[serde(default)]
    pub required_config: Vec<String>,
    #[serde(default)]
    pub monitor: LauncherMonitorConfig,
}

/// 启动器参数项：字面量模板串，或「配置项非空时才追加」的条件参数组（协议 §2.2）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum LauncherArgItem {
    Literal(String),
    Conditional {
        /// 形如 `config.<key>`
        when_set: String,
        /// 条件满足时按序求值追加的模板串
        values: Vec<String>,
    },
}

/// 游玩监控配置（协议 §2.4）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LauncherMonitorConfig {
    /// `version_dir`（按版本目录前缀计活计时）/ `none`（不计时）
    #[serde(default = "default_monitor_mode")]
    pub mode: String,
    /// 覆盖 `starting` 超时秒数（缺省 45）
    #[serde(default = "default_start_timeout_secs")]
    pub start_timeout_secs: i64,
}

impl Default for LauncherMonitorConfig {
    fn default() -> Self {
        LauncherMonitorConfig {
            mode: default_monitor_mode(),
            start_timeout_secs: default_start_timeout_secs(),
        }
    }
}

fn default_launcher_layer() -> String {
    "hook".to_string()
}

fn default_launcher_cwd() -> String {
    "exe_dir".to_string()
}

fn default_true() -> bool {
    true
}

fn default_monitor_mode() -> String {
    "version_dir".to_string()
}

fn default_start_timeout_secs() -> i64 {
    45
}

/// 启动器声明合法性预检：返回拦截原因（`None` = 通过）。
fn launcher_skip_reason(def: &LauncherDef) -> Option<String> {
    if def.id.trim().is_empty() {
        return Some("缺少 id".into());
    }
    if def.label.trim().is_empty() {
        return Some(format!("{} 缺少 label", def.id));
    }
    if def.executable.trim().is_empty() {
        return Some(format!("{} 缺少 executable", def.id));
    }
    if !LAUNCHER_LAYERS.contains(&def.layer.as_str()) {
        return Some(format!(
            "{} 的 layer={} 不受支持（env / hook / standalone）",
            def.id, def.layer
        ));
    }
    if !LAUNCHER_CWDS.contains(&def.cwd.as_str()) {
        return Some(format!(
            "{} 的 cwd={} 不受支持（exe_dir / tool_dir / version_dir）",
            def.id, def.cwd
        ));
    }
    if !LAUNCHER_MONITOR_MODES.contains(&def.monitor.mode.as_str()) {
        return Some(format!(
            "{} 的 monitor.mode={} 不受支持（version_dir / none）",
            def.id, def.monitor.mode
        ));
    }
    if def.monitor.start_timeout_secs <= 0 {
        return Some(format!("{} 的 monitor.start_timeout_secs 必须为正整数", def.id));
    }
    None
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

#[derive(Debug, Clone)]
struct ActiveLauncher {
    plugin_id: String,
    plugin_name: String,
    launcher: LauncherDef,
}

#[derive(Debug, Clone)]
struct ActiveSaveDetector {
    plugin_id: String,
    plugin_name: String,
    dir: PathBuf,
    detector: SaveDetectorDef,
}

#[derive(Debug, Clone, Default)]
struct Registry {
    plugins: Vec<ActivePlugin>,
    providers: Vec<ActiveProvider>,
    /// v0.7.0 v2：已启用插件声明的启动器（启停插件时随扫描重建）
    launchers: Vec<ActiveLauncher>,
    /// 已启用插件声明的存档探测器
    save_detectors: Vec<ActiveSaveDetector>,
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
    /// v0.7.0 v2：插件声明的启动器（卡片「启动器 ×N」徽章用）
    pub launchers: Vec<LauncherDef>,
    /// 插件声明的存档探测器（卡片「存档探测 ×N」徽章用）
    pub save_detectors: Vec<SaveDetectorDef>,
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
    pub changelog_style: String,
    pub sub_sources: Vec<SubSourceInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubSourceInfo {
    pub id: String,
    pub badge: String,
    pub changelog_style: String,
}

/// 已启用插件提供的启动器（「编辑档案 → 插件配置」渲染用，协议 §2.1 / §5）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherInfo {
    /// `<plugin_id>:<launcher_id>`
    pub key: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub launcher_id: String,
    pub label: String,
    pub description: String,
    /// `env` | `hook` | `standalone`
    pub layer: String,
    /// `exe_dir` | `tool_dir` | `version_dir`
    pub cwd: String,
    pub supported_exts: Vec<String>,
    pub require_game_exe: bool,
    /// `version_dir` | `none`
    pub monitor_mode: String,
    pub start_timeout_secs: i64,
    /// `required_config` 是否已全部配置非空
    pub configured: bool,
    pub missing_config_keys: Vec<String>,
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
    pub color: Option<String>,
    pub plugin_color: Option<String>,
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
    pub changelog_style: String,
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
    // 注册表：仅启用插件的启动器（非法分层 / 工作目录 / 监控模式与重复 id 跳过并留日志）
    let launchers = plugins
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| {
            let mut seen: HashSet<String> = HashSet::new();
            p.manifest
                .capabilities
                .launchers
                .iter()
                .filter_map(move |def| {
                    if let Some(reason) = launcher_skip_reason(def) {
                        record_log(&p.id, format!("跳过启动器：{reason}"));
                        return None;
                    }
                    if !seen.insert(def.id.clone()) {
                        record_log(&p.id, format!("跳过启动器：{} id 重复", def.id));
                        return None;
                    }
                    Some(ActiveLauncher {
                        plugin_id: p.id.clone(),
                        plugin_name: p.name.clone(),
                        launcher: def.clone(),
                    })
                })
        })
        .collect::<Vec<_>>();
    let save_detectors = plugins
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| {
            p.manifest
                .capabilities
                .save_detectors
                .iter()
                .filter_map(move |det| {
                    if det.id.trim().is_empty() || det.entry.script.trim().is_empty() {
                        record_log(&p.id, "跳过存档探测器：缺少 id 或 entry.script".to_string());
                        return None;
                    }
                    Some(ActiveSaveDetector {
                        plugin_id: p.id.clone(),
                        plugin_name: p.name.clone(),
                        dir: p.dir.clone(),
                        detector: det.clone(),
                    })
                })
        })
        .collect::<Vec<_>>();
    if let Ok(mut guard) = registry().write() {
        *guard = Registry {
            plugins,
            providers,
            launchers,
            save_detectors,
        };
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
            .map(|p| {
                let p_style = normalize_changelog_style(p.changelog_style.as_deref())
                    .unwrap_or_else(|| "compact".to_string());
                ProviderInfo {
                    id: p.id.clone(),
                    label: p.label.clone(),
                    plugin_id: plugin.id.clone(),
                    changelog_style: p_style.clone(),
                    sub_sources: p
                        .sub_sources
                        .iter()
                        .map(|s| SubSourceInfo {
                            id: s.id.clone(),
                            badge: s.badge.clone(),
                            changelog_style: normalize_changelog_style(
                                s.changelog_style.as_deref(),
                            )
                            .unwrap_or_else(|| p_style.clone()),
                        })
                        .collect(),
                }
            })
            .collect(),
        launchers: plugin.manifest.capabilities.launchers.clone(),
        save_detectors: plugin.manifest.capabilities.save_detectors.clone(),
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
        launchers: Vec::new(),
        save_detectors: Vec::new(),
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
        let p_style = normalize_changelog_style(provider.provider.changelog_style.as_deref())
            .unwrap_or_else(|| "compact".to_string());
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
            changelog_style: p_style.clone(),
            sub_sources: provider
                .provider
                .sub_sources
                .iter()
                .map(|s| SubSourceInfo {
                    id: s.id.clone(),
                    badge: s.badge.clone(),
                    changelog_style: normalize_changelog_style(s.changelog_style.as_deref())
                        .unwrap_or_else(|| p_style.clone()),
                })
                .collect(),
            url_patterns: provider.provider.url_patterns.clone(),
            id_patterns: provider.provider.id_patterns.clone(),
        });
    }
    out
}

/// 已启用插件提供的启动器清单（含配置就绪状态），供「编辑档案 → 插件配置」渲染与保存校验。
///
/// `configured = false` 表示该启动器 `required_config` 中有键未配置（`trim()` 后为空），
/// 前端应禁用勾选并提示前往「设置 → 扩展插槽」补全。
pub fn list_active_launchers(db: &Db) -> AppResult<Vec<LauncherInfo>> {
    let reg = snapshot_registry();
    let mut out: Vec<LauncherInfo> = Vec::with_capacity(reg.launchers.len());
    for active in &reg.launchers {
        let Some(plugin) = reg.plugins.iter().find(|p| p.id == active.plugin_id) else {
            continue;
        };
        let config = build_config(db, &plugin.manifest)?;
        let mut missing_config_keys: Vec<String> = Vec::new();
        for key in &active.launcher.required_config {
            if config_setting(&config, key).trim().is_empty() {
                missing_config_keys.push(key.clone());
            }
        }
        out.push(LauncherInfo {
            key: format!("{}:{}", active.plugin_id, active.launcher.id),
            plugin_id: active.plugin_id.clone(),
            plugin_name: active.plugin_name.clone(),
            launcher_id: active.launcher.id.clone(),
            label: active.launcher.label.clone(),
            description: active.launcher.description.clone(),
            layer: active.launcher.layer.clone(),
            cwd: active.launcher.cwd.clone(),
            supported_exts: active.launcher.supported_exts.clone(),
            require_game_exe: active.launcher.require_game_exe,
            monitor_mode: active.launcher.monitor.mode.clone(),
            start_timeout_secs: active.launcher.monitor.start_timeout_secs,
            configured: missing_config_keys.is_empty(),
            missing_config_keys,
        });
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// 读取插件配置项并按字符串返回（协议 §3：`boolean` → `"true"` / `"false"`；缺失 → 空串）。
pub(crate) fn config_setting(config: &Value, key: &str) -> String {
    match config.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "true" } else { "false" }.to_string(),
        Some(other) => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// v0.7.0 v2：分层启动链求值（协议 §3 / §3.1）
// ---------------------------------------------------------------------------

/// `{{target_args}}`：唯一允许的「数组展开」占位符，只能作为独立参数元素使用。
const TARGET_ARGS: &str = "{{target_args}}";
/// 系统路径长度提示边界（沿用直启口径）
const MAX_EXE_PATH_CHARS: usize = 260;

/// 启动链求值结果：拉起外部工具所需的程序 / 参数 / 工作目录 / 监控口径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLaunchCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// `version_dir`（按版本目录前缀计活计时）或 `none`（不计时）
    pub monitor_mode: String,
    /// 本次会话的 `starting` 超时秒数（链中最大值，下限 45s）
    pub start_timeout_secs: i64,
}

/// 单层启动器的求值上下文（占位符取值来源，协议 §3）。
struct EvalContext<'a> {
    /// `{{exe}}`：游戏生效启动项的绝对路径
    exe: Option<&'a Path>,
    /// `{{target_exe}}`：下一层要执行的可执行文件（最内层时 = `{{exe}}`）
    target_exe: Option<&'a Path>,
    /// `{{exe_dir}}`：游戏启动项所在目录
    exe_dir: Option<&'a Path>,
    /// `{{version_dir}}`：版本层根目录
    version_dir: &'a Path,
    /// `{{config.<key>}}`：本层启动器所属插件配置
    config: &'a Value,
}

impl EvalContext<'_> {
    fn resolve(&self, name: &str) -> AppResult<String> {
        let path_of = |value: Option<&Path>, label: &str| -> AppResult<String> {
            value
                .map(|p| p.to_string_lossy().to_string())
                .ok_or_else(|| {
                    AppError::InvalidInput(format!(
                        "占位符 {{{{{label}}}}} 不可用：该版本未指定游戏启动项"
                    ))
                })
        };
        match name {
            "exe" => path_of(self.exe, "exe"),
            "target_exe" => path_of(self.target_exe, "target_exe"),
            "exe_dir" => path_of(self.exe_dir, "exe_dir"),
            "version_dir" => Ok(self.version_dir.to_string_lossy().to_string()),
            "target_args" => Err(AppError::InvalidInput(
                "{{target_args}} 只能作为独立参数元素使用，不得与其他字符拼接".into(),
            )),
            _ => match name.strip_prefix("config.") {
                Some(key) if !key.is_empty() => Ok(config_setting(self.config, key)),
                _ => Err(AppError::InvalidInput(format!(
                    "启动器参数含未知占位符 {{{{{name}}}}}（可用：{{{{exe}}}} / {{{{target_exe}}}} / {{{{target_args}}}} / {{{{exe_dir}}}} / {{{{version_dir}}}} / {{{{config.<key>}}}}）"
                ))),
            },
        }
    }
}

/// 单字符串模板求值：只在单个 argv 槽位内替换占位符，绝不做二次空格拆分（协议 §3 硬约束）。
fn eval_template(tpl: &str, ctx: &EvalContext) -> AppResult<String> {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find("}}").ok_or_else(|| {
            AppError::InvalidInput(format!("启动器参数模板占位符未闭合：{tpl}"))
        })?;
        let name = after[..end].trim();
        out.push_str(&ctx.resolve(name)?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// 某一层的求值结果（cwd / monitor 合并依据）
struct LayerEval {
    layer: String,
    cwd: String,
    tool_exe: PathBuf,
}

/// 启动器所属插件的当前配置（`settings_schema.default` 兜底 + 已保存值覆盖）。
fn launcher_plugin_config(
    db: &Db,
    reg: &Registry,
    launcher: &ActiveLauncher,
) -> AppResult<Value> {
    let plugin = reg
        .plugins
        .iter()
        .find(|p| p.id == launcher.plugin_id)
        .ok_or_else(|| {
            AppError::InvalidInput(format!(
                "启动器所属插件未启用：{}（请到「设置 → 扩展插槽」检查）",
                launcher.plugin_id
            ))
        })?;
    build_config(db, &plugin.manifest)
}

/// 求值一条分层启动链（协议 §3.1），返回可直接 `spawn` 的命令。
///
/// 顺序约定：`env`（外）→ `hook`（内）→ 游戏本体 `{{exe}}`；用户勾选顺序不影响结果。
/// 所有校验失败一律返回可读错误，**禁止**静默替换占位符或跳过校验。
pub fn resolve_launcher_chain(
    db: &Db,
    launcher_keys: &[String],
    game_exe: Option<&Path>,
    version_dir: &Path,
) -> AppResult<ResolvedLaunchCommand> {
    let empty_chain = || {
        AppError::InvalidInput(
            "该版本未选择任何启动器，请先在「编辑档案 → 插件配置」勾选启动器".into(),
        )
    };
    if launcher_keys.is_empty() {
        return Err(empty_chain());
    }
    let reg = snapshot_registry();

    // 1) 启动器必须存在且所属插件已启用
    let mut picked: Vec<&ActiveLauncher> = Vec::new();
    for raw in launcher_keys {
        let key = raw.trim();
        if key.is_empty() {
            continue;
        }
        let Some((plugin_id, launcher_id)) = key.split_once(':') else {
            return Err(AppError::InvalidInput(format!(
                "启动器标识格式错误：{key}（应为 <plugin_id>:<launcher_id>）"
            )));
        };
        let found = reg
            .launchers
            .iter()
            .find(|l| l.plugin_id == plugin_id && l.launcher.id == launcher_id)
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "启动器不存在或所属插件未启用：{key}（请到「设置 → 扩展插槽」检查插件）"
                ))
            })?;
        if !picked
            .iter()
            .any(|p| p.plugin_id == found.plugin_id && p.launcher.id == found.launcher.id)
        {
            picked.push(found);
        }
    }
    if picked.is_empty() {
        return Err(empty_chain());
    }

    // 2) 互斥校验（协议 §3.1.2）
    let standalone_count = picked
        .iter()
        .filter(|l| l.launcher.layer == "standalone")
        .count();
    if standalone_count > 0 && picked.len() > 1 {
        return Err(AppError::InvalidInput(
            "独立模式启动器不可与其他启动器组合，请只保留 1 项".into(),
        ));
    }
    let hook_count = picked
        .iter()
        .filter(|l| l.launcher.layer == "hook")
        .count();
    if hook_count > 1 {
        return Err(AppError::InvalidInput(
            "注入层（hook）启动器同一版本最多勾选 1 个".into(),
        ));
    }

    // 3) required_config 必须已配置非空
    let mut configs: HashMap<String, Value> = HashMap::new();
    for l in &picked {
        let config = launcher_plugin_config(db, &reg, l)?;
        let missing: Vec<String> = l
            .launcher
            .required_config
            .iter()
            .filter(|key| config_setting(&config, key).trim().is_empty())
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "启动器「{}」尚未配置：{}，请前往「设置 → 扩展插槽」补全",
                l.launcher.label,
                missing.join("、")
            )));
        }
        configs.insert(l.plugin_id.clone(), config);
    }

    // 4) 排层：env（外）→ hook（内），同层保持用户勾选顺序；standalone 自成单层链
    let mut ordered: Vec<&ActiveLauncher> = Vec::new();
    for layer in ["env", "hook"] {
        for l in &picked {
            if l.launcher.layer == layer {
                ordered.push(l);
            }
        }
    }
    if ordered.is_empty() {
        ordered = picked.clone();
    }

    // 5) 游戏启动项前置校验（长度 / 存在性 / 扩展名白名单）
    let needs_game_exe = ordered.iter().any(|l| l.launcher.require_game_exe);
    if needs_game_exe {
        let exe = game_exe.ok_or(AppError::LaunchNoExecutable)?;
        if exe.to_string_lossy().chars().count() > MAX_EXE_PATH_CHARS {
            return Err(AppError::LaunchFailed(
                "启动项路径超过系统 260 字符限制，游戏可能无法启动".into(),
            ));
        }
        if !exe.is_file() {
            return Err(AppError::LaunchFailed(
                "启动项文件不存在，请检查文件是否完整".into(),
            ));
        }
        let ext = exe
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        for l in &ordered {
            let exts = &l.launcher.supported_exts;
            if !exts.is_empty()
                && !exts
                    .iter()
                    .any(|s| s.trim_start_matches('.').eq_ignore_ascii_case(&ext))
            {
                return Err(AppError::InvalidInput(format!(
                    "启动器「{}」不支持 .{} 启动项（允许：{}）",
                    l.launcher.label,
                    ext,
                    exts.join(" / ")
                )));
            }
        }
    } else if game_exe.is_none() {
        // 无游戏启动项时只允许「独立模式 + 不要求 game_exe」（如仅打开 MTool 主页）
        let only_standalone = ordered.len() == 1 && ordered[0].launcher.layer == "standalone";
        if !only_standalone {
            return Err(AppError::LaunchNoExecutable);
        }
    }

    // 6) 从内向外逐层求值：最内层目标是游戏启动项本身
    let exe_dir = game_exe.and_then(|p| p.parent());
    let mut cur_exe: Option<PathBuf> = game_exe.map(|p| p.to_path_buf());
    let mut cur_args: Vec<String> = Vec::new();
    let mut layers: Vec<LayerEval> = Vec::new();

    for l in ordered.iter().rev() {
        let config = configs
            .get(&l.plugin_id)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let ctx = EvalContext {
            exe: game_exe,
            target_exe: cur_exe.as_deref(),
            exe_dir,
            version_dir,
            config: &config,
        };

        // executable：求值 → 空值 / 文件不存在一律拦截
        let tool_raw = eval_template(&l.launcher.executable, &ctx)?;
        let tool_str = tool_raw.trim();
        if tool_str.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "启动器「{}」的工具路径为空，请前往「设置 → 扩展插槽」配置",
                l.launcher.label
            )));
        }
        let tool_exe = PathBuf::from(tool_str);
        if !tool_exe.is_file() {
            return Err(AppError::InvalidInput(format!(
                "启动器「{}」的工具不存在：{}，请前往「设置 → 扩展插槽」检查路径",
                l.launcher.label,
                tool_exe.display()
            )));
        }

        // args：条件参数组 · 单槽位模板替换 · `{{target_args}}` 原地展开
        let mut next_args: Vec<String> = Vec::new();
        for item in &l.launcher.args {
            match item {
                LauncherArgItem::Literal(tpl) => {
                    if tpl == TARGET_ARGS {
                        next_args.extend(cur_args.iter().cloned());
                    } else {
                        next_args.push(eval_template(tpl, &ctx)?);
                    }
                }
                LauncherArgItem::Conditional { when_set, values } => {
                    let Some(key) = when_set.trim().strip_prefix("config.") else {
                        return Err(AppError::InvalidInput(format!(
                            "启动器「{}」的条件参数 when_set 仅支持 config.<key>：{when_set}",
                            l.launcher.label
                        )));
                    };
                    if config_setting(&config, key).trim().is_empty() {
                        continue;
                    }
                    for value in values {
                        if value == TARGET_ARGS {
                            next_args.extend(cur_args.iter().cloned());
                        } else {
                            next_args.push(eval_template(value, &ctx)?);
                        }
                    }
                }
            }
        }

        layers.push(LayerEval {
            layer: l.launcher.layer.clone(),
            cwd: l.launcher.cwd.clone(),
            tool_exe: tool_exe.clone(),
        });
        cur_exe = Some(tool_exe);
        cur_args = next_args;
    }

    let program = cur_exe.ok_or_else(|| AppError::InvalidInput("启动链为空".into()))?;
    // `layers` 的入链顺序 = 从内向外求值顺序：index 0 为最内层（最贴近游戏本体）
    let innermost = layers
        .first()
        .ok_or_else(|| AppError::InvalidInput("启动链为空".into()))?;
    let dir_of = |p: &Path| -> PathBuf {
        p.parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| version_dir.to_path_buf())
    };

    // 7) cwd 合并（协议 §3.1.3）：hook 声明 tool_dir 时以其工具目录为准，否则取最内层启动器的 cwd
    let cwd = if let Some(hook) = layers
        .iter()
        .find(|l| l.layer == "hook" && l.cwd == "tool_dir")
    {
        dir_of(&hook.tool_exe)
    } else {
        match innermost.cwd.as_str() {
            "tool_dir" => dir_of(&innermost.tool_exe),
            "version_dir" => version_dir.to_path_buf(),
            _ => exe_dir
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| version_dir.to_path_buf()),
        }
    };

    // 8) monitor 合并（协议 §3.1.4）：standalone + none 才不计时，否则取链中最大超时（下限 45s）
    let only_standalone = ordered.len() == 1 && ordered[0].launcher.layer == "standalone";
    let monitor_mode = if only_standalone && ordered[0].launcher.monitor.mode == "none" {
        "none".to_string()
    } else {
        "version_dir".to_string()
    };
    let start_timeout_secs = ordered
        .iter()
        .map(|l| l.launcher.monitor.start_timeout_secs)
        .max()
        .unwrap_or(45)
        .max(45);

    Ok(ResolvedLaunchCommand {
        program,
        args: cur_args,
        cwd,
        monitor_mode,
        start_timeout_secs,
    })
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
                    color: None,
                    plugin_color: None,
                    tags: Vec::new(),
                },
            );
        }
        let group = group_map.get_mut(&genre.category).unwrap();
        if let Some(plugin_id) = &genre.plugin {
            let badge = plugin_badge(&reg, plugin_id);
            let color = plugin_group_color(&reg, plugin_id, &genre.category);
            let plugin_color = plugin_default_color(&reg, plugin_id);
            if group.plugin_id.is_none() {
                group.plugin_id = Some(plugin_id.clone());
                group.badge = Some(badge);
                group.color = color;
                group.plugin_color = plugin_color;
            } else if group.plugin_id.as_deref() != Some(plugin_id.as_str()) {
                // 组内混合来源：不挂单一插件徽章与颜色
                group.plugin_id = None;
                group.badge = None;
                group.color = None;
                group.plugin_color = None;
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

fn plugin_default_color(reg: &Registry, plugin_id: &str) -> Option<String> {
    reg.plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .and_then(|p| p.manifest.capabilities.catalog.as_ref())
        .and_then(|c| c.color.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn plugin_group_color(reg: &Registry, plugin_id: &str, category: &str) -> Option<String> {
    let cap = reg
        .plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .and_then(|p| p.manifest.capabilities.catalog.as_ref());
    cap.and_then(|c| c.group_colors.get(category))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| plugin_default_color(reg, plugin_id))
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
    meta.source_url = text("source_url");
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

/// 当前是否存在至少一个已启用的存档探测器插件
pub fn has_active_save_detectors() -> bool {
    !snapshot_registry().save_detectors.is_empty()
}

/// 依次调用全部已启用的 `save_detectors` 插件（单次硬超时 5s，出错/超时仅记日志并跳过）。
pub fn run_save_detectors(
    db: &Db,
    version_dir: &Path,
    exe_path: Option<&Path>,
    game_name: &str,
    known_folders: &HashMap<String, String>,
) -> Vec<SaveDetectorOutcome> {
    let reg = snapshot_registry();
    if reg.save_detectors.is_empty() {
        return Vec::new();
    }
    let python = match detect_python(db) {
        Ok(p) if p.available => p,
        Ok(_) => {
            crate::logger::warn("save_watch", "未检测到可用 Python，跳过存档探测插件");
            return Vec::new();
        }
        Err(e) => {
            crate::logger::warn("save_watch", &format!("检测 Python 环境失败，跳过存档探测插件: {e}"));
            return Vec::new();
        }
    };

    let mut outcomes = Vec::new();
    for item in &reg.save_detectors {
        let cfg = reg
            .plugins
            .iter()
            .find(|p| p.id == item.plugin_id)
            .and_then(|p| build_config(db, &p.manifest).ok())
            .unwrap_or_else(|| json!({}));

        let payload = json!({
            "action": "detect",
            "version_dir": version_dir.to_string_lossy(),
            "exe_path": exe_path.map(|p| p.to_string_lossy().to_string()),
            "game_name": game_name,
            "known_folders": known_folders,
            "config": cfg,
        });
        let input = payload.to_string();
        let out = match run_cli(&python, &item.detector.entry, &item.dir, &input, SAVE_DETECT_TIMEOUT) {
            Ok(o) => o,
            Err(e) => {
                let msg = format!("[{}] 调用失败: {e}", item.detector.label);
                record_log(&item.plugin_id, msg.clone());
                crate::logger::warn("save_watch", &msg);
                continue;
            }
        };
        if !out.ok {
            let reason = if out.timed_out {
                "执行超时".to_string()
            } else {
                format!("退出码 {:?}", out.code)
            };
            let msg = format!("[{}] {reason}: {}", item.detector.label, out.stderr.trim());
            record_log(&item.plugin_id, msg.clone());
            crate::logger::warn("save_watch", &msg);
            continue;
        }
        match parse_last_json(&out.stdout)
            .and_then(|v| serde_json::from_value::<SaveDetectorOutcome>(v).map_err(|e| AppError::Internal(e.to_string())))
        {
            Ok(parsed) => outcomes.push(parsed),
            Err(e) => {
                let msg = format!("[{}] 输出解析失败: {e}", item.detector.label);
                record_log(&item.plugin_id, msg.clone());
                crate::logger::warn("save_watch", &msg);
            }
        }
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 进程级互斥锁：`cargo test` 默认多线程并行，插件扫描会改写全局激活词表 / 动态映射 / 注册表，
    /// 不加锁时并发用例会互相关闭对方刚建立的全局状态（偶发失败）。所有用例入口首行加锁。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

    const LAUNCHER_MANIFEST: &str = r#"{
  "schema_version": 1,
  "id": "test-launcher-pack",
  "name": "测试启动器包",
  "version": "0.1.0",
  "description": "启动器单测",
  "capabilities": {
    "launchers": [
      {
        "id": "le_run",
        "label": "用 LE 启动",
        "layer": "env",
        "executable": "{{config.le_proc_path}}",
        "args": [
          { "when_set": "config.profile_guid", "values": ["-runas", "{{config.profile_guid}}"] },
          "{{target_exe}}",
          "{{target_args}}"
        ],
        "cwd": "exe_dir",
        "supported_exts": ["exe"],
        "required_config": ["le_proc_path"]
      },
      {
        "id": "manual",
        "label": "仅打开工具主页",
        "layer": "standalone",
        "executable": "{{config.tool_path}}",
        "args": [],
        "cwd": "tool_dir",
        "require_game_exe": false,
        "required_config": ["tool_path"],
        "monitor": { "mode": "none" }
      },
      { "id": "bad_layer", "label": "非法分层", "layer": "outer", "executable": "x.exe" }
    ]
  },
  "settings_schema": [
    { "key": "le_proc_path", "label": "LEProc", "type": "file", "default": "", "file_filters": ["exe"] },
    { "key": "profile_guid", "label": "GUID", "type": "text", "default": "" },
    { "key": "tool_path", "label": "工具", "type": "file", "default": "", "file_filters": ["exe"] }
  ]
}"#;

    /// v0.7.0 v2：`capabilities.launchers` 解析、默认值填充、非法分层拦截与配置就绪判定
    #[test]
    fn launchers_parsed_with_defaults_and_config_state() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let root = temp_dir("launchers");
        let db = temp_db(&root);
        write_plugin(
            &root,
            "test-launcher-pack",
            &[("plugin.json", LAUNCHER_MANIFEST)],
        );
        let infos = scan_root(&db, &root).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].launchers.len(), 3, "PluginInfo 应暴露声明的启动器");
        assert_eq!(
            infos[0].settings_schema[0].file_filters,
            vec!["exe".to_string()],
            "file 设置项的 file_filters 应解析"
        );

        let log = last_log("test-launcher-pack").unwrap_or_default();
        assert!(log.contains("layer=outer"), "非法分层应记录拦截原因：{log}");

        let list = list_active_launchers(&db).unwrap();
        assert_eq!(list.len(), 2, "非法分层启动器不得进入注册表");
        let le = list
            .iter()
            .find(|l| l.key == "test-launcher-pack:le_run")
            .expect("env 启动器应可查询");
        assert_eq!(le.layer, "env");
        assert_eq!(le.cwd, "exe_dir");
        assert_eq!(le.supported_exts, vec!["exe".to_string()]);
        assert!(le.require_game_exe, "require_game_exe 缺省 true");
        assert_eq!(le.monitor_mode, "version_dir", "monitor.mode 缺省 version_dir");
        assert_eq!(le.start_timeout_secs, 45, "start_timeout_secs 缺省 45");
        assert!(!le.configured, "required_config 未配置时应标记未就绪");
        assert_eq!(le.missing_config_keys, vec!["le_proc_path".to_string()]);

        let manual = list
            .iter()
            .find(|l| l.key == "test-launcher-pack:manual")
            .expect("standalone 启动器应可查询");
        assert_eq!(manual.layer, "standalone");
        assert_eq!(manual.monitor_mode, "none");
        assert!(!manual.require_game_exe);

        // 补齐插件配置后该启动器变为就绪
        db.set_setting(
            "plugin_config_test-launcher-pack",
            r#"{"le_proc_path":"D:/LE/LEProc.exe"}"#,
        )
        .unwrap();
        let list = list_active_launchers(&db).unwrap();
        let le = list
            .iter()
            .find(|l| l.key == "test-launcher-pack:le_run")
            .unwrap();
        assert!(le.configured);
        assert!(le.missing_config_keys.is_empty());
    }

    // ---- v0.7.0 v2：分层启动链求值（协议 §3 / §3.1） ----

    /// 启动链测试包：LE（env，可选 -runas）、MTool（hook，tool_dir）、MTool 主页（standalone, none），
    /// 另有两项故意写错的参数模板用于验证求值硬约束。
    const CHAIN_MANIFEST: &str = r#"{
  "schema_version": 1,
  "id": "chain-pack",
  "name": "链式启动测试包",
  "version": "0.1.0",
  "capabilities": {
    "launchers": [
      {
        "id": "le_run",
        "label": "LE 启动",
        "layer": "env",
        "executable": "{{config.le_proc_path}}",
        "args": [
          { "when_set": "config.profile_guid", "values": ["-runas", "{{config.profile_guid}}"] },
          "{{target_exe}}",
          "{{target_args}}"
        ],
        "cwd": "exe_dir",
        "supported_exts": ["exe"],
        "required_config": ["le_proc_path"],
        "monitor": { "mode": "version_dir", "start_timeout_secs": 45 }
      },
      {
        "id": "mtool_direct",
        "label": "MTool 启动游戏",
        "layer": "hook",
        "executable": "{{config.mtool_path}}",
        "args": ["{{exe}}"],
        "cwd": "tool_dir",
        "supported_exts": ["exe"],
        "required_config": ["mtool_path"],
        "monitor": { "mode": "version_dir", "start_timeout_secs": 120 }
      },
      {
        "id": "mtool_manual",
        "label": "仅打开 MTool 主页",
        "layer": "standalone",
        "executable": "{{config.mtool_path}}",
        "args": [],
        "cwd": "tool_dir",
        "require_game_exe": false,
        "required_config": ["mtool_path"],
        "monitor": { "mode": "none" }
      },
      {
        "id": "le_run_vdir",
        "label": "LE（version_dir）",
        "layer": "env",
        "executable": "{{config.le_proc_path}}",
        "args": ["{{target_exe}}", "{{target_args}}"],
        "cwd": "version_dir",
        "required_config": ["le_proc_path"],
        "monitor": { "mode": "version_dir", "start_timeout_secs": 45 }
      },
      {
        "id": "mtool_exe_dir",
        "label": "MTool（exe_dir）",
        "layer": "hook",
        "executable": "{{config.mtool_path}}",
        "args": ["{{exe}}"],
        "cwd": "exe_dir",
        "required_config": ["mtool_path"],
        "monitor": { "mode": "version_dir", "start_timeout_secs": 60 }
      },
      {
        "id": "mtool_vdir",
        "label": "MTool（version_dir）",
        "layer": "hook",
        "executable": "{{config.mtool_path}}",
        "args": ["{{exe}}"],
        "cwd": "version_dir",
        "required_config": ["mtool_path"],
        "monitor": { "mode": "version_dir", "start_timeout_secs": 60 }
      },
      {
        "id": "bad_placeholder",
        "label": "坏占位符",
        "layer": "env",
        "executable": "{{config.le_proc_path}}",
        "args": ["--flag={{nope}}"]
      },
      {
        "id": "bad_target_args",
        "label": "拼接 target_args",
        "layer": "env",
        "executable": "{{config.le_proc_path}}",
        "args": ["--wrap={{target_args}}"]
      }
    ]
  },
  "settings_schema": [
    { "key": "le_proc_path", "label": "LEProc", "type": "file", "default": "", "file_filters": ["exe"] },
    { "key": "profile_guid", "label": "GUID", "type": "text", "default": "" },
    { "key": "mtool_path", "label": "MTool", "type": "file", "default": "", "file_filters": ["exe"] }
  ]
}"#;

    /// 造启动链环境：插件包 + 工具 / 游戏启动项落盘（求值要求 `is_file`），返回
    /// `(db, root, le_proc, mtool, game_exe)`；`write_config = false` 用于验证 `required_config` 拦截。
    ///
    /// 版本层根 = `<root>/ver`，游戏启动项落在 `<root>/ver/bin/Game.exe`，
    /// 以便区分 `exe_dir`（`ver/bin`）与 `version_dir`（`ver`）两种 cwd 口径。
    fn chain_env(
        tag: &str,
        guid: &str,
        write_config: bool,
    ) -> (Db, PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = temp_dir(&format!("chain_{tag}"));
        let db = temp_db(&root);
        write_plugin(&root, "chain-pack", &[("plugin.json", CHAIN_MANIFEST)]);
        scan_root(&db, &root).unwrap();

        let tools = root.join("tools");
        let bin = root.join("ver").join("bin");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let le = tools.join("LEProc.exe");
        let mtool = tools.join("MTool.exe");
        let game = bin.join("Game.exe");
        for file in [&le, &mtool, &game] {
            fs::write(file, b"x").unwrap();
        }
        if write_config {
            let config = json!({
                "le_proc_path": le.to_string_lossy(),
                "profile_guid": guid,
                "mtool_path": mtool.to_string_lossy(),
            });
            db.set_setting("plugin_config_chain-pack", &config.to_string())
                .unwrap();
        }
        (db, root, le, mtool, game)
    }

    /// 单层 LE：`{{target_exe}}` 即游戏启动项，未配 GUID 时不追加 `-runas`
    #[test]
    fn chain_single_env_launcher_without_guid() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, le, _mtool, game) = chain_env("le_plain", "", true);
        let version_dir = root.join("ver");
        let cmd = resolve_launcher_chain(
            &db,
            &["chain-pack:le_run".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap();
        assert_eq!(cmd.program, le);
        assert_eq!(cmd.args, vec![game.to_string_lossy().to_string()]);
        assert_eq!(
            cmd.cwd,
            game.parent().unwrap(),
            "cwd=exe_dir 即游戏启动项所在目录"
        );
        assert_eq!(cmd.monitor_mode, "version_dir");
        assert_eq!(cmd.start_timeout_secs, 45);
    }

    /// 单层 LE（带 profile_guid）：条件参数组 `-runas <GUID>` 被追加
    #[test]
    fn chain_env_conditional_args_follow_config() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, le, _mtool, game) = chain_env("le_guid", "{9A1B-C2D3}", true);
        let version_dir = root.join("ver");
        let cmd = resolve_launcher_chain(
            &db,
            &["chain-pack:le_run".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap();
        assert_eq!(cmd.program, le);
        assert_eq!(
            cmd.args,
            vec![
                "-runas".to_string(),
                "{9A1B-C2D3}".to_string(),
                game.to_string_lossy().to_string()
            ]
        );
    }

    /// 单层 MTool（hook）：`{{exe}}` 传游戏启动项，cwd 取工具目录
    #[test]
    fn chain_single_hook_launcher_uses_tool_dir() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, _le, mtool, game) = chain_env("mtool_single", "", true);
        let version_dir = root.join("ver");
        let cmd = resolve_launcher_chain(
            &db,
            &["chain-pack:mtool_direct".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap();
        assert_eq!(cmd.program, mtool);
        assert_eq!(cmd.args, vec![game.to_string_lossy().to_string()]);
        assert_eq!(
            cmd.cwd,
            mtool.parent().unwrap(),
            "cwd=tool_dir 应取 MTool 所在目录"
        );
        assert_eq!(cmd.start_timeout_secs, 120);
    }

    /// LE + MTool：即使逆序传入也自动排成 `LEProc.exe -> MTool.exe -> Game.exe`，
    /// 且最终 cwd 继承 hook 的 `tool_dir`
    #[test]
    fn chain_sorts_env_hook_and_inherits_hook_cwd() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, le, mtool, game) = chain_env("le_mtool", "", true);
        let version_dir = root.join("ver");
        let keys = vec![
            "chain-pack:mtool_direct".to_string(),
            "chain-pack:le_run".to_string(),
        ];
        let cmd = resolve_launcher_chain(&db, &keys, Some(&game), &version_dir).unwrap();
        assert_eq!(cmd.program, le, "最外层必须是环境层 LE");
        assert_eq!(
            cmd.args,
            vec![
                mtool.to_string_lossy().to_string(),
                game.to_string_lossy().to_string()
            ],
            "LE 收到 {{target_exe}} = MTool.exe，再展开 MTool 的参数（游戏启动项）"
        );
        assert_eq!(
            cmd.cwd,
            mtool.parent().unwrap(),
            "链内 hook 声明 tool_dir 时以 MTool 目录为最终工作目录"
        );
        assert_eq!(cmd.start_timeout_secs, 120, "取链中最大超时");
    }

    /// 链内没有 `hook` 声明 `tool_dir` 时，cwd 取**最内层**启动器的声明
    /// （排层后最内层是 hook，而非最外层 env）
    #[test]
    fn chain_cwd_falls_back_to_innermost_launcher() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, le, _mtool, game) = chain_env("cwd_inner", "", true);
        let version_dir = root.join("ver");
        let exe_dir = game.parent().unwrap().to_path_buf();

        // 外层 env 声明 version_dir，最内层 hook 声明 exe_dir → 取 hook 的 exe_dir
        let keys = vec![
            "chain-pack:le_run_vdir".to_string(),
            "chain-pack:mtool_exe_dir".to_string(),
        ];
        let cmd = resolve_launcher_chain(&db, &keys, Some(&game), &version_dir).unwrap();
        assert_eq!(cmd.program, le);
        assert_eq!(
            cmd.cwd, exe_dir,
            "最内层 hook 的 cwd=exe_dir 应胜过外层 env 的 version_dir"
        );

        // 外层 env 声明 exe_dir，最内层 hook 声明 version_dir → 取 hook 的 version_dir
        let keys = vec![
            "chain-pack:le_run".to_string(),
            "chain-pack:mtool_vdir".to_string(),
        ];
        let cmd = resolve_launcher_chain(&db, &keys, Some(&game), &version_dir).unwrap();
        assert_eq!(
            cmd.cwd, version_dir,
            "最内层 hook 的 cwd=version_dir 应胜过外层 env 的 exe_dir"
        );
    }

    /// MTool 手动主页：standalone + `monitor.mode = none`，无游戏启动项也可拉起
    #[test]
    fn chain_standalone_manual_without_game_exe() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, _le, mtool, _game) = chain_env("mtool_manual", "", true);
        let version_dir = root.join("ver");
        let cmd = resolve_launcher_chain(
            &db,
            &["chain-pack:mtool_manual".to_string()],
            None,
            &version_dir,
        )
        .unwrap();
        assert_eq!(cmd.program, mtool);
        assert!(cmd.args.is_empty());
        assert_eq!(cmd.cwd, mtool.parent().unwrap());
        assert_eq!(cmd.monitor_mode, "none", "手动主页不计游玩时长");
    }

    /// 未知占位符 / `{{target_args}}` 与其他字符拼接 → 一律报错，禁止静默替换为空
    #[test]
    fn chain_rejects_unknown_and_inlined_placeholders() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;
        let (db, root, _le, _mtool, game) = chain_env("bad_tpl", "", true);
        let version_dir = root.join("ver");

        let err = resolve_launcher_chain(
            &db,
            &["chain-pack:bad_placeholder".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("未知占位符") && err.to_string().contains("nope"),
            "未知占位符应直接报错：{err}"
        );

        let err = resolve_launcher_chain(
            &db,
            &["chain-pack:bad_target_args".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("{{target_args}}"),
            "{{target_args}} 不得与其他字符拼接：{err}"
        );
    }

    /// 互斥与前置校验：standalone 混搭 / 缺失 required_config / 未选启动器 / 启动器不存在
    #[test]
    fn chain_rejects_mutex_and_missing_config() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreGlobal;

        // 缺失 required_config：未写插件配置即拦截
        let (db, root, _le, _mtool, game) = chain_env("no_config", "", false);
        let version_dir = root.join("ver");
        let err = resolve_launcher_chain(
            &db,
            &["chain-pack:le_run".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("尚未配置") && err.to_string().contains("le_proc_path"),
            "缺失配置应提示具体 key：{err}"
        );

        // standalone 不可与其他启动器组合
        let (db, root, _le, _mtool, game) = chain_env("mutex", "", true);
        let version_dir = root.join("ver");
        let err = resolve_launcher_chain(
            &db,
            &[
                "chain-pack:mtool_manual".to_string(),
                "chain-pack:le_run".to_string(),
            ],
            Some(&game),
            &version_dir,
        )
        .unwrap_err();
        assert!(err.to_string().contains("独立模式"), "{err}");

        // 未选择任何启动器
        let err = resolve_launcher_chain(&db, &[], Some(&game), &version_dir).unwrap_err();
        assert!(err.to_string().contains("未选择任何启动器"), "{err}");

        // 启动器不存在 / 插件未启用
        let err = resolve_launcher_chain(
            &db,
            &["ghost-pack:le_run".to_string()],
            Some(&game),
            &version_dir,
        )
        .unwrap_err();
        assert!(err.to_string().contains("启动器不存在"), "{err}");
    }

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
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let value = parse_last_json("日志\n{\"ok\": true}\n").unwrap();
        assert_eq!(value["ok"], true);
        assert!(parse_last_json("没有 JSON").is_err());
        assert!(parse_last_json("").is_err());
    }

    #[test]
    fn catalog_capability_color_deserializes() {
        let without_color: CatalogCapability = serde_json::from_str(
            r#"{"badge": "测试", "tags_file": "tags.json"}"#,
        )
        .unwrap();
        assert_eq!(without_color.color, None);
        assert!(without_color.group_colors.is_empty());

        let with_color: CatalogCapability = serde_json::from_str(
            r##"{"badge": "测试", "tags_file": "tags.json", "color": "#f48fb1", "group_colors": {"角色": "#e879a9"}}"##,
        )
        .unwrap();
        assert_eq!(with_color.color.as_deref(), Some("#f48fb1"));
        assert_eq!(
            with_color.group_colors.get("角色").map(String::as_str),
            Some("#e879a9")
        );
    }

    #[test]
    fn save_detectors_manifest_and_cli_execution() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = RestoreGlobal;

        let dir = temp_dir("save_detector");
        let pdir = dir.join("dummy-detector");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("plugin.json"),
            r#"{
              "schema_version": 1,
              "id": "dummy-detector",
              "name": "Dummy Detector",
              "version": "1.0.0",
              "capabilities": {
                "save_detectors": [
                  {
                    "id": "fp",
                    "label": "Test Fingerprint",
                    "entry": { "script": "detect.py", "args": [] }
                  }
                ]
              }
            }"#,
        )
        .unwrap();
        fs::write(
            pdir.join("detect.py"),
            "import json, sys\nreq = json.loads(sys.stdin.readline())\nprint(json.dumps({'engine': 'Unity', 'save_in_game_dir': False, 'candidates': [{'root_label': 'LocalLow', 'top_dir': 'Studio', 'rel_path': 'Studio\\\\Game', 'full_path': req['version_dir'], 'exists': True}]}))\n",
        )
        .unwrap();

        let db = Db::open(&dir.join("test.db")).unwrap();
        let infos = scan_root(&db, &dir).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].save_detectors.len(), 1);
        assert!(has_active_save_detectors());

        let python = detect_python(&db).unwrap();
        if python.available {
            let kf = HashMap::from([("LocalLow".to_string(), dir.to_string_lossy().to_string())]);
            let outcomes = run_save_detectors(&db, &dir, None, "TestGame", &kf);
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].engine.as_deref(), Some("Unity"));
            assert_eq!(outcomes[0].candidates.len(), 1);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_changelog_style_defaults_and_overrides() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = RestoreGlobal;

        let dir = temp_dir("changelog_style");
        let pdir = dir.join("style-plugin");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("plugin.json"),
            r#"{
              "schema_version": 1,
              "id": "style-plugin",
              "name": "Style Plugin",
              "version": "1.0.0",
              "capabilities": {
                "providers": [
                  {
                    "id": "prov_default",
                    "label": "Default Provider",
                    "entry": { "script": "main.py", "args": [] }
                  },
                  {
                    "id": "prov_article",
                    "label": "Article Provider",
                    "changelog_style": "article",
                    "sub_sources": [
                      { "id": "sub_inherit", "badge": "A" },
                      { "id": "sub_compact", "badge": "C", "changelog_style": "compact" }
                    ],
                    "entry": { "script": "main.py", "args": [] }
                  }
                ]
              }
            }"#,
        )
        .unwrap();

        let db = Db::open(&dir.join("test.db")).unwrap();
        let infos = scan_root(&db, &dir).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].providers[0].changelog_style, "compact");
        assert_eq!(infos[0].providers[1].changelog_style, "article");
        assert_eq!(infos[0].providers[1].sub_sources[0].changelog_style, "article");
        assert_eq!(infos[0].providers[1].sub_sources[1].changelog_style, "compact");

        let dtos = active_providers();
        assert_eq!(dtos.len(), 2);
        assert_eq!(dtos[0].changelog_style, "compact");
        assert_eq!(dtos[1].changelog_style, "article");
        assert_eq!(dtos[1].sub_sources[0].changelog_style, "article");
        assert_eq!(dtos[1].sub_sources[1].changelog_style, "compact");

        let _ = fs::remove_dir_all(&dir);
    }
}
