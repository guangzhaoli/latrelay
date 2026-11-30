//! 仿 macOS「系统设置」风格的配色、字体和控件。
//!
//! 只负责外观：分组列表（圆角分组 + 行间细分隔线，左标签右控件）、开关、分段控件、
//! 弹出菜单的上下箭头、展开三角、提示条、侧边栏条目和几个手绘图标。
//! 强调色取 Apple 公开的系统色；背景灰度是对照截图凭眼睛调的，不是官方数值。

use eframe::egui::{self, pos2, vec2, Color32, CornerRadius, FontFamily, FontId, Rect, Response, RichText, Sense, Shape, Stroke, Ui};
use std::sync::Arc;

pub const SEMIBOLD: &str = "semibold";

#[cfg(target_os = "macos")]
const HIRAGINO_Y: f32 = 0.12;

#[derive(Clone, Copy)]
pub struct Palette {
    pub window: Color32,
    pub sidebar: Color32,
    pub group: Color32,
    pub group_stroke: Color32,
    pub separator: Color32,
    pub label: Color32,
    pub secondary: Color32,
    pub tertiary: Color32,
    pub control: Color32,
    pub control_hover: Color32,
    pub control_active: Color32,
    pub switch_off: Color32,
    pub accent: Color32,
    pub green: Color32,
    pub orange: Color32,
    pub red: Color32,
    pub purple: Color32,
    pub indigo: Color32,
    pub teal: Color32,
    pub gray: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            window: Color32::from_rgb(30, 30, 30),
            sidebar: Color32::from_rgb(38, 38, 40),
            group: Color32::from_rgb(42, 42, 44),
            group_stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            separator: Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            label: Color32::from_rgba_unmultiplied(255, 255, 255, 222),
            secondary: Color32::from_rgba_unmultiplied(235, 235, 245, 140),
            tertiary: Color32::from_rgba_unmultiplied(235, 235, 245, 70),
            control: Color32::from_rgb(70, 70, 72),
            control_hover: Color32::from_rgb(82, 82, 84),
            control_active: Color32::from_rgb(96, 96, 98),
            switch_off: Color32::from_rgb(64, 64, 66),
            accent: Color32::from_rgb(10, 132, 255),
            green: Color32::from_rgb(48, 209, 88),
            orange: Color32::from_rgb(255, 159, 10),
            red: Color32::from_rgb(255, 69, 58),
            purple: Color32::from_rgb(191, 90, 242),
            indigo: Color32::from_rgb(94, 92, 230),
            teal: Color32::from_rgb(64, 200, 224),
            gray: Color32::from_rgb(142, 142, 147),
        }
    } else {
        Palette {
            window: Color32::from_rgb(242, 242, 244),
            sidebar: Color32::from_rgb(228, 228, 231),
            group: Color32::from_rgb(252, 252, 252),
            group_stroke: Color32::from_rgba_unmultiplied(0, 0, 0, 16),
            separator: Color32::from_rgba_unmultiplied(0, 0, 0, 22),
            label: Color32::from_rgba_unmultiplied(0, 0, 0, 222),
            secondary: Color32::from_rgba_unmultiplied(60, 60, 67, 155),
            tertiary: Color32::from_rgba_unmultiplied(60, 60, 67, 80),
            control: Color32::from_rgb(255, 255, 255),
            control_hover: Color32::from_rgb(246, 246, 246),
            control_active: Color32::from_rgb(232, 232, 232),
            switch_off: Color32::from_rgb(224, 224, 227),
            accent: Color32::from_rgb(0, 122, 255),
            green: Color32::from_rgb(52, 199, 89),
            orange: Color32::from_rgb(255, 149, 0),
            red: Color32::from_rgb(255, 59, 48),
            purple: Color32::from_rgb(175, 82, 222),
            indigo: Color32::from_rgb(88, 86, 214),
            teal: Color32::from_rgb(48, 176, 199),
            gray: Color32::from_rgb(142, 142, 147),
        }
    }
}

pub fn pal(ui: &Ui) -> Palette {
    palette(ui.visuals().dark_mode)
}

// ———————————————————————— 字体 ————————————————————————

