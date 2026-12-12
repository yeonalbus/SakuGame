//! v0.4.0：规范有限集词表（年龄分级 3 / 作品类型 25 / 官方标签 408）。
//!
//! 词表以仓库根 `shared/catalog/catalog.json` 为唯一事实源：
//! Rust 侧 `include_str!` 编译期内嵌，前端直接静态 `import` 同一份 JSON，
//! 二者不通过网络或 IPC 同步。生成脚本见 `_local/Metadata/gen_catalog_040.py`（不入库）。
//!
//! 本模块只提供「读 + 校验 + 归一化」，不承担任何抓取逻辑。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use serde::Deserialize;

use crate::models::TagItem;

/// 编译期内嵌的规范词表（与前端 import 的是同一份文件）。
const CATALOG_JSON: &str = include_str!("../../shared/catalog/catalog.json");

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AgeCategory {
    pub id: String,
    pub code: i32,
    pub name: String,
    #[serde(default)]
    pub ja_name: String,
    #[serde(default)]
    pub en_name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct WorkType {
    pub code: String,
    pub category: String,
    pub is_game: bool,
    pub name: String,
    #[serde(default)]
    pub ja_name: String,
    #[serde(default)]
    pub en_name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Genre {
    /// 词条 ID：原 3 位数字（如 `"326"`）或 v0.4.0 新增 Steam 词条 `st_<tagid>`（如 `"st_1628"`）
    pub id: String,
    /// 语义分组名：公开 5 大组之一（玩法与机制 / 题材与世界观 / 美术与视角 / 氛围与叙事 / 模式与特性）
    /// 或 R18 6 组之一（角色 / 制服·衣着·职业 / 外貌·身体特征 / 玩法·H倾向 / 物品·道具 / R-18G·猎奇）；
    /// `scope == "extra"` 时为 `"extra"`
    pub category: String,
    /// 词条可见范围：`core` 公开本体通用词 / `r18` R18 扩展插槽词 / `extra` 女性向词（UI 彻底隐藏）
    #[serde(default = "default_scope")]
    pub scope: String,
    /// 仅 `girls/bl` 区独有的女性向词条（UI 彻底隐藏，历史数据原样保留）
    #[serde(default)]
    pub is_extra_zone: bool,
    /// 展示名（官方原名 / Steam 官方中文名，如「像素」）
    pub name: String,
    /// 官方现行名（部分已被合规化，如「科幻」）
    #[serde(default)]
    pub compliance_name: String,
    #[serde(default)]
    pub ja_name: String,
    #[serde(default)]
    pub en_name: String,
    /// 可检索别名（原名 / 合规名 / 日文 / 英文 + 按 `/`·`・` 拆分的子串）
    #[serde(default)]
    pub aliases: Vec<String>,
    /// 词条来源插件 id（`None` = 公开本体词表；v0.4.0 插件引擎合并时写入）
    #[serde(default)]
    pub plugin: Option<String>,
}

fn default_scope() -> String {
    "core".to_string()
}

#[derive(Debug, Deserialize, Default)]
struct GroupsDef {
    #[serde(default)]
    core: Vec<String>,
    #[serde(default)]
    r18: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    age_categories: Vec<AgeCategory>,
    work_types: Vec<WorkType>,
    genres: Vec<Genre>,
    #[serde(default)]
    groups: GroupsDef,
}

/// 已索引的规范词表（core ∪ 运行时插件词表）。
#[derive(Clone)]
pub struct Catalog {
    pub age_categories: Vec<AgeCategory>,
    pub work_types: Vec<WorkType>,
    pub genres: Vec<Genre>,
    /// 公开 5 大组顺序（词表 JSON 的 `groups.core`）
    pub core_groups: Vec<String>,
    /// R18 6 组顺序（词表 JSON 的 `groups.r18`）
    pub r18_groups: Vec<String>,
    /// 语义分组出现顺序（公开 5 大组在前、R18 6 组在后；插件追加组排末尾）
    category_order: Vec<String>,
    by_id: HashMap<String, usize>,
    by_alias: HashMap<String, usize>,
}

/// 别名归一化：去首尾空白、转小写、剥离分隔符与空白（中英日混排统一口径）。
fn normalize_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .filter(|c| !matches!(c, '・' | '／' | '「' | '」'))
        .collect()
}

impl Catalog {
    fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        let file: CatalogFile = serde_json::from_str(raw)?;
        Ok(Self::build(
            file.age_categories,
            file.work_types,
            file.genres,
            file.groups.core,
            file.groups.r18,
        ))
    }

    /// 用给定词条重建全部索引（自包含构造，插件引擎合并词表时复用）。
    fn build(
        age_categories: Vec<AgeCategory>,
        work_types: Vec<WorkType>,
        genres: Vec<Genre>,
        core_groups: Vec<String>,
        r18_groups: Vec<String>,
    ) -> Self {
        let mut category_order: Vec<String> = Vec::new();
        let mut by_id = HashMap::with_capacity(genres.len());
        let mut by_alias: HashMap<String, usize> = HashMap::with_capacity(genres.len() * 4);
        for (idx, genre) in genres.iter().enumerate() {
            if !category_order.iter().any(|c| c == &genre.category) {
                category_order.push(genre.category.clone());
            }
            by_id.entry(genre.id.clone()).or_insert(idx);
            // 别名冲突（如 166 / 478 都叫「短发」）保留词表中先出现者，保证映射稳定
            for alias in &genre.aliases {
                let key = normalize_key(alias);
                if !key.is_empty() {
                    by_alias.entry(key).or_insert(idx);
                }
            }
            let key = normalize_key(&genre.name);
            if !key.is_empty() {
                by_alias.entry(key).or_insert(idx);
            }
            let key = normalize_key(&genre.compliance_name);
            if !key.is_empty() {
                by_alias.entry(key).or_insert(idx);
            }
        }
        Catalog {
            age_categories,
            work_types,
            genres,
            core_groups,
            r18_groups,
            category_order,
            by_id,
            by_alias,
        }
    }

    /// 合并插件追加词条后的新词表（core 词条保持在前，插件词条追加在后）。
    pub fn with_extra_genres(&self, extra: Vec<Genre>) -> Catalog {
        let mut genres = self.genres.clone();
        genres.extend(extra);
        Catalog::build(
            self.age_categories.clone(),
            self.work_types.clone(),
            genres,
            self.core_groups.clone(),
            self.r18_groups.clone(),
        )
    }

    /// 语义分组在词表中首次出现的顺序（公开 5 大组在前、R18 6 组在后；`extra` 词条归入 `extra` 组名）。
    pub fn category_order(&self) -> &[String] {
        &self.category_order
    }

    /// 按 `genre_id` 精确查条目。
    pub fn genre(&self, id: &str) -> Option<&Genre> {
        let key = id.trim();
        let padded = if key.len() == 1 {
            format!("00{key}")
        } else if key.len() == 2 {
            format!("0{key}")
        } else {
            key.to_string()
        };
        self.by_id.get(key).or_else(|| self.by_id.get(&padded)).map(|i| &self.genres[*i])
    }

    /// 展示名（原名）；未知 id 返回 `None`。
    pub fn display_name(&self, id: &str) -> Option<&str> {
        self.genre(id).map(|g| g.name.as_str())
    }

    /// 展示名；未知 id 原样返回（便于排查脏数据，不静默吞掉）。
    pub fn display_name_or_raw(&self, id: &str) -> String {
        self.genre(id)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| id.trim().to_string())
    }

    /// 把「旧中文名 / 合规别名 / 日英别名 / 3 位 id」解析为词表条目。
    ///
    /// 仅用于历史数据迁移与手动补丁归一化；**抓取链路直接写 `genre_id`，禁止走字符串匹配**
    /// （规格 L1.2：Steam `122` 等会与平台同名标签误匹配）。
    pub fn resolve(&self, raw: &str) -> Option<&Genre> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(g) = self.genre(trimmed) {
            return Some(g);
        }
        self.by_alias
            .get(&normalize_key(trimmed))
            .map(|i| &self.genres[*i])
    }

    /// 归一化标签列表：转 `genre_id`、去重、丢弃不在词表内的项（保持出现顺序）。
    pub fn normalize_tag_list(&self, items: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(items.len());
        for item in items {
            let Some(genre) = self.resolve(item) else {
                continue;
            };
            if !out.iter().any(|x| x == &genre.id) {
                out.push(genre.id.clone());
            }
        }
        out
    }

    /// 归一化标签列表（仅放行 UI 可见词条，`scope != "extra"`）：
    /// 转 `genre_id`、去重、丢弃词表外项与女性向词条（规格 §2.1.1-3 可见 ID 白名单校验）。
    pub fn normalize_tag_list_visible(&self, items: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(items.len());
        for item in items {
            let Some(genre) = self.resolve(item) else {
                continue;
            };
            if genre.scope == "extra" {
                continue;
            }
            if !out.iter().any(|x| x == &genre.id) {
                out.push(genre.id.clone());
            }
        }
        out
    }

    /// 词条 `scope`（`core` / `r18` / `extra`；未知 id 返回 `None`）。
    pub fn scope_of(&self, id: &str) -> Option<&str> {
        self.genre(id).map(|g| g.scope.as_str())
    }

    /// 是否属于 UI 彻底隐藏的词条（`scope == "extra"`；未知 id 不视为隐藏）。
    pub fn is_hidden_tag(&self, id: &str) -> bool {
        self.genre(id).map(|g| g.scope == "extra").unwrap_or(false)
    }

    /// `genre_id` 列表 → 展示项列表（未知 / 已迁出词条不展示：禁用插件后扩展标签自动隐藏）。
    ///
    /// 每项携带标准 `genre_id` 与展示名，供详情页标签点击直达筛选；
    /// 按展示名去重保序（同名不同 id 只保留先出现者）。
    pub fn display_tag_items(&self, ids: &[String]) -> Vec<TagItem> {
        let mut out: Vec<TagItem> = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(genre) = self.genre(id) else {
                continue;
            };
            if genre.scope == "extra" {
                continue;
            }
            if !out.iter().any(|x| x.name == genre.name) {
                out.push(TagItem {
                    id: genre.id.clone(),
                    name: genre.name.clone(),
                });
            }
        }
        out
    }

    /// `genre_id` 列表 → 展示名列表（未知 / 已迁出词条不展示：禁用插件后扩展标签自动隐藏）。
    pub fn display_tag_list(&self, ids: &[String]) -> Vec<String> {
        self.display_tag_items(ids)
            .into_iter()
            .map(|i| i.name)
            .collect()
    }

    /// 作品类型：短码 → 条目（`work_type` 字段直接用短码，避免多语言字串漂移）。
    pub fn work_type_by_code(&self, code: &str) -> Option<&WorkType> {
        let key = code.trim().to_ascii_uppercase();
        self.work_types.iter().find(|w| w.code == key)
    }

    /// 作品类型：短码 → 标准中文名。
    pub fn work_type_name(&self, code: &str) -> Option<&str> {
        self.work_type_by_code(code).map(|w| w.name.as_str())
    }

    /// 作品类型：是否为 25 项标准中文名之一。
    pub fn is_work_type_name(&self, name: &str) -> bool {
        let key = name.trim();
        self.work_types.iter().any(|w| w.name == key)
    }

    /// 年龄分级：是否为 3 项标准名之一（`全年龄` / `R15` / `R18`）。
    pub fn is_age_category(&self, name: &str) -> bool {
        let key = name.trim();
        self.age_categories.iter().any(|a| a.name == key)
    }

    /// `product.json` 的 `age_category` 数字码 → 标准名。
    pub fn age_code_to_name(&self, code: i64) -> Option<&str> {
        self.age_categories
            .iter()
            .find(|a| i64::from(a.code) == code)
            .map(|a| a.name.as_str())
    }
}

