//! 自绘小部件：应用图标、Logo、空状态插画、复选框、排序箭头、文件图标、按钮

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, Painter, Pos2, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::theme::*;

// ---------------------------------------------------------------- 应用图标

pub fn app_icon() -> egui::IconData {
    const N: usize = 64;
    const SS: usize = 4;
    let big = (N * SS) as f32;
    let mut rgba = vec![0u8; N * N * 4];
    for by in 0..N {
        for bx in 0..N {
            let mut acc = [0u32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (bx * SS + sx) as f32 + 0.5;
                    let y = (by * SS + sy) as f32 + 0.5;
                    let c = icon_pixel(x, y, big);
                    for i in 0..4 {
                        acc[i] += c[i] as u32;
                    }
                }
            }
            let n = (SS * SS) as u32;
            let p = (by * N + bx) * 4;
            for i in 0..4 {
                rgba[p + i] = (acc[i] / n) as u8;
            }
        }
    }
    egui::IconData {
        rgba,
        width: N as u32,
        height: N as u32,
    }
}

fn rrect_hit(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if x < x0 || x > x1 || y < y0 || y > y1 {
        return false;
    }
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn icon_pixel(x: f32, y: f32, s: f32) -> [u8; 4] {
    // 圆角方形底板
    if !rrect_hit(x, y, 0.0, 0.0, s, s, s * 0.235) {
        return [0, 0, 0, 0];
    }
    let t = y / s;
    let base = lerp_rgb([64.0, 126.0, 255.0], [28.0, 82.0, 222.0], t);

    // 垃圾桶图形：以中心为原点、按 100 单位计
    let u = s * 0.60 / 100.0;
    let px = (x - s * 0.5) / u;
    let py = (y - s * 0.5 - s * 0.012) / u;

    // 提手（描边圆角矩形）
    let handle = rrect_hit(px, py, -9.5, -53.0, 9.5, -33.0, 4.5)
        && !rrect_hit(px, py, -4.5, -48.0, 4.5, -38.0, 2.0);
    // 桶盖
    let lid = rrect_hit(px, py, -31.0, -39.0, 31.0, -27.0, 3.0);
    // 桶身（上宽下窄 + 圆角底部）
    let body = {
        let in_y = py >= -21.0 && py <= 41.0;
        if in_y {
            let hw = if py <= 30.0 {
                24.0 - (py + 21.0) * (4.2 / 51.0)
            } else {
                let r = 9.0;
                let base = 24.0 - 51.0 * (4.2 / 51.0) - r; // 底部圆角圆心处半宽
                let dy = py - 32.0;
                if (0.0..=r).contains(&dy) {
                    base + (r * r - dy * dy).max(0.0).sqrt()
                } else if py <= 32.0 {
                    24.0 - (py + 21.0) * (4.2 / 51.0)
                } else {
                    -1.0
                }
            };
            hw > 0.0 && px.abs() <= hw
        } else {
            false
        }
    };
    let slot = rrect_hit(px, py, -12.5, -8.0, -5.5, 29.0, 3.0)
        || rrect_hit(px, py, 5.5, -8.0, 12.5, 29.0, 3.0);

    let col = if (handle || lid || body) && !slot {
        [255.0, 255.0, 255.0]
    } else if slot {
        base
    } else {
        base
    };
    [
        col[0].clamp(0.0, 255.0) as u8,
        col[1].clamp(0.0, 255.0) as u8,
        col[2].clamp(0.0, 255.0) as u8,
        255,
    ]
}

// ---------------------------------------------------------------- 桶形图形

/// 生成一个垃圾桶图形（以 c 为中心，s 为整体高度），用于 Logo 与空状态插画
pub fn bin_shapes(c: Pos2, s: f32, fg: Color32, slot: Color32) -> Vec<Shape> {
    let u = s / 100.0;
    let rad = |v: f32| CornerRadius::same((v * u).round().clamp(1.0, 255.0) as u8);
    let mut shapes = Vec::new();

    // 提手（描边）
    let handle = Rect::from_min_max(
        pos2(c.x - 9.0 * u, c.y - 53.0 * u),
        pos2(c.x + 9.0 * u, c.y - 33.0 * u),
    );
    shapes.push(Shape::rect_stroke(
        handle,
        rad(4.5),
        Stroke::new(5.0 * u, fg),
        StrokeKind::Inside,
    ));
    // 桶盖
    let lid = Rect::from_min_max(
        pos2(c.x - 31.0 * u, c.y - 39.0 * u),
        pos2(c.x + 31.0 * u, c.y - 27.0 * u),
    );
    shapes.push(Shape::rect_filled(lid, rad(3.0), fg));
    // 桶身
    let body = vec![
        pos2(c.x - 24.0 * u, c.y - 21.0 * u),
        pos2(c.x + 24.0 * u, c.y - 21.0 * u),
        pos2(c.x + 21.2 * u, c.y + 30.0 * u),
        pos2(c.x + 19.8 * u, c.y + 36.5 * u),
        pos2(c.x + 15.0 * u, c.y + 41.0 * u),
        pos2(c.x - 15.0 * u, c.y + 41.0 * u),
        pos2(c.x - 19.8 * u, c.y + 36.5 * u),
        pos2(c.x - 21.2 * u, c.y + 30.0 * u),
    ];
    shapes.push(Shape::convex_polygon(body, fg, Stroke::NONE));
    // 两条竖槽
    for x0 in [-12.5f32, 5.5] {
        let r = Rect::from_min_max(
            pos2(c.x + x0 * u, c.y - 8.0 * u),
            pos2(c.x + (x0 + 7.0) * u, c.y + 29.0 * u),
        );
        shapes.push(Shape::rect_filled(r, rad(3.0), slot));
    }
    shapes
}

/// 顶栏 Logo：蓝色圆角方块 + 白色垃圾桶
pub fn logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same((size * 0.26) as u8), ACCENT);
    // 顶部高光条
    let hl = Rect::from_min_max(
        pos2(rect.left() + size * 0.12, rect.top() + size * 0.07),
        pos2(rect.right() - size * 0.12, rect.top() + size * 0.20),
    );
    p.rect_filled(hl, CornerRadius::same((size * 0.06) as u8), Color32::from_white_alpha(26));
    for sh in bin_shapes(rect.center() + vec2(0.0, size * 0.015), size * 0.60, Color32::WHITE, ACCENT) {
        p.add(sh);
    }
}

