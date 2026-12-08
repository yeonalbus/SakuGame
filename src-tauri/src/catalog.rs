//! v0.4.0：DLsite 规范有限集词表（年龄分级 3 / 作品类型 25 / 官方标签 408）。
//!
//! 词表以仓库根 `shared/catalog/dlsite_catalog.json` 为唯一事实源：
//! Rust 侧 `include_str!` 编译期内嵌，前端直接静态 `import` 同一份 JSON，
//! 二者不通过网络或 IPC 同步。生成脚本见 `_local/Metadata/gen_catalog_040.py`（不入库）。
//!
//! 本模块只提供「读 + 校验 + 归一化」，不承担任何抓取逻辑。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use serde::Deserialize;

/// 编译期内嵌的规范词表（与前端 import 的是同一份文件）。
const CATALOG_JSON: &str = include_str!("../../shared/catalog/dlsite_catalog.json");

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
    /// 词条 ID：原 DLsite 3 位数字（如 `"326"`）或 v0.4.0 新增 Steam 词条 `st_<tagid>`（如 `"st_1628"`）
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
    /// 展示名（DLsite 原名 / Steam 官方中文名，如「洗脑」）
    pub name: String,
    /// 中文站现行名（部分已被合规化，如「精神支配」）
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
    /// （规格 L1.2：Steam `122` 等会与 DLsite 同名标签误匹配）。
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

    /// `genre_id` 列表 → 展示名列表（未知 id 原样保留；`extra` 女性向词条不展示）。
    pub fn display_tag_list(&self, ids: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(ids.len());
        for id in ids {
            if self.is_hidden_tag(id) {
                continue;
            }
            let name = self.display_name_or_raw(id);
            if !out.iter().any(|x| x == &name) {
                out.push(name);
            }
        }
        out
    }

    /// 作品类型：短码 → 条目（DLsite `work_type` 字段直接用短码，避免多语言字串漂移）。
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

    /// DLsite `product.json` 的 `age_category` 数字码 → 标准名。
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
        Arc::new(Catalog::from_json(CATALOG_JSON).expect("内置 dlsite_catalog.json 解析失败（词表文件损坏）"))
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

/// 编译期内嵌的三方映射表（与 `dlsite_catalog.json` 同目录，均由离线脚本生成）。
const TAG_MAPPINGS_JSON: &str = include_str!("../../shared/catalog/tag_mappings.json");

/// 平台来源（`fanza_dl` / `fanza_mono` / `steam`；DLsite 自身不走映射表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformSource {
    FanzaDl,
    FanzaMono,
    Steam,
}

impl PlatformSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformSource::FanzaDl => "fanza_dl",
            PlatformSource::FanzaMono => "fanza_mono",
            PlatformSource::Steam => "steam",
        }
    }
}

/// 单条映射：`targets: null` = 噪声忽略；`[]` = 无 DLsite 对应项（进 raw_tags）；
/// `["326"]` = 映射为对应 `genre_id`（可一对多）。
#[derive(Debug, Clone, Deserialize)]
pub struct TagMappingEntry {
    pub raw: String,
    pub targets: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TagMappings {
    pub fanza_dl: HashMap<String, TagMappingEntry>,
    pub fanza_mono: HashMap<String, TagMappingEntry>,
    pub steam: HashMap<String, TagMappingEntry>,
}

/// 进程级只读映射表单例。
pub fn tag_mappings() -> &'static TagMappings {
    static MAPPINGS: OnceLock<TagMappings> = OnceLock::new();
    MAPPINGS.get_or_init(|| {
        serde_json::from_str(TAG_MAPPINGS_JSON).expect("内置 tag_mappings.json 解析失败（映射表损坏）")
    })
}

/// 平台标签归并结果：`tags` 为 DLsite `genre_id`，`raw_tags` 为未命中词表的平台原始标签。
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