/// 进程级只读 core 词表单例（编译期内嵌，首次访问时解析，之后零开销）。
pub fn core_catalog() -> &'static Arc<Catalog> {
    static CORE: OnceLock<Arc<Catalog>> = OnceLock::new();
    CORE.get_or_init(|| {
        Arc::new(Catalog::from_json(CATALOG_JSON).expect("内置 catalog.json 解析失败（词表文件损坏）"))
    })
}

/// 当前激活词表（core ∪ 已启用插件词表）；尚未被插件引擎初始化时等同 core（规格 §2.1.1-2）。
pub fn catalog() -> Arc<Catalog> {
    ACTIVE
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| core_catalog().clone())
}

static ACTIVE: RwLock<Option<Arc<Catalog>>> = RwLock::new(None);

/// 插件引擎在启动 / 启停 / 重新扫描后替换激活词表（规格 §2.1.1-2）。
pub fn set_active_catalog(catalog: Catalog) {
    if let Ok(mut guard) = ACTIVE.write() {
        *guard = Some(Arc::new(catalog));
    }
}

// ---------------------------------------------------------------------------
// v0.4.0：三方 Tag 静态映射（规格 L3.3 / L3.4）
// ---------------------------------------------------------------------------

/// 编译期内嵌的 Steam 标签映射表（与 `catalog.json` 同目录，由离线脚本生成）。
const TAG_MAPPINGS_JSON: &str = include_str!("../../shared/catalog/tag_mappings.json");