/// 系统字体按需映射进内存（PingFang 有 60 MB，不整个读进来）。
#[cfg(not(target_arch = "wasm32"))]
fn map_font(path: &str) -> Option<Arc<memmap2::Mmap>> {
    let f = std::fs::File::open(path).ok()?;
    // 系统字体文件只读，映射期间不会被改写
    unsafe { memmap2::Mmap::map(&f) }.ok().map(Arc::new)
}

fn face(blob: &Arc<memmap2::Mmap>, index: u32, coords: &[(&[u8; 4], f32)]) -> egui::FontData {
    let mut fd = egui::FontData::from_blob(blob.clone(), index);
    let mut tw = egui::FontTweak::default();
    for (tag, v) in coords {
        tw.coords.push(**tag, *v);
    }
    fd.tweak = tw;
    fd
}

/// 装字体：macOS 用 SF Pro + 苹方（和系统界面一致），Windows 用 Segoe UI + 微软雅黑，
/// 都找不到时退回原来的中文字体候选列表。另注册一个 `semibold` 字族给标题用。
pub fn install_fonts(ctx: &egui::Context) {
    ctx.set_fonts(font_definitions());
}

fn font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut regular: Vec<String> = Vec::new();
    let mut semibold: Vec<String> = Vec::new();
    let add = |fonts: &mut egui::FontDefinitions, name: &str, fd: egui::FontData, list: &mut Vec<String>| {
        fonts.font_data.insert(name.into(), Arc::new(fd));
        list.push(name.into());
    };

    let mut latin_ok = false;
    let mut cjk_ok = false;
    #[cfg(target_os = "macos")]
    {
        if let Some(sf) = map_font("/System/Library/Fonts/SFNS.ttf") {
            // opsz 17 = 正文用的光学尺寸（默认 28 是标题字形，小字号下太细太紧）
            add(&mut fonts, "sf", face(&sf, 0, &[(b"wght", 400.0), (b"opsz", 17.0)]), &mut regular);
            add(&mut fonts, "sf-semibold", face(&sf, 0, &[(b"wght", 600.0), (b"opsz", 17.0)]), &mut semibold);
            latin_ok = true;
        }
        // 苹方（PingFangUI.ttc）的字形 egui 栅格化出来是空的，所以中文用冬青黑体：
        // W3 正文、W6 标题，和苹方同属无衬线黑体，系统自带
        if let Some(h) = map_font("/System/Library/Fonts/Hiragino Sans GB.ttc") {
            // 冬青黑体的字身比 SF 偏上：整体下移一点，让中英文基线对齐（凭截图调的）
            let shift = |mut fd: egui::FontData| {
                fd.tweak.y_offset_factor = HIRAGINO_Y;
                fd
            };
            add(&mut fonts, "hiragino", shift(face(&h, 0, &[])), &mut regular);
            add(&mut fonts, "hiragino-w6", shift(face(&h, 2, &[])), &mut semibold);
            cjk_ok = true;
        }
    }
    #[cfg(windows)]
    {
        if let Some(s) = map_font("C:\\Windows\\Fonts\\segoeui.ttf") {
            add(&mut fonts, "segoe", face(&s, 0, &[]), &mut regular);
            latin_ok = true;
        }
        if let Some(s) = map_font("C:\\Windows\\Fonts\\seguisb.ttf") {
            add(&mut fonts, "segoe-semibold", face(&s, 0, &[]), &mut semibold);
        }
        if let Some(y) = map_font("C:\\Windows\\Fonts\\msyh.ttc") {
            add(&mut fonts, "yahei", face(&y, 0, &[]), &mut regular);
            cjk_ok = true;
            if let Some(b) = map_font("C:\\Windows\\Fonts\\msyhbd.ttc") {
                add(&mut fonts, "yahei-bold", face(&b, 0, &[]), &mut semibold);
            } else {
                add(&mut fonts, "yahei-sb", face(&y, 0, &[]), &mut semibold);
            }
        }
    }
    if !cjk_ok {
        // 原来的候选列表：中文字体放首位，数字和汉字同一套字形
        let candidates: &[(&str, u32)] = &[
            ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
            ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
            ("/Library/Fonts/Arial Unicode.ttf", 0),
            ("C:\\Windows\\Fonts\\msyh.ttf", 0),
            ("C:\\Windows\\Fonts\\simhei.ttf", 0),
            ("C:\\Windows\\Fonts\\simsun.ttc", 0),
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
        ];
        for (p, i) in candidates {
            if let Some(m) = map_font(p) {
                fonts.font_data.insert("cjk".into(), Arc::new(face(&m, *i, &[])));
                if latin_ok {
                    regular.push("cjk".into());
                    semibold.push("cjk".into());
                } else {
                    regular.insert(0, "cjk".into());
                    semibold.insert(0, "cjk".into());
                }
                break;
            }
        }
    }
    // 半粗字族缺哪一半就用常规体补上
    for r in &regular {
        if !semibold.iter().any(|s| s.starts_with(r.as_str())) {
            semibold.push(r.clone());
        }
    }
    regular.extend(defaults.iter().cloned());
    semibold.extend(defaults.iter().cloned());
    fonts.families.insert(FontFamily::Proportional, regular.clone());
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), semibold);
    #[cfg(target_os = "macos")]
    if let Some(m) = map_font("/System/Library/Fonts/SFNSMono.ttf") {
        fonts.font_data.insert("sf-mono".into(), Arc::new(face(&m, 0, &[(b"wght", 400.0)])));
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "sf-mono".into());
    }
    for r in &regular {
        let mono = fonts.families.entry(FontFamily::Monospace).or_default();
        if !mono.contains(r) {
            mono.push(r.clone());
        }
    }
    fonts
}

