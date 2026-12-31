# 回收站

由于AI生产的废弃资料有点多，原版回收站读取文件过慢，清空速度也降低了，根据大佬们Rust 重构的思路也进行了Rust 重构并进行了全面优化，适配多种语言切换，全AI制作生成。

用 **Rust + egui 0.38（eframe / Glow OpenGL）** 从零重构的 Windows 回收站桌面管理器：直接读写系统回收站（各驱动器 `$Recycle.Bin` 里的 `$I` / `$R` 记录），可以替代系统自带的「回收站」窗口。单文件绿色版（约 7.3 MB），免安装。

## 功能特性

- **列表**：名称 / 原位置 / 删除时间 / 大小；文件夹显示递归大小与内部条目数；点击表头可排序。
- **搜索**：按名称或原位置即时过滤（不区分大小写）；`Ctrl + F` 聚焦搜索框；无匹配时有专门空状态。
- **多选**：复选框、整行单击、`Ctrl` 加选、`Shift` 连选、表头全选（半选态）。
- **还原**：工具栏「还原 (n)」、双击行、右键菜单均可；同名冲突时弹出提示并保留未还原项的勾选。
- **彻底删除**：工具栏或右键「彻底删除…」→ 确认框（数量 + 大小）；多项并行直删，单项被占用不会拖垮整批。
- **清空回收站**：确认后由极速删除引擎两阶段处理——Win32 `DeleteFileW` / `RemoveDirectoryW` 直删（最多 16 线程、256 项分块、目录树迭代 DFS、重解析点只删链接），`$I` 记录在后台线程清理。
- **启动自检**：每次启动在后台自动收尾上次被中断的清空——只清理没有对应 `$R` 的孤儿 `$I` 索引（仍可还原的条目一律不动），避免 Windows 弹出「回收站已损坏」。
- **打开原位置**：右键菜单，原目录不存在时自动置灰。
- **单实例**：再次从回收站入口启动，只把已有窗口带到前台，不会开第二个窗口。
- **11 种语言**：简体中文（默认）、繁體中文、English、日本語、한국어、Español、Français、Deutsch、Русский、Português、Italiano；顶栏语言胶囊实时切换，窗口标题同步切换，选择保存在 `%LOCALAPPDATA%\RecycleBin\settings.txt`。
- **后台执行**：耗时操作在后台线程执行，底栏进度 + Toast 提示结果。

## 性能（本机真实回收站 652,370 条实测）

| 场景 | 结果 |
|---|---|
| 打开 → 完整 652,370 条列表 | **约 0.35–0.39 秒**（热索引缓存 `LSHIDX04`） |
| 点「刷新」强制完整枚举 | **约 1.04 秒** |
| 65 万项中搜索 | 即时 |
| 清空回收站（合成 5,700 项 / 8,300 个文件与目录） | 前台删除 2.47 秒（12 线程，0 失败）；后台 `$I` 记录清理 1.86 秒；界面 2.6 秒后恢复可操作 |
| 清空回收站（65 万项外推） | 旧流程约 7–10 分钟 → 约 3.5–4.5 分钟（`$I` 记录后台继续清） |

实现要点：直接枚举 `$Recycle.Bin\<SID>`（`FindFirstFileExW` + `FIND_FIRST_EX_LARGE_FETCH`）、基于目录签名的快速启动、持久化索引缓存（`%LOCALAPPDATA%\RecycleBin\recycle-index.bin`，约 92 MB，可随时删除）、新条目后台并行解析并增量展示、清空 / 彻底删除走直删引擎。完整开发记录见 [docs/开发记录.md](docs/开发记录.md)。

## 界面截图

| 简体中文（默认） | English |
|---|---|
| ![简体中文界面](docs/screenshots/28-lang-zh.png) | ![English UI](docs/screenshots/30-lang-en.png) |
| **语言切换菜单（11 种语言）** | **清空完成** |
| <img src="docs/screenshots/38-language-menu.png" width="260" alt="语言切换菜单" /> | ![清空完成](docs/screenshots/37-empty-done.png) |

更多截图在 [`docs/screenshots`](docs/screenshots)：列表、搜索、右键菜单、还原、冲突提示、彻底删除确认、清空进度等。

## 演示视频

https://github.com/user-attachments/assets/07530d45-ebd5-4e16-b486-2d26df28bb6f

仓库内另存了一份网页可播放的压缩版：[docs/demo/demo.mp4](docs/demo/demo.mp4)（1600×1000 · 30 fps · H.264 · 约 1.7 MB）。

## 快速开始

1. 下载 `回收站.exe`（或自行构建），双击运行即可。单文件绿色版，无需安装。
2. 列清单、还原、彻底删除、清空用普通权限即可；若遇到「访问被拒绝」，请右键「以管理员身份运行」。
3. 可选 —— 让桌面「回收站」图标直接打开本程序（只写 HKCU，可一键撤销）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\replace-recycle-bin.ps1   # 应用替换
powershell -ExecutionPolicy Bypass -File scripts\restore-recycle-bin.ps1   # 撤销，恢复系统回收站
```

> 「彻底删除」与「清空回收站」删除的是真实文件，不可恢复。

- 索引缓存位于 `%LOCALAPPDATA%\RecycleBin\recycle-index.bin`，删除后会自动重建。
- 调试用环境变量：`RECYCLEBIN_TRACE=1`（各段耗时日志）、`RECYCLEBIN_WORKERS=<n>`（解析线程数）、`RECYCLEBIN_DEL_WORKERS=<n>`（删除线程数）、`RECYCLEBIN_BIN_DIRS`（把回收站目录重定向到合成目录做隔离测试）。

## 构建

需要 Rust stable（MSVC 工具链）+ Visual Studio Build Tools（Windows SDK）。

```powershell
cargo build --release
Copy-Item target\release\回收站.exe .\回收站.exe -Force
```

依赖：`eframe 0.38.1`（Glow 后端）、`trash2 5.8.0`、`chrono 0.4`。release 配置：`opt-level = 3`、`lto = "thin"`、`codegen-units = 4`、`strip = true`、`panic = "abort"`；无控制台窗口（`windows_subsystem = "windows"`）。

## 测试

```powershell
cargo test --lib                # 多语言检查 + fastdel 单元测试
cargo test --test backend_flow  # 后端全流程集成测试 —— 注意：会清空当前用户的真实回收站
```

## 目录结构

```
回收站.exe                 release 可执行文件（单文件）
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
docs/screenshots/           实机截图
docs/开发记录.md             完整开发记录
docs/demo/demo.mp4          演示视频（网页可播放 H.264，约 1.7 MB）
```

## 许可证

[MIT](LICENSE)