/// 内置数据源（目前仅 Steam；其他数据源由扩展插件的 provider 提供）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformSource {
    Steam,
}

impl PlatformSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformSource::Steam => "steam",
        }
    }
}

/// 单条映射：`targets: null` = 噪声忽略；`[]` = 无标准词对应项（进 raw_tags）；
/// `["st_122"]` = 映射为词表 id（可一对多）。
#[derive(Debug, Clone, Deserialize)]
pub struct TagMappingEntry {
    pub raw: String,
    pub targets: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TagMappings {
    pub steam: HashMap<String, TagMappingEntry>,
}

/// 进程级只读映射表单例。
pub fn tag_mappings() -> &'static TagMappings {
    static MAPPINGS: OnceLock<TagMappings> = OnceLock::new();
    MAPPINGS.get_or_init(|| {
        serde_json::from_str(TAG_MAPPINGS_JSON).expect("内置 tag_mappings.json 解析失败（映射表损坏）")
    })
}

/// 平台标签归并结果：`tags` 为词表 id，`raw_tags` 为未命中词表的平台原始标签。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergedTags {
    pub tags: Vec<String>,
    pub raw_tags: Vec<String>,
}

/// 按映射表把平台原始标签（`(source_id, 展示名)`）归并为 `tags` / `raw_tags`（规格 L3.4）。
///
/// - 未收录的 source_id 视同 `targets: []`（进 raw_tags，保守兜底）；
/// - `targets` 中的词条若不在当前激活词表内会被丢弃（防映射表污染）。
pub fn merge_platform_tags(source: PlatformSource, items: &[(String, String)]) -> MergedTags {
    merge_platform_tags_by_key(source.as_str(), items)
}