pub fn semibold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).size(size).family(FontFamily::Name(SEMIBOLD.into()))
}

// ———————————————————————— 主题 ————————————————————————

pub fn apply_theme(ctx: &egui::Context, dark: bool) {
    let p = palette(dark);
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.window;
    v.window_fill = p.group;
    v.extreme_bg_color = if dark { Color32::from_rgb(28, 28, 30) } else { Color32::WHITE };
    v.text_edit_bg_color = Some(v.extreme_bg_color);
    v.faint_bg_color = p.group;
    v.override_text_color = None;
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.orange;
    v.error_fg_color = p.red;
    v.selection.bg_fill = p.accent.gamma_multiply(if dark { 0.55 } else { 0.35 });
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0, p.group_stroke);
    v.slider_trailing_fill = true;
    v.handle_shape = egui::style::HandleShape::Circle;
    v.indent_has_left_vline = false;
    v.collapsing_header_frame = false;
    let r = CornerRadius::same(6);
    let border = if dark { Stroke::NONE } else { Stroke::new(0.5, Color32::from_rgba_unmultiplied(0, 0, 0, 40)) };
    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.separator);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.label);
    w.noninteractive.corner_radius = r;
    w.inactive.weak_bg_fill = p.control;
    w.inactive.bg_fill = p.switch_off;
    w.inactive.bg_stroke = border;
    w.inactive.fg_stroke = Stroke::new(1.0, p.label);
    w.inactive.corner_radius = r;
    w.hovered.weak_bg_fill = p.control_hover;
    w.hovered.bg_fill = p.control_hover;
    w.hovered.bg_stroke = border;
    w.hovered.fg_stroke = Stroke::new(1.0, p.label);
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;
    w.active.weak_bg_fill = p.control_active;
    w.active.bg_fill = p.control_active;
    w.active.bg_stroke = border;
    w.active.fg_stroke = Stroke::new(1.0, p.label);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;
    w.open.weak_bg_fill = p.control_active;
    w.open.corner_radius = r;
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        use egui::TextStyle::*;
        s.text_styles.insert(Small, FontId::proportional(11.0));
        s.text_styles.insert(Body, FontId::proportional(13.0));
        s.text_styles.insert(Button, FontId::proportional(13.0));
        s.text_styles.insert(Heading, FontId::new(15.0, FontFamily::Name(SEMIBOLD.into())));
        s.text_styles.insert(Monospace, FontId::monospace(12.0));
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(10.0, 3.0);
        s.spacing.interact_size = vec2(40.0, 22.0);
        s.spacing.slider_width = 200.0;
        s.spacing.slider_rail_height = 4.0;
        s.spacing.combo_width = 180.0;
        s.spacing.menu_margin = egui::Margin::same(5);
    });
}

// ———————————————————————— 分组列表 ————————————————————————

