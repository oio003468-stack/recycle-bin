# LINGSHI Recycle Bin (LINGSHI 回收站)

**English** | [简体中文](#简体中文)

AI tools have left piles of discarded files behind, and the built-in Recycle Bin became slow to read and slow to empty. Following the community's Rust-rewrite approach, this project rebuilds it from scratch in Rust, with thorough optimization and multi-language switching.

A Windows Recycle Bin desktop manager built with **Rust + egui 0.38 (eframe / Glow OpenGL)**. It reads and writes the real Windows Recycle Bin (`$I` / `$R` records in `$Recycle.Bin` on every drive) directly and can replace the built-in Recycle Bin window. Single portable executable (~7.3 MB), no installation.

## Features

- **Item list**: name, original location, delete time and size; folders show recursive size and item count; click a column header to sort.
- **Search**: instant filtering by name or original location (case-insensitive); `Ctrl + F` focuses the search box; a dedicated empty state for no matches.
- **Multi-select**: checkboxes, row click, `Ctrl` / `Shift` multi-select, select-all in the header.
- **Restore**: toolbar "Restore (n)", double-click a row, or the context menu; on a name conflict a prompt appears and the unfailed items stay selected.
- **Delete permanently**: toolbar button or context menu → confirmation dialog with count and total size; items are deleted in parallel, and one locked item does not drag down the batch.
- **Empty Recycle Bin**: one confirmation; a fast two-phase direct-delete engine removes the data (Win32 `DeleteFileW` / `RemoveDirectoryW`, up to 16 threads, 256-item chunks, iterative DFS for folder trees, reparse points unlinked without following them) while the `$I` records are cleaned up in the background.
- **Open original location** from the context menu (disabled when the folder no longer exists).
- **Single instance**: launching the Recycle Bin entry again brings the existing window to the front instead of opening a second one.
- **11 languages**: 简体中文 (default), 繁體中文, English, 日本語, 한국어, Español, Français, Deutsch, Русский, Português, Italiano — switch from the language pill in the top bar; all UI text and the window title change instantly, and the choice is saved to `%LOCALAPPDATA%\LINGSHI\settings.txt`.
- **Background operations**: work runs on background threads with status-bar progress and toast feedback.

## Performance (measured on a real Recycle Bin with 652,370 items)

| Scenario | Result |
|---|---|
| Launch → full 652,370-item list | **~0.35–0.39 s** (warm index cache, `LSHIDX04`) |
| Forced refresh (full directory enumeration) | **~1.04 s** |
| Search across 652,370 items | instant |
| Empty Recycle Bin (synthetic 5,700 items / 8,300 files & folders) | foreground delete 2.47 s (12 threads, 0 failures); background `$I` cleanup 1.86 s; UI usable again after 2.6 s |
| Empty Recycle Bin (650k items, extrapolated) | old flow ~7–10 min → about 3.5–4.5 min, `$I` cleanup continues in the background |

How it works: direct enumeration of `$Recycle.Bin\<SID>` (`FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH`), directory-signature based fast startup, a persistent index cache (`%LOCALAPPDATA%\LINGSHI\recycle-index.bin`, ~92 MB, safe to delete), parallel `$I` parsing with incremental display, and a direct Win32 delete engine. For the full engineering log see [docs/开发记录.md](docs/开发记录.md) (Chinese).

## Screenshots

| 简体中文（默认） | English |
|---|---|
| ![简体中文界面](docs/screenshots/28-lang-zh.png) | ![English UI](docs/screenshots/30-lang-en.png) |

**Language switcher — 11 languages:**

<img src="docs/screenshots/38-language-menu.png" width="230" alt="Language switcher menu: 简体中文, 繁體中文, English, 日本語, 한국어, Español, Français, Deutsch, Русский, Português, Italiano" />
More in [`docs/screenshots`](docs/screenshots): list, search, context menu, restore, conflict prompt, delete confirmation, empty progress, and all 11 languages.

## Demo video

https://github.com/user-attachments/assets/07530d45-ebd5-4e16-b486-2d26df28bb6f

The same clip is also stored in the repository: [docs/demo/lingshi-demo.mp4](docs/demo/lingshi-demo.mp4) (MP4 · 1600×1000 · 30 fps · H.264 · ~1.7 MB, compressed from the 23 MB original for in-browser playback).

## Quick start

1. Download `LINGSHI.exe` (or build it yourself) and double-click it. Single portable file, no installation.
2. Normal permissions are enough for listing, restoring, deleting and emptying. If you get "Access denied", run it as administrator.
3. Optional — make the desktop Recycle Bin icon open LINGSHI (writes HKCU only, easy to undo):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\replace-recycle-bin.ps1   # apply
powershell -ExecutionPolicy Bypass -File scripts\restore-recycle-bin.ps1   # undo: restore the Windows Recycle Bin
```

> "Delete permanently" and "Empty Recycle Bin" delete real files and cannot be undone.

Notes:

- The index cache lives at `%LOCALAPPDATA%\LINGSHI\recycle-index.bin` (rebuilds automatically if deleted).
- Debug environment variables: `LINGSHI_TRACE=1` (timing logs), `LINGSHI_WORKERS=<n>` (parse workers), `LINGSHI_DEL_WORKERS=<n>` (delete workers), `LINGSHI_BIN_DIRS` (redirect to synthetic Recycle Bin folders for isolated tests).

## Build

Requirements: Rust stable (MSVC toolchain) + Visual Studio Build Tools (Windows SDK).

```powershell
cargo build --release
Copy-Item target\release\LINGSHI.exe .\LINGSHI.exe -Force
```

Dependencies: `eframe 0.38.1` (Glow backend), `trash2 5.8.0`, `chrono 0.4`. Release profile: `opt-level = 3`, `lto = "thin"`, `codegen-units = 4`, `strip = true`, `panic = "abort"`; windowless GUI binary (`windows_subsystem = "windows"`).

## Tests

```powershell
cargo test --lib                # i18n checks + fastdel unit tests
cargo test --test backend_flow  # end-to-end backend test — WARNING: empties the real Recycle Bin of the current user
```

## Repository layout

```
LINGSHI.exe                 Release executable (single file, portable)
Cargo.toml / Cargo.lock
src/
  main.rs                   Entry: single-instance mutex + prewarm + Glow window (1120×720) + icon
  app.rs                    UI and state machine: list, search, multi-select, menus, dialogs, toasts
  backend.rs                Recycle Bin backend: fast start, prewarm, refresh, restore, purge, empty
  fastdel.rs                Fast delete engine (Win32 DeleteFileW / RemoveDirectoryW, parallel chunks)
  scan.rs                   Fast scanning: FindFirstFileExW enumeration, $I parsing, folder sizes
  index.rs                  Persistent index cache (LSHIDX04, backwards compatible)
  i18n.rs                   11 languages × 79 keys (compile-time checked static tables)
  theme.rs / widgets.rs     Colors, fonts, custom-drawn widgets
tests/backend_flow.rs       End-to-end integration test
scripts/                    Apply / undo the Recycle Bin entry replacement (HKCU)
docs/screenshots/           Real screenshots (01–38)
docs/开发记录.md             Full engineering log (Chinese)
docs/demo/lingshi-demo.mp4  Demo video (web-friendly H.264, ~1.7 MB)
```

## License

[MIT](LICENSE)

---

## 简体中文

由于 AI 生产的废弃资料有点多，原版回收站读取文件过慢，清空速度也降低了，根据大佬们 Rust 重构的思路也进行了 Rust 重构并进行了全面优化，适配多种语言切换。

用 **Rust + egui 0.38（eframe / Glow OpenGL）** 从零重构的 Windows 回收站桌面管理器：直接读写系统回收站（各驱动器 `$Recycle.Bin` 里的 `$I` / `$R` 记录），可以替代系统自带的「回收站」窗口。单文件绿色版（约 7.3 MB），免安装。

### 功能特性

- **列表**：名称 / 原位置 / 删除时间 / 大小；文件夹显示递归大小与内部条目数；点击表头可排序。
- **搜索**：按名称或原位置即时过滤（不区分大小写）；`Ctrl + F` 聚焦搜索框；无匹配时有专门空状态。
- **多选**：复选框、整行单击、`Ctrl` 加选、`Shift` 连选、表头全选（半选态）。
- **还原**：工具栏「还原 (n)」、双击行、右键菜单均可；同名冲突时弹出提示并保留未还原项的勾选。
- **彻底删除**：工具栏或右键「彻底删除…」→ 确认框（数量 + 大小）；逐项直接删除 + 并行，单项被占用不会拖垮整批。
- **清空回收站**：确认后由极速删除引擎两阶段处理——Win32 `DeleteFileW` / `RemoveDirectoryW` 直删（最多 16 线程、256 项分块、目录树迭代 DFS、重解析点只删链接），`$I` 记录在后台线程清理。
- **打开原位置**：右键菜单，原目录不存在时自动置灰。
- **单实例**：再次从回收站入口启动，只把已有窗口带到前台，不会开第二个窗口。
- **11 种语言**：简体中文（默认）、繁體中文、English、日本語、한국어、Español、Français、Deutsch、Русский、Português、Italiano；顶栏语言胶囊实时切换，窗口标题同步切换，选择保存在 `%LOCALAPPDATA%\LINGSHI\settings.txt`。
- **后台执行**：耗时操作在后台线程执行，底栏进度 + Toast 提示结果。

### 性能（本机真实回收站 652,370 条实测）

| 场景 | 结果 |
|---|---|
| 打开 → 完整 652,370 条列表 | **约 0.35–0.39 秒**（热索引缓存 `LSHIDX04`） |
| 点「刷新」强制完整枚举 | **约 1.04 秒** |
| 65 万项中搜索 | 即时 |
| 清空回收站（合成 5,700 项 / 8,300 个文件与目录） | 前台删除 2.47 秒（12 线程，0 失败）；后台 `$I` 记录清理 1.86 秒；界面 2.6 秒后恢复可操作 |
| 清空回收站（65 万项外推） | 旧流程约 7–10 分钟 → 约 3.5–4.5 分钟（`$I` 记录后台继续清） |

实现要点：直接枚举 `$Recycle.Bin\<SID>`（`FindFirstFileExW` + `FIND_FIRST_EX_LARGE_FETCH`）、基于目录签名的快速启动、持久化索引缓存（`%LOCALAPPDATA%\LINGSHI\recycle-index.bin`，约 92 MB，可随时删除）、新条目后台并行解析并增量展示、清空 / 彻底删除走直删引擎。完整开发记录见 [docs/开发记录.md](docs/开发记录.md)。

### 界面截图

| 简体中文（默认） | English |
|---|---|
| ![简体中文界面](docs/screenshots/28-lang-zh.png) | ![English UI](docs/screenshots/30-lang-en.png) |

**语言切换菜单 —— 11 种语言：**

<img src="docs/screenshots/38-language-menu.png" width="230" alt="语言切换菜单：简体中文、繁體中文、English、日本語、한국어、Español、Français、Deutsch、Русский、Português、Italiano" />
更多截图在 [`docs/screenshots`](docs/screenshots)：列表、搜索、右键菜单、还原、冲突提示、彻底删除确认、清空进度以及 11 种语言界面。

### 演示视频

https://github.com/user-attachments/assets/07530d45-ebd5-4e16-b486-2d26df28bb6f

同一段视频也保存在仓库里：[docs/demo/lingshi-demo.mp4](docs/demo/lingshi-demo.mp4)（MP4 · 1600×1000 · 30fps · H.264 · 约 1.7 MB，由 23 MB 原片压缩而来，便于网页直接播放）。

### 快速开始

1. 下载 `LINGSHI.exe`（或自行构建），双击运行即可。单文件绿色版，无需安装。
2. 列清单、还原、彻底删除、清空用普通权限即可；若遇到「访问被拒绝」，请右键「以管理员身份运行」。
3. 可选 —— 让桌面「回收站」图标直接打开 LINGSHI（只写 HKCU，可一键撤销）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\replace-recycle-bin.ps1   # 应用替换
powershell -ExecutionPolicy Bypass -File scripts\restore-recycle-bin.ps1   # 撤销，恢复系统回收站
```

> 「彻底删除」与「清空回收站」删除的是真实文件，不可恢复。

说明：

- 索引缓存位于 `%LOCALAPPDATA%\LINGSHI\recycle-index.bin`，删除后会自动重建。
- 调试用环境变量：`LINGSHI_TRACE=1`（各段耗时日志）、`LINGSHI_WORKERS=<n>`（解析线程数）、`LINGSHI_DEL_WORKERS=<n>`（删除线程数）、`LINGSHI_BIN_DIRS`（把回收站目录重定向到合成目录做隔离测试）。

### 构建

需要 Rust stable（MSVC 工具链）+ Visual Studio Build Tools（Windows SDK）。

```powershell
cargo build --release
Copy-Item target\release\LINGSHI.exe .\LINGSHI.exe -Force
```

依赖：`eframe 0.38.1`（Glow 后端）、`trash2 5.8.0`、`chrono 0.4`。release 配置：`opt-level = 3`、`lto = "thin"`、`codegen-units = 4`、`strip = true`、`panic = "abort"`；无控制台窗口（`windows_subsystem = "windows"`）。

### 测试

```powershell
cargo test --lib                # 多语言检查 + fastdel 单元测试
cargo test --test backend_flow  # 后端全流程集成测试 —— 注意：会清空当前用户的真实回收站
```

### 目录结构

```
LINGSHI.exe                 release 可执行文件（单文件）
Cargo.toml / Cargo.lock
src/
  main.rs                   入口：单实例互斥量 + 预热 + Glow 窗口（1120×720）+ 图标
  app.rs                    界面与状态机：列表、搜索、多选、菜单、对话框、Toast
  backend.rs                回收站后端：快速启动、预热、刷新、还原、彻底删除、清空
  fastdel.rs                极速删除引擎（Win32 DeleteFileW / RemoveDirectoryW，分块并行）
  scan.rs                   快速扫描：FindFirstFileExW 枚举、$I 解析、目录大小统计
  index.rs                  持久化索引缓存（LSHIDX04，向下兼容旧版）
  i18n.rs                   11 种语言 × 79 个文案键（编译期静态表）
  theme.rs / widgets.rs     配色、字体与自绘控件
tests/backend_flow.rs       后端全流程集成测试
scripts/                    应用 / 撤销「回收站」入口替换（HKCU）
docs/screenshots/           实机截图（01–38）
docs/开发记录.md             完整开发记录
docs/demo/lingshi-demo.mp4  演示视频（网页可播放 H.264，约 1.7 MB）
```

### 许可证

[MIT](LICENSE)