/// 以字符串键合并（v0.4.0：内置源 `steam` 或插件 provider id，
/// 或插件 `providers[].id` / `sub_sources[].id`，见规格 §3.2）。
pub fn merge_platform_tags_by_key(source_key: &str, items: &[(String, String)]) -> MergedTags {
    let catalog = catalog();
    let dynamic = dynamic_mappings()
        .read()
        .ok()
        .and_then(|guard| guard.get(source_key).cloned());
    let table: Option<&HashMap<String, TagMappingEntry>> =
        dynamic.as_ref().or_else(|| static_mapping_table(source_key));
    let mut merged = MergedTags::default();
    for (source_id, raw) in items {
        let entry = table.and_then(|t| t.get(source_id));
        let Some(entry) = entry else {
            // 未收录：保留平台原始展示名（去重）
            let name = raw.trim();
            if !name.is_empty() && !merged.raw_tags.iter().any(|x| x == name) {
                merged.raw_tags.push(name.to_string());
            }
            continue;
        };
        match &entry.targets {
            None => {} // 明确噪声（促销/独占/系统项）：既不进 tags 也不进 raw_tags
            Some(targets) if targets.is_empty() => {
                let name = entry.raw.trim();
                if !name.is_empty() && !merged.raw_tags.iter().any(|x| x == name) {
                    merged.raw_tags.push(name.to_string());
                }
            }
            Some(targets) => {
                for target in targets {
                    if catalog.genre(target).is_none() {
                        continue;
                    }
                    if !merged.tags.iter().any(|x| x == target) {
                        merged.tags.push(target.clone());
                    }
                }
            }
        }
    }
    merged
}

fn static_mapping_table(key: &str) -> Option<&'static HashMap<String, TagMappingEntry>> {
    match key {
        "steam" => Some(&tag_mappings().steam),
        _ => None,
    }
}