/// 以字符串键合并（v0.4.0：内置源 `fanza_dl` / `fanza_mono` / `steam`，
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
    let table = tag_mappings();
    match key {
        "fanza_dl" => Some(&table.fanza_dl),
        "fanza_mono" => Some(&table.fanza_mono),
        "steam" => Some(&table.steam),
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

/// DLsite 自身抓取：`genres[].id` 补零至 3 位、校验词表存在性、去重（`raw_tags` 恒为空）。
pub fn merge_dlsite_tags(genre_ids: &[String]) -> Vec<String> {
    let catalog = catalog();
    let mut out: Vec<String> = Vec::new();
    for id in genre_ids {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            continue;
        }
        let padded = if trimmed.len() == 1 {
            format!("00{trimmed}")
        } else if trimmed.len() == 2 {
            format!("0{trimmed}")
        } else {
            trimmed.to_string()
        };
        if catalog.genre(&padded).is_none() {
            continue;
        }
        if !out.iter().any(|x| x == &padded) {
            out.push(padded);
        }
    }
    out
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

/// FANZA 年龄分级：默认 R18；标签含「全年齢向け」→ 全年龄；标签/标题含 `R15`/`E15` → R15。
pub fn fanza_age_category(tag_names: &[&str], title: Option<&str>) -> &'static str {
    let has_token = |s: &str, needles: &[&str]| needles.iter().any(|n| s.contains(n));
    if tag_names.iter().any(|t| has_token(t, &["全年齢向け", "全年齢"])) {
        return "全年龄";
    }
    let mild = tag_names.iter().any(|t| has_token(t, &["R15", "E15"]))
        || title.map(|t| has_token(t, &["R15", "E15"])).unwrap_or(false);
    if mild {
        return "R15";
    }
    "R18"
}