/// 分组标题（分组外面、左上方的小标题）。
pub fn section(ui: &mut Ui, title: &str, note: &str) {
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.add_space(2.0);
        ui.label(semibold(title, 13.0).color(pal(ui).label));
        if !note.is_empty() {
            ui.label(RichText::new(note).size(11.0).color(pal(ui).secondary));
        }
    });
    ui.add_space(2.0);
}

/// 圆角分组背景。
pub fn group<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = pal(ui);
    egui::Frame::new()
        .fill(p.group)
        .stroke(Stroke::new(1.0, p.group_stroke))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 2))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 分组里的一行一行：左边标签、右边控件，行之间细线分隔。
pub struct Form {
    rows: usize,
}

pub const ROW_H: f32 = 36.0;

impl Form {
    pub fn new() -> Self {
        Form { rows: 0 }
    }

    fn separator(&mut self, ui: &mut Ui) {
        if self.rows > 0 {
            let p = pal(ui);
            let r = ui.available_rect_before_wrap();
            ui.painter().hline(r.left()..=r.right(), r.top(), Stroke::new(0.5, p.separator));
        }
        self.rows += 1;
    }

    /// 标签 + 右对齐的控件。`add` 里的控件按从右到左的顺序添加。
    pub fn row(&mut self, ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
        self.row_note(ui, label, "", add);
    }

    /// 带说明的一行：说明文字在标签下方，小一号灰色。
    pub fn row_note(&mut self, ui: &mut Ui, label: &str, note: &str, add: impl FnOnce(&mut Ui)) {
        self.separator(ui);
        let p = pal(ui);
        let w = ui.available_width();
        ui.allocate_ui_with_layout(vec2(w, ROW_H), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_height(ROW_H);
            ui.label(RichText::new(label).color(p.label));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add);
        });
        if !note.is_empty() {
            ui.add(egui::Label::new(RichText::new(note).size(11.0).color(p.secondary)).wrap());
            ui.add_space(8.0);
        }
    }

    /// 占满一行的自定义内容（例如提示条、说明段落）。
    pub fn full(&mut self, ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
        self.separator(ui);
        ui.add_space(8.0);
        add(ui);
        ui.add_space(8.0);
    }
}

/// 灰色说明文字（分组下面的脚注等）。
pub fn footnote(ui: &mut Ui, text: &str) {
    let c = pal(ui).secondary;
    ui.horizontal_wrapped(|ui| {
        ui.add_space(2.0);
        ui.add(egui::Label::new(RichText::new(text).size(11.0).color(c)).wrap());
    });
}

// ———————————————————————— 控件 ————————————————————————

/// macOS 样式开关。
pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let size = vec2(32.0, 18.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, ""));
    if ui.is_rect_visible(rect) {
        let p = pal(ui);
        let t = ui.ctx().animate_bool_responsive(resp.id, *on);
        let off = p.switch_off;
        let fill = lerp_color(off, p.accent, t);
        let fill = if ui.is_enabled() { fill } else { fill.gamma_multiply(0.5) };
        let painter = ui.painter();
        painter.rect(rect, CornerRadius::same(9), fill, Stroke::new(0.5, Color32::from_black_alpha(30)), egui::StrokeKind::Inside);
        let r = rect.height() / 2.0 - 1.5;
        let cx = egui::lerp((rect.left() + r + 1.5)..=(rect.right() - r - 1.5), t);
        let c = pos2(cx, rect.center().y);
        painter.circle_filled(c + vec2(0.0, 0.5), r + 0.5, Color32::from_black_alpha(40));
        painter.circle_filled(c, r, if ui.is_enabled() { Color32::WHITE } else { Color32::from_gray(200) });
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()), f(a.a(), b.a()))
}

