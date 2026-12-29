//! 配色、字体与全局样式

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, Visuals,
};

// ---------- 色板 ----------
pub const BG: Color32 = Color32::from_rgb(0xF3, 0xF5, 0xF9);
pub const SURFACE: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
pub const SURFACE_SOFT: Color32 = Color32::from_rgb(0xF8, 0xFA, 0xFC);
pub const BORDER: Color32 = Color32::from_rgb(0xE4, 0xE8, 0xEF);
pub const ROW_HOVER: Color32 = Color32::from_rgb(0xF2, 0xF5, 0xFA);

pub const TEXT: Color32 = Color32::from_rgb(0x1E, 0x24, 0x33);
pub const TEXT_2: Color32 = Color32::from_rgb(0x5B, 0x65, 0x77);
pub const TEXT_3: Color32 = Color32::from_rgb(0x94, 0x9C, 0xAB);

pub const ACCENT: Color32 = Color32::from_rgb(0x2E, 0x6B, 0xF6);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x24, 0x5B, 0xDD);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0xE7, 0xEF, 0xFF);
pub const ACCENT_SOFT_HOVER: Color32 = Color32::from_rgb(0xD8, 0xE5, 0xFF);

pub const DANGER: Color32 = Color32::from_rgb(0xE0, 0x48, 0x4F);
pub const DANGER_HOVER: Color32 = Color32::from_rgb(0xC6, 0x3A, 0x41);
pub const DANGER_SOFT: Color32 = Color32::from_rgb(0xFD, 0xEC, 0xEC);
pub const DANGER_SOFT_HOVER: Color32 = Color32::from_rgb(0xFB, 0xDC, 0xDC);

pub const SUCCESS: Color32 = Color32::from_rgb(0x16, 0x9C, 0x5A);
pub const WARNING: Color32 = Color32::from_rgb(0xC2, 0x7A, 0x0B);

// ---------- 字体 ----------
fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}

/// 粗体（微软雅黑 Bold）
pub fn bold(size: f32) -> FontId {
    FontId::new(size, bold_family())
}

/// 常规（微软雅黑）
pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

fn load_font(path: &str) -> Option<FontData> {
    let bytes = std::fs::read(path).ok()?;
    let blob: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);
    Some(FontData::from_blob(blob, 0))
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    // 常规中文字体：优先微软雅黑，其次黑体 / 宋体 / 等线
    let mut regular_added = false;
    for (name, path) in [
        ("msyh", r"C:\Windows\Fonts\msyh.ttc"),
        ("simhei", r"C:\Windows\Fonts\simhei.ttf"),
        ("simsun", r"C:\Windows\Fonts\simsun.ttc"),
        ("deng", r"C:\Windows\Fonts\Deng.ttf"),
    ] {
        if let Some(data) = load_font(path) {
            fonts.font_data.insert(name.to_owned(), Arc::new(data));
            for fam in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.to_owned());
            }
            regular_added = true;
            break;
        }
    }

    // 韩文回退：맑은 고딕（malgun），排在中文之后，中文/拉丁优先走前面的字体
    for (name, path) in [
        ("malgun", r"C:\Windows\Fonts\malgun.ttf"),
        ("gulim", r"C:\Windows\Fonts\gulim.ttc"),
    ] {
        if let Some(data) = load_font(path) {
            fonts.font_data.insert(name.to_owned(), Arc::new(data));
            for fam in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.to_owned());
            }
            break;
        }
    }

    // 粗体族 "bold"：微软雅黑 Bold → 韩文粗体 → 回退到常规字体 → 默认字体
    let mut bold_chain: Vec<String> = Vec::new();
    for (name, path) in [
        ("msyhbd", r"C:\Windows\Fonts\msyhbd.ttc"),
        ("simhei_bold", r"C:\Windows\Fonts\simhei.ttf"),
    ] {
        if let Some(data) = load_font(path) {
            fonts.font_data.insert(name.to_owned(), Arc::new(data));
            bold_chain.push(name.to_owned());
            break;
        }
    }
    if let Some(data) = load_font(r"C:\Windows\Fonts\malgunbd.ttf") {
        fonts.font_data.insert("malgunbd".to_owned(), Arc::new(data));
        bold_chain.push("malgunbd".to_owned());
    }
    if bold_chain.is_empty() && regular_added {
        bold_chain.push("msyh".to_owned());
    }
    if let Some(defaults) = fonts.families.get(&FontFamily::Proportional) {
        for n in defaults.clone() {
            if !bold_chain.contains(&n) {
                bold_chain.push(n);
            }
        }
    }
    fonts.families.insert(bold_family(), bold_chain);

    ctx.set_fonts(fonts);
}

/// 安装全局主题（浅色）
pub fn install(ctx: &egui::Context) {
    setup_fonts(ctx);
    ctx.set_theme(egui::ThemePreference::Light);

    let mut v = Visuals::light();
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = Color32::WHITE;
    v.faint_bg_color = SURFACE_SOFT;
    v.selection.bg_fill = ACCENT_SOFT;
    v.selection.stroke = Stroke::new(1.0, ACCENT);

    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_2);

    v.widgets.inactive.weak_bg_fill = SURFACE_SOFT;
    v.widgets.inactive.bg_fill = SURFACE_SOFT;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.hovered.weak_bg_fill = ACCENT_SOFT;
    v.widgets.hovered.bg_fill = ACCENT_SOFT;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.active.weak_bg_fill = ACCENT_SOFT_HOVER;
    v.widgets.active.bg_fill = ACCENT_SOFT_HOVER;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.open.weak_bg_fill = ACCENT_SOFT;
    v.widgets.open.bg_fill = ACCENT_SOFT;

    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = CornerRadius::same(8);
        w.expansion = 0.0;
    }

    ctx.set_visuals(v);

    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.menu_margin = egui::Margin::same(6);
        s.spacing.scroll.bar_width = 9.0;
        s.spacing.scroll.floating = false;
    });
}