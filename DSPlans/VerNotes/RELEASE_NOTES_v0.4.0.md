# SakuGame v0.4.0

> 自 v0.3.0（2026-12-07）以来共 23 个提交。本版主题是**统一语义词表与有限集标签、扩展插槽插件引擎（`SakuPlugin/`）、内置 Steam 在线元数据与视频流式预览，以及公开主仓库词表/数据源脱敏收口**。数据结构变化：schema v7 → v8，**平滑迁移**（`game_metadata` 新增 `raw_tags_json` 列并一次性执行存量标签归一化，不清空既有数据），升级仅需替换产物。

## ✨ 新增功能

- **统一语义词表与数据库 v8 归一化迁移**（`shared/catalog/catalog.json`、`shared/catalog/tag_mappings.json`、`src-tauri/src/catalog.rs`、`src-tauri/src/db.rs`）：
  - 内置公开语义词表包含 3 项年龄分级、25 项作品类型（游戏大类置顶）及 440 项 `core` 公开语义标签（含 Steam 通用玩法映射 `st_<tagid>`），并内置跨平台标签映射规则。
  - 数据库升级至 schema v8：`game_metadata` 新增 `raw_tags_json` 列只读保存平台原始标签，并在首次启动时通过 `meta_tags_normalized_v8` 事务将存量 `tags_json` 中的中文标签与别名一次性归一化为标准标签 ID。
- **有限集标签约束与无损分层保存校验**（`src-tauri/src/metadata.rs`、`src/components/EditArchiveDialog.vue`）：
  - 编辑档案弹窗的年龄分级、作品类型与标签全部收敛至词表有限集，关闭自由手敲标签入口。
  - 后端 `apply_manual_patch` 校验可见标签白名单，同时从旧元数据中无损保留库内不可见存量标签（例如未启用扩展插槽的标签 ID），避免编辑基础字段或清空可见标签时丢失历史数据。
- **扩展插槽引擎（`SakuPlugin/`）**（`src-tauri/src/plugins.rs`、`src-tauri/src/catalog.rs`、`src-tauri/src/commands.rs`）：
  - 启动时自动创建并扫描 `SakuPlugin/` 一级子目录与 `plugin.json` 清单，支持声明 `capabilities.catalog`（词表与映射扩展）、`providers`（在线数据源扩展，含 `sub_sources`、`url_patterns`、`id_patterns`）及 `settings_schema`（动态配置表单）。
  - 词表升级为「静态 `core` 词表 + `RwLock` 运行时激活词表」，插件启停即时合并生效（与 `core` ID 撞车时跳过并记录）。
  - 数据源 `search` / `fetch` 通过 Python 3 短进程 JSON CLI 隔离执行（`stdin` 1 行 JSON、`stdout` 末行 JSON、`stderr` 内存日志缓存、25s/40s 超时强杀）。
  - 新增 `scan_plugins`、`list_plugins`、`set_plugin_enabled`、`set_plugin_config`、`plugin_python_status`、`set_plugin_python_path`、`get_active_catalog`、`get_active_providers`、`get_plugin_logs` 等 Tauri 命令。
- **设置页扩展插槽管理与动态数据源联动**（`src/views/SettingsView.vue`、`src/components/MetadataDialog.vue`、`src/components/EditArchiveDialog.vue`）：
  - 设置页新增「扩展插槽」区块，展示 Python 3 环境探测状态与自定义解释器路径输入、打开插件目录、重新扫描、插件卡片启停开关、按 `settings_schema` 动态渲染的配置抽屉与执行日志抽屉。
  - 「获取元数据」弹窗的数据源胶囊改为「内置 Steam + 已启用插件 providers」动态渲染，支持复用插件 `sub_sources` 筛选条与粘贴链接/目录名动态匹配。
  - 「编辑档案」弹窗运行时读取激活词表，插件启停后分组与标签立即可用，插件新增分组带插件徽章标识。
