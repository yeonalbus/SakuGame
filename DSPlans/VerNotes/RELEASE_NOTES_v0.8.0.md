# SakuGame v0.8.0

> 自 v0.7.0（2026-12-13）以来共 8 个提交。本版主题是**本机 SSD 仓库 → HDD 仓库整游戏入库全链路（串行写入与 Blake3 全量校验、预检与重名/紧凑型处理、入库后删源或保留单版本移入缓存池、与启动双向互斥）**，以及侧栏入口清理与 v0.8.0 UI 文案精简。数据结构变化：schema v15 → v16，**平滑迁移**（`transfer_tasks` 表重建，完整保留历史任务行与外键约束），升级仅需替换产物。

## ✨ 新增功能

- **SSD → HDD 整游戏入库全链路**（`src-tauri/src/db.rs`、`src-tauri/src/hdd_writer.rs`、`src-tauri/src/transfer.rs`、`src-tauri/src/commands.rs`、`src-tauri/src/alter.rs`、`src-tauri/src/metadata.rs`、`src-tauri/src/models.rs`、`src/components/ArchiveToHddDialog.vue`、`src/views/GameDetailView.vue`、`src/views/TransferView.vue`）：
  - 数据库升级至 schema v16，`transfer_tasks` 放宽 `version_id` 可空并支持 `direction = 'archive'`，新增 `target_repository_id`、`cleanup_mode`（`delete` / `move_to_cache`）、`keep_version_id` 与 `warning_message` 四列。
  - 新增 `hdd_writer.rs` 串行写入与校验引擎：同一目标 HDD 仓库按串行方式写入 `.staging` 临时目录，完成后执行全量 Blake3 回读校验；校验失败记录 `failed_files` 支持按文件重试。
  - 新增 `preflight_archive_game` 与 `start_archive_game` / `retry_archive_failed_files` 命令：预检校验源/目标仓库类型与连通性、目标可用空间（计入 `pending_write_bytes` 在途写入）、运行中游戏与在途任务互斥、目标重名冲突与紧凑型档案结构；提交期自动将紧凑型档案升格为标准型、原子落位，并切换数据库归属与 `SakuMeta` 目录。
  - 入库完成后支持两种源目录处理方式：「删除 SSD 源目录」（转为 HDD 未缓存）或「移入缓存池继续游玩」（选择保留单版本移入缓存池并清理其余版本，转为 HDD 已缓存）；跨分区迁入缓存池自动退化为拷贝后删源。
  - 详情页为本机 SSD 档案新增「移入 HDD 仓库」入口及 `ArchiveToHddDialog.vue` 配置弹窗；搬运页新增 `archive` 任务卡片与四步进度条（`①写入` / `②校验` / `③落位` / `④清理` 或 `④入池`），支持 `writing` 阶段暂停/恢复、`writing`/`verifying` 阶段取消及校验失败后的单文件重试/放弃清理。

## 🛠️ 优化改进

- **侧栏与 v0.8.0 UI 文案精简**（`src/components/Sidebar.vue`、`src/App.vue`、`src/types.ts`、`src/components/ArchiveToHddDialog.vue`、`src/views/TransferView.vue`、`src/views/GameDetailView.vue`、`src/styles.css`）：
  - 移除侧边栏未使用的「入库（ingest）」占位入口及相关视图类型与分支。
  - 精简入库弹窗、搬运页入库阶段与详情页入口的提示文案及步骤标签，去掉冗余流程说明，对齐原有搬运/回写卡片的简洁风格。

## 🐛 Bug 修复

- **失效同名档案空壳清理**（`src-tauri/src/commands.rs`、`src-tauri/src/transfer.rs`）：预检阶段忽略目标 HDD 仓库中可清理的失效同名空壳档案，提交阶段自动清理空壳后再落位，避免误判冲突。
- **入库与启动游戏双向互斥**（`src-tauri/src/commands.rs`、`src/views/GameDetailView.vue`、`src/components/ArchiveToHddDialog.vue`）：存在活跃 `archive` 任务时禁止启动对应游戏（按钮禁用并显示「入库中…」），游戏运行中同步禁用「移入 HDD 仓库」入口及入库确认按钮，并在后端 `launch_game` / `start_archive_game` 兜底拦截。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v15 平滑迁移至 v16（`transfer_tasks` 重建保留历史任务行与 `writeback_packages` 外键一致性），**不清空既有数据**，可幂等执行；建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **升级方式**：关闭旧版本后直接替换可执行文件（`SakuGame.exe`）或重新运行安装包覆盖安装即可。

## ⚠️ 已知问题

- **不做缓存池满的自动淘汰**：池满时直接拒绝搬运或入池，需手动移出缓存。
- **存档变更不随进程退出自动触发**：存档变更仍仅在点击「移出缓存」时检测一次；暂未单独记录「上次游玩时间」。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占搬运、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机环境与路径配置**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时需本机已安装可用的 Python 3（或手动指定解释器路径），使用启动器插件时需在插件设置中填写对应外部工具路径。
- **版本判定与手动版本边界**：扫描期版本目录直属只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在 HDD 搬运解压前及 SSD 仓库状态下均不可直接启动或指定启动项。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。绿色版双击 `SakuGame.exe` 即可运行，或通过 `msi` / `nsis` 安装包安装。
- **数据与插件目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔配图缓存位于 `SakuMeta/`；扩展插件位于程序同级 `SakuPlugin/`（首次启动自动创建）；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 可额外生成安装包）。
