//! v0.4.0：DLsite 规范有限集词表（年龄分级 3 / 作品类型 25 / 官方标签 408）。
//!
//! 词表以仓库根 `shared/catalog/dlsite_catalog.json` 为唯一事实源：
//! Rust 侧 `include_str!` 编译期内嵌，前端直接静态 `import` 同一份 JSON，
//! 二者不通过网络或 IPC 同步。生成脚本见 `_local/Metadata/gen_catalog_040.py`（不入库）。
//!
//! 本模块只提供「读 + 校验 + 归一化」，不承担任何抓取逻辑。

use std::collections::HashMap;
use std::sync::OnceLock;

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
    /// DLsite 官方 `genre_id`，已补零至 3 位（如 `"326"`）
    pub id: String,
    /// 官方 8 大类之一（中文大类名，如 `玩法/H倾向`）
    pub category: String,
    /// 仅 `girls` 区独有的 47 项（UI 折叠分组）
    #[serde(default)]
    pub is_extra_zone: bool,
    /// 展示名（DLsite 原名，如「洗脑」）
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
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    age_categories: Vec<AgeCategory>,
    work_types: Vec<WorkType>,
    genres: Vec<Genre>,
}

/// 已索引的规范词表。
pub struct Catalog {
    pub age_categories: Vec<AgeCategory>,
    pub work_types: Vec<WorkType>,
    pub genres: Vec<Genre>,
    /// 8 大类官方顺序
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
        let mut category_order: Vec<String> = Vec::new();
        let mut by_id = HashMap::with_capacity(file.genres.len());
        let mut by_alias: HashMap<String, usize> = HashMap::with_capacity(file.genres.len() * 4);
        for (idx, genre) in file.genres.iter().enumerate() {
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
        Ok(Catalog {
            age_categories: file.age_categories,
            work_types: file.work_types,
            genres: file.genres,
            category_order,
            by_id,
            by_alias,
        })
    }

    /// 8 大类的官方展示顺序。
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

    /// `genre_id` 列表 → 展示名列表（未知 id 原样保留）。
    pub fn display_tag_list(&self, ids: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(ids.len());
        for id in ids {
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

/// 进程级只读词表单例（首次访问时解析内嵌 JSON，之后零开销）。
pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        Catalog::from_json(CATALOG_JSON).expect("内置 dlsite_catalog.json 解析失败（词表文件损坏）")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_counts_match_spec() {
        let c = catalog();
        assert_eq!(c.genres.len(), 408, "官方标签应为 408 项");
        assert_eq!(c.genres.iter().filter(|g| g.is_extra_zone).count(), 47, "girls/bl 专属应为 47 项");
        assert_eq!(c.work_types.len(), 25, "作品类型应为 25 项");
        assert_eq!(c.work_types.iter().filter(|w| w.is_game).count(), 11, "游戏大类应为 11 项");
        assert_eq!(c.age_categories.len(), 3, "年龄分级应为 3 项");
        assert_eq!(c.category_order().len(), 8, "官方标签应为 8 大类");
        assert_eq!(c.category_order().first().map(|s| s.as_str()), Some("偏好/需求"));
        assert_eq!(c.category_order().last().map(|s| s.as_str()), Some("R-18G/猎奇"));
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
}
