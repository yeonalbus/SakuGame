# SakuGame v0.6.0

> 自 v0.5.0（2026-12-11）以来共 20 个提交。本版主题是**「我的随笔」独立分段编辑与 Markdown 渲染、版本语言多选与自定义词表、启动项配置小弹窗与详情页区域 3 重排、主页六维筛选与卡片快捷下载元数据，以及详情页元数据点击直达与下钻滚动记忆**。数据结构变化：schema v12 → v13，**平滑迁移**（`game_versions` 新增 `languages_json` 列、`games` 新增 `user_notes_json` 列、`settings` 初始化 `custom_languages` 与随笔 Markdown 默认渲染开关；启动时自动补齐，不清空既有数据），升级仅需替换产物。

## ✨ 新增功能

- **「我的随笔」独立分段编辑与 Markdown 渲染**（`src-tauri/src/db.rs`、`src-tauri/src/commands.rs`、`src/noteMarkdown.ts`、`src/components/MarkdownSubsetCard.vue`、`src/components/EditArchiveDialog.vue`、`src/views/GameDetailView.vue`、`src/views/SettingsView.vue`）：
  - 数据库升级至 schema v13，`games` 表新增 `user_notes_json`；新增 `update_game_user_notes` 与 `import_user_note_image` 命令，随笔配图独立落盘至 `SakuMeta/<repo_id>/user_notes/<game_uuid>/images/`，与在线元数据 `game_metadata` 完全隔离；删除档案或失效档案时同步清理对应随笔配图目录，元数据媒体清理不会误删随笔配图。
  - 「编辑档案」弹窗将「详情与日志」更名为「档案正文」，新增「我的随笔（N 段）」子页签，与详情介绍共用分段手风琴模板及独立脏标记 `notesDirty`；未下载元数据的档案同样可编写与保存随笔。
  - 详情页内容 Tab 新增「我的随笔」，自动过滤空段落并在清空后由加载与监听双路回退至「详情介绍」；配图复用全屏灯箱预览。
  - 新增 `noteMarkdown.ts` 子集解析器（先转义后解析，防 XSS），支持设置页「随笔默认开启 Markdown 渲染」开关、编辑态段落三态切换与 `MarkdownSubsetCard.vue` 点击速查弹层。
- **版本语言多选与自定义语言词表**（`src-tauri/src/db.rs`、`src-tauri/src/commands.rs`、`src/components/LanguageMultiSelect.vue`、`src/components/EditArchiveDialog.vue`）：
  - `game_versions` 新增 `languages_json` 列，扩展 `update_version` 与 `create_manual_version` 可选 `languages` 参数（`None`/`null` 保持原值）。
  - 新增 `get_custom_languages`、`add_custom_language`、`count_versions_using_language`、`delete_custom_language` 命令，删除自定义语言时先统计引用版本数并确认，再于事务内级联清除所有版本上的该语言。
  - 新建 `LanguageMultiSelect.vue`（触发框固定单行等高、溢出收拢为 `+N`、默认 6 项不可删 + 自定义项微标与删除 + 底部新增输入拦截），并重排「编辑档案」版本管理表单布局。
- **启动项配置小弹窗与详情页区域 3 重排**（`src/components/LaunchConfigDialog.vue`、`src/views/GameDetailView.vue`）：
  - 新建 `LaunchConfigDialog.vue`，采用统一候选键（`db:<id>` / `staged:<seq>`），切换选中、深层扫描与手动指定均仅本地暂存，取消/关闭直接丢弃；保存时再一次提交并落库（不自动启动游戏）。已缓存但未配置启动项时从详情页直接唤起本弹窗。
  - 详情页标题行调整为「编号胶囊 → 布局胶囊 → 单行截断标题（`:title` 悬浮全名）」；区域 3 重排为双行结构，新增无外框轻量第 2 行展示语言胶囊（溢出 `+N`）与启动项路径/失效/未配置三态。