fn dynamic_mappings() -> &'static RwLock<HashMap<String, HashMap<String, TagMappingEntry>>> {
    static DYNAMIC: OnceLock<RwLock<HashMap<String, HashMap<String, TagMappingEntry>>>> =
        OnceLock::new();
    DYNAMIC.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 插件引擎在扫描后写入动态映射表（按 provider / sub_source id 建键，规格 §3.2）。
pub fn set_dynamic_mappings(table: HashMap<String, HashMap<String, TagMappingEntry>>) {
    if let Ok(mut guard) = dynamic_mappings().write() {
        *guard = table;
    }
}

/// 按映射表把原始 `source_id` 解析为词表目标（过滤不在当前激活词表的项）。
///
/// 供插件 `fetch` 的 `tags`（可能是原始 `source_tag_ids`，也可能是已映射 id）归一化使用，
/// 规格 §3.3「若插件返回的是原始 source_tag_ids 或已映射 tags 均兼容」。
pub fn mapped_targets(source_key: &str, source_id: &str) -> Vec<String> {
    let dynamic = dynamic_mappings()
        .read()
        .ok()
        .and_then(|guard| guard.get(source_key).cloned());
    let entry = dynamic
        .as_ref()
        .and_then(|t| t.get(source_id).cloned())
        .or_else(|| static_mapping_table(source_key).and_then(|t| t.get(source_id).cloned()));
    let catalog = catalog();
    entry
        .and_then(|e| e.targets)
        .map(|targets| {
            targets
                .into_iter()
                .filter(|t| catalog.genre(t).is_some())
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 作品类型（work_type）与年龄分级（age_category）判定（规格 L3.3）
// ---------------------------------------------------------------------------

/// Steam 年龄分级：`content_descriptors` + 核心成人标签 → `全年龄` / `R15` / `R18`。
pub fn steam_age_category(content_descriptor_ids: &[i64], tag_ids: &[i64]) -> &'static str {
    const ADULT_TAGS: [i64; 4] = [12095, 9130, 5611, 24904];
    let adult = content_descriptor_ids.iter().any(|id| *id == 3 || *id == 4)
        || tag_ids.iter().any(|id| ADULT_TAGS.contains(id));
    if adult {
        return "R18";
    }
    let mild = content_descriptor_ids.iter().any(|id| *id == 1 || *id == 2)
        || tag_ids.iter().any(|id| *id == 6650);
    if mild {
        return "R15";
    }
    "全年龄"
}

/// Steam 作品类型：核心玩法标签高置信度覆写 → `appdetails.genres[].id` 主类型 → 兜底「其他游戏」。
pub fn steam_work_type(genre_ids: &[i64], tag_ids: &[i64]) -> &'static str {
    let has = |id: i64| tag_ids.contains(&id);
    if has(3799) {
        return "电子小说";
    }
    if has(1774) || has(4255) {
        return "射击";
    }
    if has(1664) {
        return "解谜";
    }
    if has(17389) {
        return "桌游";
    }
    if has(1674) {
        return "打字";
    }
    for gid in genre_ids {
        match gid {
            3 => return "角色扮演",
            25 => return "冒险",
            1 => return "动作",
            28 => return "模拟",
            2 => return "模拟",
            4 => return "益智",
            _ => {}
        }
    }
    "其他游戏"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_counts_match_spec() {
        let c = catalog();
        // 公开词表：core 63 + Steam st_ 377 = 440；R18 / 女性向词条已迁出扩展插件
        assert_eq!(c.genres.len(), 440, "公开词表应为 440 条");
        assert_eq!(c.genres.iter().filter(|g| g.scope != "core").count(), 0);
        assert_eq!(c.genres.iter().filter(|g| g.is_extra_zone).count(), 0);
        assert_eq!(c.work_types.len(), 25, "作品类型应为 25 项");
        assert_eq!(c.work_types.iter().filter(|w| w.is_game).count(), 11, "游戏大类应为 11 项");
        assert_eq!(c.age_categories.len(), 3, "年龄分级应为 3 项");
        assert_eq!(c.core_groups.len(), 5, "公开 5 大组");
        assert!(c.r18_groups.is_empty());
        let order = c.category_order();
        for name in [
            "玩法与机制",
            "题材与世界观",
            "美术与视角",
            "氛围与叙事",
            "模式与特性",
        ] {
            assert!(order.iter().any(|x| x == name), "缺少语义分组 {name}");
        }
    }

    #[test]
    fn resolves_genres() {
        let c = catalog();
        for (raw, expect) in [
            ("011", "011"),
            ("运动/体育", "011"),
            ("010", "010"),
            ("科幻", "010"),
            ("016", "016"),
            ("奇幻", "016"),
            ("431", "431"),
            ("像素", "431"),
            ("509", "509"),
            ("3D作品", "509"),
            ("st_1628", "st_1628"),
            ("类银河战士恶魔城", "st_1628"),
        ] {
            let g = c.resolve(raw).unwrap_or_else(|| panic!("{raw} 应命中词表"));
            assert_eq!(g.id, expect, "{raw} 应解析为 {expect}");
        }
        assert!(c.resolve("这条标签不存在").is_none());
        assert!(c.resolve("  ").is_none());
    }

    #[test]
    fn displays_names_and_filters_unknown() {
        let c = catalog();
        assert_eq!(c.display_name("011"), Some("运动/体育"));
        assert_eq!(c.display_name("999"), None);
        // 未知 / 已迁出扩展插槽的 id 不展示（禁用插件后扩展标签自动隐藏）
        assert_eq!(
            c.display_tag_list(&["011".into(), "010".into(), "999".into()]),
            vec!["运动/体育", "科幻"]
        );
    }

    #[test]
    fn display_tag_items_skips_unknown_and_keeps_id_name_pairs() {
        let c = catalog();
        let got = c.display_tag_items(&["011".into(), "010".into(), "999".into()]);
        assert_eq!(got.len(), 2, "未知 id 应被跳过");
        assert_eq!(got[0].id, "011");
        assert_eq!(got[0].name, "运动/体育");
        assert_eq!(got[1].id, "010");
        assert_eq!(got[1].name, "科幻");
        assert!(c.display_tag_items(&[]).is_empty());
    }

    /// 内置词表存在同名不同 id 的条目：`298` 与 `st_5613` 的展示名同为「推理」；
    /// 按展示名去重保序，只保留先出现者（`298`），其 id 即筛选所用的标准 `genre_id`。
    #[test]
    fn display_tag_items_dedupes_same_name_keeping_first() {
        let c = catalog();
        assert_eq!(c.display_name("298"), Some("推理"));
        assert_eq!(c.display_name("st_5613"), Some("推理"));

        let got = c.display_tag_items(&["st_5613".into(), "298".into()]);
        assert_eq!(got.len(), 1, "同名标签应去重");
        assert_eq!(got[0].id, "st_5613", "保留先出现者及其 id");
        assert_eq!(got[0].name, "推理");

        let got = c.display_tag_items(&["298".into(), "st_5613".into()]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "298");

        // 与 display_tag_list 的去重口径一致（后者复用前者实现）
        assert_eq!(
            c.display_tag_list(&["298".into(), "st_5613".into()]),
            vec!["推理"]
        );
    }

    #[test]
    fn normalizes_tag_lists() {
        let c = catalog();
        let raw = vec![
            "011".to_string(),
            "运动/体育".to_string(),
            "科幻".to_string(),
            "不存在的历史手敲标签".to_string(),
        ];
        assert_eq!(c.normalize_tag_list(&raw), vec!["011", "010"]);
        assert!(c.normalize_tag_list(&[]).is_empty());
        assert_eq!(c.normalize_tag_list_visible(&["011".into()]), vec!["011"]);
    }

    #[test]
    fn work_type_and_age_validation() {
        let c = catalog();
        assert_eq!(c.work_type_name("SLN"), Some("模拟"));
        assert_eq!(c.work_type_name("sln"), Some("模拟"));
        assert_eq!(c.work_type_name("RPG"), Some("角色扮演"));
        assert_eq!(c.work_type_name("NOPE"), None);
        assert!(c.is_work_type_name("角色扮演"));
        assert!(!c.is_work_type_name("ゲーム"));
        assert!(c.age_code_to_name(1) == Some("全年龄"));
        assert!(c.age_code_to_name(2) == Some("R15"));
        assert!(c.age_code_to_name(3) == Some("R18"));
        assert!(c.is_age_category("R18"));
        assert!(!c.is_age_category("成人"));
    }

    // ---- Steam 标签映射引擎 ----

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn tag_mappings_cover_steam_only() {
        let m = tag_mappings();
        assert_eq!(m.steam.len(), 429, "Steam 应覆盖 429 项");
        let c = catalog();
        for (sid, entry) in &m.steam {
            for target in entry.targets.iter().flatten() {
                assert!(c.genre(target).is_some(), "`{sid}` 的 target `{target}` 不在词表内");
            }
        }
    }

    #[test]
    fn merges_platform_tags_rules() {
        // Steam 通用玩法词自映射 → st_ 词条
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("122", "角色扮演")]));
        assert_eq!(got.tags, vec!["st_122"]);
        assert!(got.raw_tags.is_empty());

        // 成人 / 噪声（targets: null）既不进 tags 也不进 raw_tags
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("12095", "")]));
        assert!(got.tags.is_empty());
        assert!(got.raw_tags.is_empty());

        // 未收录 id → 保守兜底进 raw_tags
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("999999", "自定义玩法")]));
        assert!(got.tags.is_empty());
        assert_eq!(got.raw_tags, vec!["自定义玩法"]);

        // 映射到 core 词条（像素图形 → 431）
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("3964", "像素图形")]));
        assert_eq!(got.tags, vec!["431"]);
        assert!(got.raw_tags.is_empty());

        // 重复源标签去重
        let got = merge_platform_tags(
            PlatformSource::Steam,
            &pairs(&[("3964", "像素图形"), ("3964", "像素图形")]),
        );
        assert_eq!(got.tags, vec!["431"]);
    }

    #[test]
    fn steam_age_boundaries() {
        assert_eq!(steam_age_category(&[3], &[]), "R18");
        assert_eq!(steam_age_category(&[4], &[]), "R18");
        assert_eq!(steam_age_category(&[], &[12095]), "R18");
        assert_eq!(steam_age_category(&[], &[9130]), "R18");
        assert_eq!(steam_age_category(&[1], &[]), "R15");
        assert_eq!(steam_age_category(&[2], &[]), "R15");
        assert_eq!(steam_age_category(&[], &[6650]), "R15");
        assert_eq!(steam_age_category(&[], &[]), "全年龄");
        assert_eq!(steam_age_category(&[5], &[]), "全年龄");
        // 返回值必须与词表 3 项一致（规格 L3.3）
        let cat = catalog();
        let names: Vec<&str> = cat.age_categories.iter().map(|a| a.name.as_str()).collect();
        for v in [
            steam_age_category(&[3], &[]),
            steam_age_category(&[1], &[]),
            steam_age_category(&[], &[]),
        ] {
            assert!(names.contains(&v), "{v} 不在年龄分级词表内");
        }
    }

    #[test]
    fn steam_work_type_rules() {
        // ① 核心玩法标签覆写优先于 genres
        assert_eq!(steam_work_type(&[3], &[3799]), "电子小说");
        assert_eq!(steam_work_type(&[], &[1664]), "解谜");
        assert_eq!(steam_work_type(&[], &[17389]), "桌游");
        assert_eq!(steam_work_type(&[], &[1674]), "打字");
        assert_eq!(steam_work_type(&[], &[1774]), "射击");
        assert_eq!(steam_work_type(&[], &[4255]), "射击");
        // ② genres 主类型
        assert_eq!(steam_work_type(&[3], &[]), "角色扮演");
        assert_eq!(steam_work_type(&[25], &[]), "冒险");
        assert_eq!(steam_work_type(&[1], &[]), "动作");
        assert_eq!(steam_work_type(&[28], &[]), "模拟");
        assert_eq!(steam_work_type(&[2], &[]), "模拟");
        assert_eq!(steam_work_type(&[4], &[]), "益智");
        // ③ 兜底
        assert_eq!(steam_work_type(&[9], &[]), "其他游戏");
        let c = catalog();
        for v in [steam_work_type(&[3], &[]), steam_work_type(&[9], &[])] {
            assert!(c.is_work_type_name(v), "{v} 不在 25 项作品类型内");
        }
    }
}