/// 分段控件（替代单选按钮）。返回是否改变。
pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, items: &[(T, &str)]) -> bool {
    let p = pal(ui);
    let dark = ui.visuals().dark_mode;
    let font = FontId::proportional(12.0);
    let widths: Vec<f32> = items
        .iter()
        .map(|(_, t)| ui.fonts_mut(|f| f.layout_no_wrap(t.to_string(), font.clone(), p.label).size().x) + 22.0)
        .collect();
    let total = widths.iter().sum::<f32>() + 4.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, 22.0), Sense::hover());
    let bg = if dark { Color32::from_rgb(54, 54, 56) } else { Color32::from_rgb(226, 226, 229) };
    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    let mut x = rect.left() + 2.0;
    let mut changed = false;
    for (i, (v, t)) in items.iter().enumerate() {
        let r = Rect::from_min_size(pos2(x, rect.top() + 2.0), vec2(widths[i], rect.height() - 4.0));
        let resp = ui.interact(r, ui.scope_id().with(("seg", i)), Sense::click());
        let sel = *value == *v;
        if sel {
            let fill = if dark { Color32::from_rgb(100, 100, 104) } else { Color32::WHITE };
            ui.painter().rect_filled(r.translate(vec2(0.0, 0.5)), CornerRadius::same(5), Color32::from_black_alpha(25));
            ui.painter().rect_filled(r, CornerRadius::same(5), fill);
        } else if resp.hovered() && ui.is_enabled() {
            ui.painter().rect_filled(r, CornerRadius::same(5), p.tertiary.gamma_multiply(0.3));
        } else if i > 0 && *value != items[i - 1].0 {
            ui.painter().vline(r.left(), r.shrink2(vec2(0.0, 4.0)).y_range(), Stroke::new(1.0, p.separator));
        }
        let color = if ui.is_enabled() { p.label } else { p.tertiary };
        ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, *t, font.clone(), color);
        if resp.clicked() && !sel {
            *value = *v;
            changed = true;
        }
        x += widths[i];
    }
    changed
}

/// 弹出菜单按钮右侧的上下箭头（蓝色圆角小方块，和 macOS 的弹出按钮一样）。
pub fn popup_icon(ui: &Ui, rect: Rect, _v: &egui::style::WidgetVisuals, _open: bool) {
    let p = pal(ui);
    let r = Rect::from_center_size(rect.center(), vec2(16.0, 16.0));
    let fill = if ui.is_enabled() { p.accent } else { p.gray.gamma_multiply(0.6) };
    ui.painter().rect_filled(r, CornerRadius::same(4), fill);
    let c = r.center();
    let s = Stroke::new(1.4, Color32::WHITE);
    ui.painter().line(vec![c + vec2(-3.0, -1.5), c + vec2(0.0, -4.5), c + vec2(3.0, -1.5)], s);
    ui.painter().line(vec![c + vec2(-3.0, 1.5), c + vec2(0.0, 4.5), c + vec2(3.0, 1.5)], s);
}

/// 弹出菜单（ComboBox）统一外观。
pub fn popup<'a>(id: impl egui::AsIdSalt, width: f32, selected: impl egui::IntoAtoms<'a>) -> egui::ComboBox<'a> {
    egui::ComboBox::from_id_salt(id).width(width).selected_text(selected).icon(popup_icon)
}

/// 展开三角（替代 CollapsingHeader 默认的箭头）。
pub fn disclosure_icon(ui: &mut Ui, openness: f32, resp: &Response) {
    let p = pal(ui);
    let c = resp.rect.center();
    let rot = egui::emath::Rot2::from_angle(std::f32::consts::FRAC_PI_2 * openness);
    let pts = [vec2(-2.0, -4.0), vec2(2.5, 0.0), vec2(-2.0, 4.0)].map(|v| c + rot * v);
    ui.painter().line(pts.to_vec(), Stroke::new(1.6, p.secondary));
}

pub fn disclosure(title: &str) -> egui::CollapsingHeader {
    egui::CollapsingHeader::new(semibold(title, 13.0)).icon(disclosure_icon)
}

/// 主按钮（强调色填充）。
pub fn prominent_button(ui: &mut Ui, text: &str) -> Response {
    let p = pal(ui);
    ui.add(
        egui::Button::new(RichText::new(text).size(13.0).color(Color32::WHITE))
            .fill(if ui.is_enabled() { p.accent } else { p.gray })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(6))
            .min_size(vec2(96.0, 26.0)),
    )
}

/// 普通按钮（和系统的推按钮一样：灰底圆角）。
pub fn push_button(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Button::new(RichText::new(text).size(13.0)).corner_radius(CornerRadius::same(6)).min_size(vec2(96.0, 26.0)))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Info,
    Warn,
    Error,
    Ok,
}