- **内置 Steam 数据源与视频流式预览**（`src-tauri/src/metadata.rs`、`src/views/GameDetailView.vue`、`package.json`）：
  - 主程序内置 Steam 商店数据源，支持关键词与 AppID 检索、目录名零配置自动识别及自签证书开关。
  - 引入 `hls.js` 支持详情页与灯箱 PV 流式播放；`MetadataVideoAsset` 新增 `thumb_url` / `thumb_local` 字段，试看视频缩略图随元数据默认落盘至 `SakuMeta/<仓库>/<game_uuid>/videos/`（不受「下载视频到本地」开关限制）。

## 🛠️ 优化改进

- **编辑档案标签控件收口**：标签选择改造为 36px 单行下拉触发器（前 3 个胶囊 + `+N` 溢出徽章）与悬浮 Popover（别名搜索、可见已选数、清空按钮、语义分组折叠），避免多标签撑高表单；详情页与主页卡片统一渲染语义标签。
- **详情页视频三级封面与多 PV 灯箱**：暂停态优先展示视频专属缩略图，无缩略图时使用 `<video preload="metadata">` 取首帧并由主封面兜底；灯箱底部缩略图条支持循环展示全部 PV。
- **元数据补下与跨源覆盖保护**：元数据对比规则将视频封面纳入检查，落盘合并时保留既有完好本地视频与缩略图；`main_source` 对插件数据源及其子源归并为主 provider ID，避免跨源字段覆盖误判。
- **公开仓库词表与内置数据源脱敏收窄**：主仓库公开版仅保留 `core` 公开词表与内置 Steam 数据源，其余第三方平台数据源与扩展词表均收口至 `SakuPlugin/` 扩展插槽体系，由用户按需自行接入。

## 🐛 Bug 修复

- **Python 探测缓存与弹窗卡顿**：缓存 Python 解释器探测结果，修复打开设置页或编辑档案弹窗时重复探测导致的界面卡顿。
- **详情页未知标签 ID 隐藏**：当某个已保存标签所属的扩展插槽未安装或已停用时，详情页自动隐藏无法解析的未知标签 ID（数据库仍无损保留），并修正标签过滤的类型收窄。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v7 平滑迁移至 v8（新增 `game_metadata.raw_tags_json` 列并执行一次性 `meta_tags_normalized_v8` 标签归一化），**不清空既有数据**，可幂等执行；建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **原内置外部数据源迁移**：v0.4.0 公开版主程序默认仅内置 Steam 数据源；如需其他第三方数据源或扩展词表，请将其以插件形式放入程序同级的 `SakuPlugin/` 目录并在「设置 → 扩展插槽」中启用。
- **升级方式**：关闭旧版本后直接替换可执行文件（`SakuGame.exe`）或重新运行安装包覆盖安装即可。

## ⚠️ 已知问题

- **不做缓存池满的自动淘汰**：池满时直接拒绝搬运，需手动移出缓存。
- **不做游戏进程跟踪**：不监控游戏退出时机，存档变更仅在点击「移出缓存」时检测一次。
- **无池内游戏列表与上次游玩时间**：缓存池内有哪些游戏需进详情页查看。
- **主页暂无搜索与筛选**：卡片墙暂未提供搜索框、标签筛选或排序切换。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占搬运、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机 Python 3**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时，需本机已安装可用的 Python 3（或手动指定解释器路径）。
- **版本判定与手动版本边界**：扫描期版本目录直属仍只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在搬运解压前禁用启动项指定。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。绿色版双击 `SakuGame.exe` 即可运行，或通过 `msi` / `nsis` 安装包安装。
- **数据与插件目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据缓存位于 `SakuMeta/`；扩展插件位于程序同级 `SakuPlugin/`（首次启动自动创建）。
- **扩展插件使用**：将符合 `plugin.json` 规范的插件目录放入 `SakuPlugin/`，在「设置 → 扩展插槽」点击「重新扫描」并启用即可；可在同页配置 Python 解释器路径、查看插件配置与最近执行日志。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 可额外生成安装包）。
