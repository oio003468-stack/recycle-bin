//! LINGSHI 回收站 — 用 Rust 重构的 Windows 回收站管理器
//!
//! 入口：单实例检查 → 初始化窗口与主题 → 启动后台线程读取回收站。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use eframe::egui;
use lingshi::{app, i18n, widgets};

fn main() -> eframe::Result {
    // 读取上次选择的界面语言（没有则默认简体中文）
    i18n::init();

    // 单实例：再次从“回收站”入口启动时，把已打开的窗口带到前台即可
    if let Some(prev) = claim_single_instance() {
        focus_existing(prev);
        return Ok(());
    }

    // 窗口 / 渲染器初始化要几百毫秒：趁这段时间让后台线程先把索引缓存和列表预热好
    if std::env::var_os("LINGSHI_TRACE").is_some() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        eprintln!("[trace] main t={ms}");
    }
    lingshi::backend::prewarm();

    let title = i18n::t(i18n::Key::AppTitle);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([920.0, 580.0])
            .with_icon(widgets::app_icon()),
        centered: true,
        // OpenGL(Glow) 后端：窗口上下文创建比 wgpu(DX12) 快，启动耗时更短
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(|cc| Ok(Box::new(app::RecycleApp::new(cc)))),
    )
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 用命名互斥量判断是否已有实例在运行；返回 `Some(hwnd)` 表示应激活已有窗口
/// （`hwnd` 为空表示旧实例的窗口还没创建出来，直接退出即可）。
fn claim_single_instance() -> Option<*mut c_void> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    }

    let name = wide("Local\\LINGSHI_RecycleBin_SingleInstance");
    unsafe {
        // 句柄在进程存活期间一直持有，进程退出时由系统回收
        let _mutex = CreateMutexW(null(), 0, name.as_ptr());
        if GetLastError() == 183 {
            // ERROR_ALREADY_EXISTS：窗口标题随界面语言变化，逐个语言标题查找，兼容旧标题
            let mut candidates: Vec<String> = i18n::Lang::ALL
                .iter()
                .map(|&l| i18n::text(l, i18n::Key::AppTitle).to_owned())
                .collect();
            candidates.push("LINGSHI 回收站".to_owned());
            for t in candidates {
                let title = wide(&t);
                let hwnd = FindWindowW(null(), title.as_ptr());
                if !hwnd.is_null() {
                    return Some(hwnd);
                }
            }
            return Some(null_mut());
        }
    }
    None
}

fn focus_existing(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }
    unsafe {
        ShowWindow(hwnd, 9); // SW_RESTORE：最小化也恢复
        SetForegroundWindow(hwnd);
    }
}