/// 空状态插画：浅蓝圆底 + 垃圾桶
pub fn empty_art(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(136.0, 132.0), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    p.circle_filled(c, 56.0, ACCENT_SOFT);
    // 点缀
    p.circle_filled(c + vec2(-44.0, -30.0), 4.0, Color32::from_rgb(0xB9, 0xD0, 0xFF));
    p.circle_filled(c + vec2(46.0, 26.0), 5.0, Color32::from_rgb(0xC5, 0xD8, 0xFF));
    p.circle_filled(c + vec2(42.0, -36.0), 2.6, Color32::from_rgb(0xD3, 0xE1, 0xFF));
    for sh in bin_shapes(c + vec2(0.0, 2.0), 62.0, ACCENT, ACCENT_SOFT) {
        p.add(sh);
    }
}

// ---------------------------------------------------------------- 复选框

pub fn paint_checkbox(
    p: &Painter,
    rect: Rect,
    checked: bool,
    indeterminate: bool,
    enabled: bool,
    hovered: bool,
) {
    let r = CornerRadius::same(5);
    if checked || indeterminate {
        let bg = if !enabled {
            Color32::from_rgb(0xB9, 0xCC, 0xEE)
        } else if hovered {
            ACCENT_HOVER
        } else {
            ACCENT
        };
        p.rect_filled(rect, r, bg);
        let w = Stroke::new(2.0, Color32::WHITE);
        if checked {
            let a = rect.left_top() + vec2(4.0, 9.4);
            let b = rect.left_top() + vec2(7.5, 13.0);
            let c = rect.left_top() + vec2(14.2, 5.2);
            p.add(Shape::line(vec![a, b, c], w));
        } else {
            let y = rect.center().y;
            p.line_segment(
                [pos2(rect.left() + 4.5, y), pos2(rect.right() - 4.5, y)],
                w,
            );
        }
    } else {
        let (bg, border) = if !enabled {
            (
                Color32::from_rgb(0xF3, 0xF5, 0xF8),
                Color32::from_rgb(0xD8, 0xDD, 0xE6),
            )
        } else if hovered {
            (Color32::from_rgb(0xF0, 0xF5, 0xFF), ACCENT)
        } else {
            (Color32::WHITE, Color32::from_rgb(0xC2, 0xCA, 0xD6))
        };
        p.rect_filled(rect, r, bg);
        p.rect_stroke(rect, r, Stroke::new(1.2, border), StrokeKind::Inside);
    }
}