/// 提示条：左侧圆形图标 + 文字，浅色底。
pub fn notice(ui: &mut Ui, tone: Tone, text: &str) {
    let p = pal(ui);
    let c = match tone {
        Tone::Info => p.accent,
        Tone::Warn => p.orange,
        Tone::Error => p.red,
        Tone::Ok => p.green,
    };
    egui::Frame::new()
        .fill(c.gamma_multiply(if ui.visuals().dark_mode { 0.16 } else { 0.10 }))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 8.0, c);
                let glyph = match tone {
                    Tone::Info => "i",
                    Tone::Ok => "✓",
                    _ => "!",
                };
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, glyph, FontId::new(11.0, FontFamily::Name(SEMIBOLD.into())), Color32::WHITE);
                ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.label)).wrap());
            });
        });
}

/// 状态点 + 文字。
pub fn status_dot(ui: &mut Ui, color: Color32, text: &str) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 4.0, color);
        ui.label(RichText::new(text).size(12.0).color(color));
    });
}

/// 细长胶囊进度条（电平表等）。
pub fn capsule_bar(ui: &mut Ui, frac: f32, color: Color32, width: f32) {
    let p = pal(ui);
    let (r, _) = ui.allocate_exact_size(vec2(width, 6.0), Sense::hover());
    let track = if ui.visuals().dark_mode { Color32::from_rgb(58, 58, 60) } else { Color32::from_rgb(222, 222, 226) };
    ui.painter().rect_filled(r, CornerRadius::same(3), track);
    let w = (r.width() * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { 6.0 } else { 0.0 });
    if w > 0.0 {
        ui.painter().rect_filled(Rect::from_min_size(r.min, vec2(w, r.height())), CornerRadius::same(3), color);
    }
    let _ = p;
}

// ———————————————————————— 图标 ————————————————————————

#[derive(Clone, Copy)]
pub enum Icon {
    Send,
    Receive,
    Settings,
    Network,
    Speaker,
}

/// 在 `rect` 里画白色线条图标（用在彩色圆角方块或圆形里）。
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width() / 20.0;
    let st = Stroke::new(1.5 * s, color);
    match icon {
        Icon::Send => {
            // 广播：中心点 + 两层弧
            painter.circle_filled(c + vec2(0.0, 1.0 * s), 1.8 * s, color);
            for (rad, a) in [(4.5, 0.9f32), (7.5, 0.9)] {
                arc(painter, c + vec2(0.0, 1.0 * s), rad * s, -std::f32::consts::FRAC_PI_2 - a, -std::f32::consts::FRAC_PI_2 + a, st);
                arc(painter, c + vec2(0.0, 1.0 * s), rad * s, std::f32::consts::FRAC_PI_2 - a, std::f32::consts::FRAC_PI_2 + a, Stroke::NONE);
            }
            painter.line_segment([c + vec2(0.0, 2.5 * s), c + vec2(0.0, 7.0 * s)], st);
        }
        Icon::Receive => {
            // 耳机：上方半圆 + 两个耳罩
            arc(painter, c + vec2(0.0, 1.5 * s), 6.0 * s, std::f32::consts::PI, 2.0 * std::f32::consts::PI, st);
            for dx in [-6.0f32, 6.0] {
                let r = Rect::from_center_size(c + vec2(dx * s, 3.5 * s), vec2(3.2 * s, 6.0 * s));
                painter.rect_filled(r, CornerRadius::same((1.4 * s) as u8), color);
            }
        }
        Icon::Settings => {
            // 齿轮：8 个齿 + 圆环
            let n = 8;
            for i in 0..n {
                let a = i as f32 / n as f32 * std::f32::consts::TAU;
                let d = vec2(a.cos(), a.sin());
                painter.line_segment([c + d * 5.0 * s, c + d * 7.6 * s], Stroke::new(2.4 * s, color));
            }
            painter.circle_stroke(c, 5.0 * s, Stroke::new(2.0 * s, color));
            painter.circle_filled(c, 1.6 * s, color);
        }
        Icon::Network => {
            // Wi-Fi 扇形
            let base = c + vec2(0.0, 5.0 * s);
            painter.circle_filled(base, 1.6 * s, color);
            for rad in [5.0f32, 9.0] {
                arc(painter, base, rad * s, -std::f32::consts::FRAC_PI_2 - 0.75, -std::f32::consts::FRAC_PI_2 + 0.75, st);
            }
        }
        Icon::Speaker => {
            let body = vec![c + vec2(-6.0 * s, -2.5 * s), c + vec2(-3.0 * s, -2.5 * s), c + vec2(1.0 * s, -6.0 * s), c + vec2(1.0 * s, 6.0 * s), c + vec2(-3.0 * s, 2.5 * s), c + vec2(-6.0 * s, 2.5 * s)];
            painter.add(Shape::convex_polygon(body, color, Stroke::NONE));
            arc(painter, c + vec2(1.0 * s, 0.0), 4.0 * s, -0.8, 0.8, st);
            arc(painter, c + vec2(1.0 * s, 0.0), 7.0 * s, -0.8, 0.8, st);
        }
    }
}

