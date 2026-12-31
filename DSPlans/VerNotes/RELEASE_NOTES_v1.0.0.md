# SakuGame v1.0.0

> 自 v0.10.0（2026-12-24）以来共 9 个提交。本版为 `v1.0.0` 正式里程碑版本，主题为**在 `v0.10.0` 全功能收官基础上的稳定性收口与体验打磨**：Steam 元数据并发下载与实时速率展示、缓存池锚点找回与目录丢失死锁解除、编辑档案游玩统计保护、弹窗遮罩防误关、文本编辑框仅纵向缩放与高度记忆。数据结构保持 schema v22 不变，**平滑升级**，升级仅需替换产物或覆盖安装。

## 🛠️ 优化改进

- **Steam 元数据并发下载与实时速率展示**（`src-tauri/src/metadata.rs`、`src-tauri/src/models.rs`、`src/components/MetadataDialog.vue`、`src/types.ts`）：
  - 并发化 Steam 元数据接口与媒体图片下载请求，缩短多图/多条目刮削等待时间。
  - 在元数据下载弹窗新增实时下载速率与已下载体积显示。
- **Markdown 速查弹窗统一与死代码清理**（`src/components/MarkdownSubsetCard.vue`、`src/components/EditArchiveDialog.vue`、`src/views/NotesView.vue`、`src/noteMarkdown.ts`、`src/styles.css`）：
  - 统一「我的随笔」与「便签」的 Markdown 语法速查弹窗，补齐标题语法说明并清理重复的样式与死代码。
- **项目预览图与宣传预览图**（`docs/1.png`、`docs/2.png`、`docs/social-preview.png`）：
  - 新增项目展示图与宣传预览图素材。

## 🐛 Bug 修复

- **缓存池锚点找回与目录丢失死锁解除**（`src-tauri/src/cache.rs`、`src-tauri/src/alter.rs`、`src-tauri/src/transfer.rs`、`src-tauri/src/commands.rs`、`src/writeback.ts`、`src/views/GameDetailView.vue`、`src/views/HomeView.vue`、`src/components/ConfirmDialog.vue`）：
  - 当缓存目录被外部移动、改名或丢失时，支持通过 `.SakuAnchor.json` 锚点自动找回实际路径并修正记录。
  - 解除目录丢失状态下回写与移出缓存操作相互卡死的死锁路径。
- **编辑档案保存不覆盖后台游玩计时**（`src/components/EditArchiveDialog.vue`）：
  - 修复打开「编辑档案」弹窗期间若后台 `play_monitor` 正在累计游玩次数/时长，点击保存时误用打开弹窗时的旧草稿覆盖最新后台统计的问题。
- **弹窗遮罩双端同靶校验防误关**（`src/maskClose.ts`、`src/main.ts` 及全项目弹窗组件）：
  - 抽离全局 `v-mask-close` 指令，要求 `pointerdown` 与 `click` 均落在遮罩自身才触发关闭，彻底解决在弹窗内拖选文本滑出边界松手时误关弹窗的问题。
- **文本编辑框仅纵向缩放与按类型记忆高度**（`src/textareaHeight.ts`、`src/main.ts`、`src/styles.css`、`src/components/EditArchiveDialog.vue`、`src/views/NotesView.vue`）：
  - 为 `.earc-body textarea` 及全局 `textarea` 强制 `resize: vertical` 与 `min-height: 72px`（不设上限），防止横向拖动溢出编辑区域。
  - 新增 `v-textarea-height` 指令，按「详情介绍 / 我的随笔 / 更新日志 / 全局便签」4 个独立桶将用户调整后的高度持久化至 `localStorage`，仅影响后续展开或打开的同类型编辑框，不跳动同屏已展开的其它段落。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 保持 v22 不变，**无需迁移**，既有仓库、档案、元数据、收藏架、随笔、便签、缓存与配置全部保留。
- **升级方式**：关闭旧版本后直接替换绿色版 `SakuGame.exe`，或运行新版 `SakuGame_1.0.0_x64-setup.exe` 原地覆盖即可。

## ⚠️ 已知问题

- **游戏目录内原地存档变更不随进程退出自动触发**：独立外部用户目录（`user_path`）已支持游玩期自动监听与交叉验证；游戏目录内部（`BG`）的存档变更仍仅在移出缓存 / 仅同步存档 / 智能淘汰时检测一次。
- **不做无确认的池满静默淘汰**：缓存池满时弹窗给出智能淘汰建议并由用户确认，不会静默删除缓存。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机环境与路径配置**：主程序默认内置 Steam 数据源；接入外部 Python 插件需本机 Python 3，使用启动器插件需在设置中配置对应工具路径。
- **版本判定与手动版本边界**：扫描期版本目录直属只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本不可直接启动或指定启动项。
- **NSIS 安装路径限制**：`SakuMeta/`、`SakuPlugin/` 与 `SakuLog/` 位于 `SakuGame.exe` 同级目录，安装时请勿选入 `C:\Program Files\` 等受系统权限保护的目录。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。推荐运行 `SakuGame_1.0.0_x64-setup.exe` 安装向导（默认装至 `%LOCALAPPDATA%\SakuGame`），也可直接使用绿色版 `SakuGame.exe`。
- **数据、插件与日志目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔/便签配图位于 `SakuMeta/`；扩展插件位于 `SakuPlugin/`；运行日志位于 `SakuLog/`；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 同步生成 NSIS 安装包并收拢到 `release\`）。