/// FANZA 作品类型：`ゲームジャンル` 属性（短码或长句）→ 25 项标准中文名，兜底「其他游戏」。
pub fn fanza_work_type(genre_raw: &str) -> &'static str {
    let upper = genre_raw.trim().to_uppercase();
    let has = |needle: &str| upper.contains(&needle.to_uppercase());
    // 先长句关键词（通販常见），再短码（DL 属性表）
    if has("アドベンチャー") || has("ADV") {
        return "冒险";
    }
    if has("ロールプレイング") || has("RPG") {
        return "角色扮演";
    }
    if has("シミュレーション") || has("SLG") {
        return "模拟";
    }
    if has("アクション") || has("ACT") {
        return "动作";
    }
    if has("シューティング") || has("STG") {
        return "射击";
    }
    if has("パズル") || has("PZL") {
        return "益智";
    }
    if has("テーブル") || has("TBL") {
        return "桌游";
    }
    if has("ノベル") || has("NVL") {
        return "电子小说";
    }
    if has("クイズ") || has("QIZ") {
        return "解谜";
    }
    if has("タイピング") || has("TYP") {
        return "打字";
    }
    "其他游戏"
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_counts_match_spec() {
        let c = catalog();
        // v0.4.0：原 DLsite 408 项（core 63 / r18 292 / extra 53）+ Steam st_<tagid> 377 项 = 785 项
        assert_eq!(c.genres.len(), 785, "词表应为 408 项 DLsite + 377 项 Steam");
        assert_eq!(c.genres.iter().filter(|g| g.scope == "core").count(), 440);
        assert_eq!(c.genres.iter().filter(|g| g.scope == "r18").count(), 292);
        assert_eq!(c.genres.iter().filter(|g| g.is_extra_zone).count(), 53, "女性向词条应为 53 项");
        assert_eq!(c.work_types.len(), 25, "作品类型应为 25 项");
        assert_eq!(c.work_types.iter().filter(|w| w.is_game).count(), 11, "游戏大类应为 11 项");
        assert_eq!(c.age_categories.len(), 3, "年龄分级应为 3 项");
        // 统一语义分组：公开 5 大组 + R18 6 组 + extra
        let order = c.category_order();
        for name in [
            "玩法与机制",
            "题材与世界观",
            "美术与视角",
            "氛围与叙事",
            "模式与特性",
            "角色",
            "制服/衣着/职业",
            "外貌/身体特征",
            "玩法/H倾向",
            "物品/道具",
            "R-18G/猎奇",
            "extra",
        ] {
            assert!(order.iter().any(|x| x == name), "缺少语义分组 {name}");
        }
    }

    #[test]
    fn resolves_renamed_genres() {
        let c = catalog();
        for (raw, expect) in [
            ("326", "326"),
            ("洗脑", "326"),
            ("精神支配", "326"),
            ("140", "140"),
            ("调教", "140"),
            ("教育", "140"),
            ("134", "134"),
            ("凌辱", "134"),
            ("羞辱", "134"),
            ("120", "120"),
            ("近亲", "120"),
            ("骨科", "120"),
            ("304", "304"),
            ("大叔", "304"),
            ("Cosplay", "086"),
            ("角色扮演", "086"),
        ] {
            let g = c.resolve(raw).unwrap_or_else(|| panic!("{raw} 应命中词表"));
            assert_eq!(g.id, expect, "{raw} 应解析为 {expect}");
        }
        assert!(c.resolve("这条标签不存在").is_none());
        assert!(c.resolve("  ").is_none());
    }

    #[test]
    fn displays_original_names() {
        let c = catalog();
        assert_eq!(c.display_name("326"), Some("洗脑"));
        assert_eq!(c.display_name("140"), Some("调教"));
        assert_eq!(c.display_name("134"), Some("凌辱"));
        assert_eq!(c.display_name("304"), Some("大叔"));
        assert_eq!(c.display_name("999"), None);
        assert_eq!(c.display_name_or_raw("999"), "999");
        assert_eq!(
            c.display_tag_list(&["326".into(), "140".into(), "134".into(), "999".into()]),
            vec!["洗脑", "调教", "凌辱", "999"]
        );
    }

    #[test]
    fn normalizes_tag_lists() {
        let c = catalog();
        let raw = vec![
            "326".to_string(),
            "洗脑".to_string(),
            "精神支配".to_string(),
            "教育".to_string(),
            "不存在的历史手敲标签".to_string(),
        ];
        assert_eq!(c.normalize_tag_list(&raw), vec!["326", "140"]);
        assert!(c.normalize_tag_list(&[]).is_empty());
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

    // ---- v0.4.0 三方映射引擎 ----

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn tag_mappings_cover_all_sources() {
        let m = tag_mappings();
        assert_eq!(m.fanza_dl.len(), 262, "FANZA DL 应覆盖 262 项");
        assert_eq!(m.fanza_mono.len(), 127, "FANZA 通販 应覆盖 127 项");
        assert_eq!(m.steam.len(), 429, "Steam 应覆盖 429 项");
        let c = catalog();
        for table in [&m.fanza_dl, &m.fanza_mono, &m.steam] {
            for (sid, entry) in table {
                for target in entry.targets.iter().flatten() {
                    assert!(c.genre(target).is_some(), "`{sid}` 的 target `{target}` 不在词表内");
                }
            }
        }
    }

    #[test]
    fn merges_platform_tags_rules() {
        // 一对多展开（规格指定的 7041 姉・妹）
        let got = merge_platform_tags(PlatformSource::FanzaDl, &pairs(&[("7041", "姉・妹")]));
        assert_eq!(got.tags, vec!["220", "212"]);
        assert!(got.raw_tags.is_empty());

        // 噪声（targets: null）既不进 tags 也不进 raw_tags
        let got = merge_platform_tags(PlatformSource::FanzaDl, &pairs(&[("7486", "DL版独占配信")]));
        assert!(got.tags.is_empty());
        assert!(got.raw_tags.is_empty());

        // Steam 通用玩法词（v0.4.0 起 targets 为 st_ 自映射）→ 进 tags
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("122", "角色扮演")]));
        assert_eq!(got.tags, vec!["st_122"]);
        assert!(got.raw_tags.is_empty());

        // 未收录 id → 保守兜底进 raw_tags
        let got = merge_platform_tags(PlatformSource::Steam, &pairs(&[("999999", "自定义玩法")]));
        assert!(got.tags.is_empty());
        assert_eq!(got.raw_tags, vec!["自定义玩法"]);

        // 重复源标签去重
        let got = merge_platform_tags(
            PlatformSource::Steam,
            &pairs(&[("3964", "像素图形"), ("3964", "像素图形")]),
        );
        assert_eq!(got.tags, vec!["431"]);
        assert!(got.raw_tags.is_empty());
    }

    #[test]
    fn merges_dlsite_tags_pads_and_filters() {
        let ids = vec![
            "326".to_string(), // 有效
            "32".to_string(),  // 补零为 032（纯爱）→ 有效
            "00".to_string(),  // 补零为 000 → 不在词表，丢弃
            "999".to_string(), // 不在词表，丢弃
            "326".to_string(), // 重复，去重
        ];
        assert_eq!(merge_dlsite_tags(&ids), vec!["326", "032"]);
        assert_eq!(merge_dlsite_tags(&["1".to_string()]), vec!["001"]);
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

    #[test]
    fn fanza_age_and_work_type() {
        assert_eq!(fanza_age_category(&["全年齢向け"], None), "全年龄");
        assert_eq!(fanza_age_category(&[], Some("R15 版")), "R15");
        assert_eq!(fanza_age_category(&[], None), "R18");
        assert_eq!(fanza_age_category(&["巨乳", "中出し"], None), "R18");

        for (raw, expect) in [
            ("ADV", "冒险"),
            ("アドベンチャー", "冒险"),
            ("RPG", "角色扮演"),
            ("ロールプレイング", "角色扮演"),
            ("SLG", "模拟"),
            ("シミュレーション", "模拟"),
            ("ACT", "动作"),
            ("アクション", "动作"),
            ("STG", "射击"),
            ("シューティング", "射击"),
            ("PZL", "益智"),
            ("パズル", "益智"),
            ("TBL", "桌游"),
            ("テーブル", "桌游"),
            ("ノベル", "电子小说"),
            ("クイズ", "解谜"),
            ("タイピング", "打字"),
            ("麻将", "其他游戏"),
        ] {
            assert_eq!(fanza_work_type(raw), expect, "ゲームジャンル `{raw}` 应判为 {expect}");
        }
        let c = catalog();
        for v in [fanza_work_type("ADV"), fanza_work_type("麻将")] {
            assert!(c.is_work_type_name(v), "{v} 不在 25 项作品类型内");
        }
    }

    /// 验收锚点：Steam `4419990`（勇者伊尔米娜英雄传0）→ R18 + 角色扮演，标签归并守住有限集
    #[test]
    fn steam_4419990_profile() {
        let tag_ids = [12095_i64, 9130, 4325]; // 色情内容 / 动漫色情 / 回合制战斗
        assert_eq!(steam_age_category(&[], &tag_ids), "R18");
        assert_eq!(steam_work_type(&[3], &tag_ids), "角色扮演");

        let raw = pairs(&[
            ("12095", "色情内容"),
            ("9130", "动漫色情"),
            ("4325", "回合制战斗"),
            ("3964", "像素图形"),
        ]);
        let merged = merge_platform_tags(PlatformSource::Steam, &raw);
        assert_eq!(merged.tags, vec!["st_4325", "431"], "Steam 玩法词自映射 + 像素图形 → 431");
        assert!(merged.raw_tags.is_empty(), "成人词按 targets:null 口径直接丢弃，不进 raw_tags");
    }
}