pub fn checkbox(ui: &mut Ui, checked: bool, indeterminate: bool, enabled: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::splat(18.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let hovered = enabled && resp.hovered();
    paint_checkbox(ui.painter(), rect, checked, indeterminate, enabled, hovered);
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    resp
}

// ---------------------------------------------------------------- 排序箭头

pub fn sort_arrow(p: &Painter, center: Pos2, asc: bool, color: Color32) {
    let s = 3.4;
    let pts = if asc {
        vec![
            pos2(center.x, center.y - s),
            pos2(center.x - s, center.y + s * 0.8),
            pos2(center.x + s, center.y + s * 0.8),
        ]
    } else {
        vec![
            pos2(center.x, center.y + s),
            pos2(center.x - s, center.y - s * 0.8),
            pos2(center.x + s, center.y - s * 0.8),
        ]
    };
    p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

// ---------------------------------------------------------------- 条目图标

pub fn paint_item_icon(p: &Painter, center: Pos2, is_dir: bool, color: Color32) {
    if is_dir {
        // 文件夹：小标签 + 主体
        let tab = Rect::from_min_max(
            pos2(center.x - 10.0, center.y - 9.5),
            pos2(center.x + 0.5, center.y - 3.0),
        );
        p.rect_filled(tab, CornerRadius::same(2), color);
        let body = Rect::from_min_max(
            pos2(center.x - 10.0, center.y - 5.5),
            pos2(center.x + 10.0, center.y + 8.5),
        );
        p.rect_filled(body, CornerRadius::same(3), color);
    } else {
        // 文档：右上折角
        let tl = pos2(center.x - 7.5, center.y - 9.5);
        let pts = vec![
            tl + vec2(0.0, 2.0),
            tl + vec2(2.0, 0.0),
            tl + vec2(10.0, 0.0),
            tl + vec2(15.0, 5.0),
            tl + vec2(15.0, 17.0),
            tl + vec2(13.0, 19.0),
            tl + vec2(2.0, 19.0),
            tl + vec2(0.0, 17.0),
        ];
        p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        let fold = vec![
            tl + vec2(10.0, 0.0),
            tl + vec2(10.0, 5.0),
            tl + vec2(15.0, 5.0),
        ];
        p.add(Shape::convex_polygon(
            fold,
            Color32::from_rgba_unmultiplied(255, 255, 255, 120),
            Stroke::NONE,
        ));
    }
}

// ---------------------------------------------------------------- 按钮

#[derive(Clone, Copy)]
pub struct BtnPalette {
    pub bg: Color32,
    pub hover: Color32,
    pub active: Color32,
    pub fg: Color32,
    pub border: Color32,
    pub border_hover: Color32,
}

impl BtnPalette {
    pub fn secondary() -> Self {
        Self {
            bg: SURFACE,
            hover: SURFACE_SOFT,
            active: Color32::from_rgb(0xEC, 0xF0, 0xF6),
            fg: TEXT,
            border: BORDER,
            border_hover: Color32::from_rgb(0xC7, 0xD0, 0xDE),
        }
    }
    pub fn soft_accent() -> Self {
        Self {
            bg: ACCENT_SOFT,
            hover: ACCENT_SOFT_HOVER,
            active: Color32::from_rgb(0xC8, 0xDA, 0xFF),
            fg: ACCENT_HOVER,
            border: Color32::from_rgb(0xD5, 0xE2, 0xFF),
            border_hover: Color32::from_rgb(0xB4, 0xCC, 0xFF),
        }
    }
    pub fn soft_danger() -> Self {
        Self {
            bg: DANGER_SOFT,
            hover: DANGER_SOFT_HOVER,
            active: Color32::from_rgb(0xF7, 0xCB, 0xCC),
            fg: DANGER_HOVER,
            border: Color32::from_rgb(0xF8, 0xD5, 0xD5),
            border_hover: Color32::from_rgb(0xF1, 0xAE, 0xAF),
        }
    }
    pub fn solid_accent() -> Self {
        Self {
            bg: ACCENT,
            hover: ACCENT_HOVER,
            active: Color32::from_rgb(0x1C, 0x4C, 0xC4),
            fg: Color32::WHITE,
            border: ACCENT,
            border_hover: ACCENT_HOVER,
        }
    }
    pub fn solid_danger() -> Self {
        Self {
            bg: DANGER,
            hover: DANGER_HOVER,
            active: Color32::from_rgb(0xAE, 0x30, 0x37),
            fg: Color32::WHITE,
            border: DANGER,
            border_hover: DANGER_HOVER,
        }
    }
}

/// 自绘按钮（圆角 9、高 34、有 hover/active 状态）
pub fn action_button(ui: &mut Ui, label: &str, pal: BtnPalette, enabled: bool, min_w: f32) -> Response {
    action_button_sized(ui, label, pal, enabled, min_w, 34.0)
}

pub fn action_button_sized(
    ui: &mut Ui,
    label: &str,
    pal: BtnPalette,
    enabled: bool,
    min_w: f32,
    height: f32,
) -> Response {
    let text_color = if enabled {
        pal.fg
    } else {
        Color32::from_rgb(0xAD, 0xB5, 0xC2)
    };
    let font = regular(13.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let w = (galley.size().x + 28.0).max(min_w);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), sense);

    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();

    let (bg, border) = if !enabled {
        (
            Color32::from_rgb(0xF0, 0xF2, 0xF6),
            Color32::from_rgb(0xE7, 0xEA, 0xF0),
        )
    } else if pressed {
        (pal.active, pal.border_hover)
    } else if hovered {
        (pal.hover, pal.border_hover)
    } else {
        (pal.bg, pal.border)
    };

    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(9), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let pos = rect.center() - galley.size() / 2.0;
    p.galley(pos, galley, text_color);

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 圆形底的符号图标（"!" 用于提示对话框）
pub fn round_glyph(ui: &mut Ui, glyph: &str, bg: Color32, fg: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.circle_filled(rect.center(), size * 0.5, bg);
    p.text(
        rect.center() + vec2(0.0, -0.5),
        egui::Align2::CENTER_CENTER,
        glyph,
        bold(size * 0.55),
        fg,
    );
}

/// 字体族辅助：确认自定义族存在时的回退展示用（保留给调用方）
#[allow(dead_code)]
pub fn family_name() -> FontFamily {
    FontFamily::Name("bold".into())
}