fn arc(painter: &egui::Painter, c: egui::Pos2, r: f32, a0: f32, a1: f32, st: Stroke) {
    if st.width <= 0.0 {
        return;
    }
    let n = 16;
    let pts: Vec<_> = (0..=n).map(|i| {
        let a = a0 + (a1 - a0) * i as f32 / n as f32;
        c + vec2(a.cos(), a.sin()) * r
    }).collect();
    painter.line(pts, st);
}

/// 彩色圆角方块里的白色图标（侧边栏 / 分组标题用）。
pub fn icon_tile(ui: &mut Ui, icon: Icon, color: Color32, size: f32) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    paint_icon_tile(ui.painter(), r, icon, color);
    resp
}

pub fn paint_icon_tile(painter: &egui::Painter, r: Rect, icon: Icon, color: Color32) {
    painter.rect_filled(r, CornerRadius::same((r.width() * 0.24) as u8), color);
    paint_icon(painter, r.shrink(r.width() * 0.12), icon, Color32::WHITE);
}

/// 侧边栏条目：彩色图标 + 标题；选中时整行强调色。
pub fn sidebar_item(ui: &mut Ui, selected: bool, icon: Icon, color: Color32, title: &str, running: bool) -> bool {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(6), p.accent);
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::same(6), p.tertiary.gamma_multiply(0.35));
    }
    let tile = Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), vec2(20.0, 20.0));
    paint_icon_tile(painter, tile, icon, color);
    painter.text(
        pos2(tile.right() + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        FontId::proportional(13.0),
        if selected { Color32::WHITE } else { p.label },
    );
    if running {
        painter.circle_filled(pos2(rect.right() - 12.0, rect.center().y), 3.5, if selected { Color32::WHITE } else { p.green });
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// 行内的小按钮（如「刷新」）。
pub fn push_small(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Button::new(RichText::new(text).size(12.0)).corner_radius(CornerRadius::same(6)))
}

/// 可按下的小按钮（静音等）：按下时强调色。
pub fn toggle_button(ui: &mut Ui, on: &mut bool, text: &str) -> Response {
    let p = pal(ui);
    let mut b = egui::Button::new(RichText::new(text).size(12.0).color(if *on { Color32::WHITE } else { p.label }))
        .corner_radius(CornerRadius::same(6));
    if *on {
        b = b.fill(p.accent);
    }
    let mut r = ui.add(b);
    if r.clicked() {
        *on = !*on;
        r.mark_changed();
    }
    r
}

/// 滑条旁边的数值（等宽数字、固定宽度，拖动时不跳动）。
pub fn value_label(ui: &mut Ui, text: String) {
    let c = pal(ui).secondary;
    ui.add_sized([58.0, 18.0], egui::Label::new(RichText::new(text).size(12.0).color(c).monospace()));
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn full_chain_renders_cjk() {
        let defs = font_definitions();
        let mut f = egui::epaint::text::Fonts::new(Default::default(), defs);
        for fam in [FontFamily::Proportional, FontFamily::Name(SEMIBOLD.into())] {
            let g = f.with_pixels_per_point(2.0).layout_no_wrap("发送A".into(), FontId::new(13.0, fam.clone()), Color32::WHITE);
            for row in &g.rows {
                for gl in &row.row.glyphs {
                    assert!(gl.uv_rect.size.x > 0.0, "{fam:?} {:?} 没有字形", gl.chr);
                }
            }
        }
    }
}