- **主页六维筛选与卡片快捷下载元数据**（`src-tauri/src/commands.rs`、`src-tauri/src/models.rs`、`src/homeFilterState.ts`、`src/components/HomeFilterPanel.vue`、`src/components/GameCard.vue`、`src/views/HomeView.vue`）：
  - 后端 `GameRow` 扩展 `meta_fetch_status` 与版本语言聚合字段，前端主页筛选面板扩展为六维，新增「元数据状态」与「版本语言」筛选。
  - 主页卡片新增快捷下载元数据入口，完成后轻量刷新对应档案列表状态。
- **版本选择即时持久化、元数据点击直达与下钻滚动记忆**（`src-tauri/src/catalog.rs`、`src/scrollMemory.ts`、`src/App.vue`、`src/views/GameDetailView.vue`、`src/views/HomeView.vue`、`src/views/CollectionWallView.vue`、`src/views/TransferView.vue`）：
  - 详情页切换版本以覆盖式串行队列即时写 `selected_version_id`，避免启动前整页重载。
  - 后端补齐 `meta_series_name` 与 `meta_tag_items`；详情页标签、标准作品类型、社团与系列名支持点击直达主页筛选或搜索（非标值与未知占位不可点）。
  - 新增 `scrollMemory.ts` 容器注册表与单槽下钻返回记忆：主页、书架墙与搬运页下钻详情页返回后自动恢复滚动位置并保持来源侧栏高亮，列表内变更条件或切换 Tab 时自动置顶。

## 🛠️ 优化改进

- **随笔格式子集展示与置顶判定统一**（`src/components/MarkdownSubsetCard.vue`、`src/views/SettingsView.vue`、`src/collectionPin.ts`、`src/components/Sidebar.vue`、`src/App.vue`）：优化设置页与随笔编辑态的 Markdown 格式子集展示与点击速查弹层；新增 `collectionPin.ts` 统一侧栏与书架墙的置顶收藏夹判定逻辑。

## 🐛 Bug 修复

- **Windows 长路径媒体误删修复**（`src-tauri/src/metadata.rs`）：归一化清理白名单路径，修复 Windows `\\?\` 长路径前缀导致元数据媒体清理时误删本地文件的问题。
- **启动项失效处理与重新指定修复**（`src/views/GameDetailView.vue`、`src/components/LaunchConfigDialog.vue`）：`hasLaunchItem` 改为要求选中项未失效，失效时主按钮回落为「配置启动项」；深层扫描不再过滤失效项，手动指定命中失效项时改为暂存同路径并在保存时通过 `addManualExecutable` 复位 `invalid` 完成复活。
- **筛选面板草稿同步修复**（`src/components/HomeFilterPanel.vue`、`src/homeFilterState.ts`）：修复面板展开时 `draft` 未与已生效筛选条件同步导致点击确认误覆盖的问题。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v12 平滑迁移至 v13（`game_versions` 补 `languages_json`、`games` 补 `user_notes_json`、`settings` 初始化 `custom_languages` 与 Markdown 默认渲染开关），**不清空既有数据**，可幂等执行；建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **升级方式**：关闭旧版本后直接替换可执行文件（`SakuGame.exe`）或重新运行安装包覆盖安装即可。

## ⚠️ 已知问题

- **不做缓存池满的自动淘汰**：池满时直接拒绝搬运，需手动移出缓存。
- **存档变更不随进程退出自动触发**：存档变更仍仅在点击「移出缓存」时检测一次；暂未单独记录「上次游玩时间」。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占搬运、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机 Python 3**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时，需本机已安装可用的 Python 3（或手动指定解释器路径）。
- **版本判定与手动版本边界**：扫描期版本目录直属仍只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在搬运解压前禁用启动项指定。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。绿色版双击 `SakuGame.exe` 即可运行，或通过 `msi` / `nsis` 安装包安装。
- **数据与插件目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔配图缓存位于 `SakuMeta/`；扩展插件位于程序同级 `SakuPlugin/`（首次启动自动创建）；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 可额外生成安装包）。
