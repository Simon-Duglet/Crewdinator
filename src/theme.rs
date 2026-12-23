//! The app's look: its colours, fonts and icons, and the few widgets egui does not have in that style.

use bevy_egui::egui;
use egui::{Color32, CornerRadius, FontFamily, FontId, RichText, Sense, Stroke, TextStyle, vec2};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeState {
    Off,
    Starting,
    Working,
    Idle,
    /// By the user, until they send it a message.
    Paused,
    Done,
    Failed,
}

impl NodeState {
    /// The state's colour as sRGB bytes: the same hues on every theme, deeper on a light one so they stay readable.
    fn rgb(self, dark: bool) -> [u8; 3] {
        match (self, dark) {
            (NodeState::Off, true) => [115, 115, 115],
            (NodeState::Starting, true) => [58, 163, 255],
            (NodeState::Working | NodeState::Done, true) => [134, 203, 60],
            (NodeState::Idle, true) => [255, 158, 43],
            (NodeState::Paused, true) => [184, 148, 255],
            (NodeState::Failed, true) => [255, 92, 92],
            (NodeState::Off, false) => [138, 145, 160],
            (NodeState::Starting, false) => [38, 110, 222],
            (NodeState::Working | NodeState::Done, false) => [76, 125, 24],
            (NodeState::Idle, false) => [179, 102, 15],
            (NodeState::Paused, false) => [118, 72, 200],
            (NodeState::Failed, false) => [206, 48, 48],
        }
    }
}

/// An agent state's colour, readable on the current theme's panels.
pub fn state_color(ui: &egui::Ui, state: NodeState) -> Color32 {
    rgb(state.rgb(ui.visuals().dark_mode))
}

fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    /// The others are dark themes of 0.2 and older, which differed in the animation behind the agents. Saved under one of
    /// their names: a version that does not know the name reads the file as if there were no teams, and saves that.
    #[default]
    #[serde(rename = "Starfield", alias = "Fireflies", alias = "Dark")]
    Dark,
    /// Dark, with snow falling behind the panels.
    Snowfall,
    /// Crewdinator's own colours: the logo's gold and red-orange on warm charcoal.
    Ember,
    Daylight,
}

/// A theme's colours as sRGB bytes.
struct Palette {
    dark: bool,
    /// Behind everything, and in text fields.
    canvas: [u8; 3],
    /// The bars and cards on it.
    panel: [u8; 3],
    /// What stands out on a panel: the picked row, the user's own messages, code.
    raised: [u8; 3],
    text: [u8; 3],
    body: [u8; 3],
    weak: [u8; 3],
    /// Links, and the outline of the picked agent.
    accent: [u8; 3],
    /// The main button, the page being shown and selected text; white is readable on it.
    primary: [u8; 3],
    /// Between panels and rows.
    line: [u8; 3],
    /// Around buttons, fields and cards.
    stroke: [u8; 3],
}

impl Theme {
    pub const ALL: [Theme; 4] = [Theme::Dark, Theme::Snowfall, Theme::Ember, Theme::Daylight];

    pub fn label(self) -> &'static str {
        match self {
            Theme::Dark => "Dark",
            Theme::Snowfall => "Snowfall",
            Theme::Ember => "Ember",
            Theme::Daylight => "Daylight",
        }
    }

    fn palette(self) -> Palette {
        match self {
            Theme::Dark | Theme::Snowfall => Palette {
                dark: true,
                canvas: [20, 22, 29],
                panel: [32, 33, 40],
                raised: [42, 46, 57],
                text: [255, 255, 255],
                body: [217, 217, 217],
                weak: [153, 153, 153],
                accent: [58, 163, 255],
                primary: [0, 104, 195],
                line: [42, 46, 57],
                stroke: [77, 77, 77],
            },
            // Accents sampled from res/logo.png: gold #FC9109 and red-orange #FC5A13.
            Theme::Ember => Palette {
                dark: true,
                canvas: [18, 13, 11],
                panel: [29, 22, 18],
                raised: [48, 35, 28],
                text: [248, 238, 228],
                body: [218, 202, 188],
                weak: [165, 146, 130],
                accent: [252, 145, 9],
                primary: [184, 62, 10],
                line: [52, 38, 30],
                stroke: [92, 66, 52],
            },
            Theme::Daylight => Palette {
                dark: false,
                canvas: [240, 242, 246],
                panel: [255, 255, 255],
                raised: [228, 233, 241],
                text: [22, 26, 36],
                body: [52, 58, 72],
                weak: [98, 105, 121],
                accent: [32, 98, 200],
                primary: [0, 104, 195],
                line: [222, 226, 234],
                stroke: [190, 197, 209],
            },
        }
    }

    /// The colour behind all panels.
    pub fn canvas(self) -> Color32 {
        rgb(self.palette().canvas)
    }

    /// Gives the whole app this theme.
    pub fn apply(self, ctx: &egui::Context) {
        let visuals = self.visuals();
        let mode = if visuals.dark_mode { egui::Theme::Dark } else { egui::Theme::Light };
        ctx.set_visuals_of(mode, visuals);
        ctx.set_theme(mode);
    }

    /// egui's dark or light base, recoloured with the theme's palette.
    fn visuals(self) -> egui::Visuals {
        let p = self.palette();
        let mut v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        v.text_options.subpixel_binning = false;
        // The snow shows through the panels; what opens over them stays opaque. On the canvas this is the colour of Dark's
        // panels (the renderer blends in linear space, so it is not simply a part of it).
        v.panel_fill = if self == Theme::Snowfall { Color32::from_rgba_premultiplied(28, 29, 34, 153) } else { rgb(p.panel) };
        v.window_fill = rgb(p.panel);
        v.window_stroke = Stroke::new(1.0, rgb(p.stroke));
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = rgb(p.canvas);
        v.faint_bg_color = rgb(p.raised);
        v.code_bg_color = rgb(p.raised);
        v.hyperlink_color = rgb(p.accent);
        v.weak_text_color = Some(rgb(p.weak));
        v.error_fg_color = rgb(NodeState::Failed.rgb(p.dark));
        v.warn_fg_color = rgb(NodeState::Idle.rgb(p.dark));
        v.selection.bg_fill = rgb(p.primary);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.text_cursor.stroke.color = rgb(p.accent);
        let w = &mut v.widgets;
        for state in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            state.corner_radius = CornerRadius::same(6);
            state.expansion = 0.0;
            state.bg_fill = rgb(p.raised);
            state.weak_bg_fill = rgb(p.raised);
            state.bg_stroke = Stroke::new(1.0, rgb(p.weak));
            state.fg_stroke = Stroke::new(1.0, rgb(p.text));
        }
        w.noninteractive.bg_fill = rgb(p.panel);
        w.noninteractive.weak_bg_fill = rgb(p.panel);
        w.noninteractive.bg_stroke.color = rgb(p.line);
        w.noninteractive.fg_stroke.color = rgb(p.body);
        // Buttons are an outline until the pointer is on them.
        w.inactive.bg_fill = rgb(p.canvas);
        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
        w.inactive.bg_stroke.color = rgb(p.stroke);
        w.inactive.fg_stroke.color = rgb(p.body);
        v
    }
}

/// Snow over the whole of `ui`: the nearer a flake, the bigger, brighter and faster it is.
pub fn snow(ui: &egui::Ui) {
    let (rect, time) = (ui.max_rect(), ui.input(|i| i.time));
    let (width, height) = (f64::from(rect.width()), f64::from(rect.height()) + 8.0);
    for i in 0..(width * height / 6000.0) as u32 {
        let i = f64::from(i);
        // As good as random: with anything regular, the flakes line up after a while, as each has its own speed.
        let [across, down, near] = [12.9898, 78.233, 37.719].map(|seed: f64| (((i + 1.0) * seed).sin() * 43758.5453).rem_euclid(1.0));
        let x = across * width + 14.0 * (time * (0.4 + 0.5 * near) + i).sin();
        let y = (down * height + time * (18.0 + 42.0 * near)).rem_euclid(height) - 4.0;
        let at = rect.min + vec2(x as f32, y as f32);
        ui.painter().circle_filled(at, 1.0 + 1.6 * near as f32, Color32::from_white_alpha((60.0 + 130.0 * near) as u8));
    }
    ui.ctx().request_repaint();
}

const BOLD: &str = "bold";

/// The app's fonts and text sizes. Before the first theme is applied. Glyphs are snapped to whole pixels: at fractional
/// offsets (sub-pixel binning, egui's default) they are blurred.
pub fn set_up(ctx: &egui::Context) {
    ctx.set_fonts(font_definitions());
    ctx.all_styles_mut(|style| {
        style.visuals.text_options.subpixel_binning = false;
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Monospace, FontId::monospace(12.0)),
            (TextStyle::Heading, FontId::new(16.0, FontFamily::Name(BOLD.into()))),
        ]
        .into();
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.spacing.interact_size.y = 32.0;
        style.spacing.icon_width = 16.0;
        style.spacing.icon_spacing = 8.0;
        style.spacing.menu_margin = 8.into();
        style.spacing.window_margin = 16.into();
    });
}

pub fn font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    // Noto Sans and the emoji fonts lack common symbols that the UI and agents' messages use (← → ● ✕ ✗ ✘), which
    // drew as empty boxes. DejaVu Sans has them with proportional spacing; Hack, already loaded for code, comes last
    // for anything DejaVu lacks (its arrows fill a whole monospace cell, so the text after one seems to touch it).
    for (name, data) in [
        ("NotoSans", &include_bytes!("../res/fonts/NotoSans-Regular.ttf")[..]),
        ("NotoSans-Bold", include_bytes!("../res/fonts/NotoSans-Bold.ttf")),
        ("DejaVuSans", include_bytes!("../res/fonts/DejaVuSans.ttf")),
        ("FontAwesome", include_bytes!("../res/fonts/FontAwesome.ttf")),
    ] {
        fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_static(data)));
    }
    for family in fonts.families.values_mut() {
        for name in family.iter_mut().filter(|n| *n == "Ubuntu-Light") {
            *name = "NotoSans".into();
        }
    }
    fonts.font_data.remove("Ubuntu-Light");
    let regular = fonts.families.entry(FontFamily::Proportional).or_default();
    regular.extend(["DejaVuSans".into(), "FontAwesome".into(), "Hack".into()]);
    let bold = std::iter::once("NotoSans-Bold".into()).chain(regular.iter().cloned()).collect();
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold);
    fonts
}

/// Bold text; egui's own `strong` only changes the colour. Regular where the app's fonts are not loaded, as in most tests.
pub fn bold(ui: &egui::Ui, text: impl Into<String>) -> RichText {
    let family = FontFamily::Name(BOLD.into());
    let loaded = ui.fonts(|f| f.definitions().families.contains_key(&family));
    RichText::new(text).family(if loaded { family } else { FontFamily::Proportional }).color(ui.visuals().strong_text_color())
}

/// Font Awesome's icons, as text.
pub mod icon {
    pub const CHAT: &str = "\u{f0e0}";
    pub const USAGE: &str = "\u{f0e4}";
    pub const DESIGN: &str = "\u{f040}";
    pub const DELETE: &str = "\u{f014}";
    pub const UP: &str = "\u{f106}";
    pub const ROLES: &str = "\u{f2be}";
    pub const ACTIONS: &str = "\u{f120}";
    pub const ROUTINES: &str = "\u{f073}";
    pub const SECRETS: &str = "\u{f023}";
    pub const REMOTE: &str = "\u{f0c1}";
    pub const HISTORY: &str = "\u{f017}";
    pub const REFRESH: &str = "\u{f021}";
    pub const ADD: &str = "\u{f067}";
    pub const IMPORT: &str = "\u{f019}";
    /// These two are DejaVu Sans': thinner.
    pub const ATTACH: &str = "↥";
    pub const CHECK: &str = "✔";
    pub const STOP: &str = "\u{f04d}";
    pub const START: &str = "\u{f04b}";
    pub const PAUSE: &str = "\u{f04c}";
    pub const MESSAGE_ALL: &str = "\u{f0a1}";
    pub const CLOSED: &str = "\u{f105}";
    pub const OPEN: &str = "\u{f107}";
    pub const CLOSE: &str = "\u{f00d}";
    pub const LEFT: &str = "\u{f104}";
}

/// Small and weak: what a section or a value is about.
pub fn small(ui: &egui::Ui, text: impl Into<String>) -> RichText {
    RichText::new(text).size(12.0).color(ui.visuals().weak_text_color())
}

/// The heading of a group of rows.
pub fn caption(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let text = bold(ui, text).size(12.0).color(ui.visuals().weak_text_color());
    ui.label(text)
}

/// A square button that is only an icon.
pub fn icon_button(ui: &mut egui::Ui, icon: &str, name: &str) -> egui::Response {
    let button = egui::Button::new(RichText::new(icon).size(15.0)).frame_when_inactive(false).min_size(vec2(32.0, 32.0));
    let response = ui.add(button).on_hover_text(name);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
    response
}

/// A button without an outline, with an icon before its text.
pub fn quiet<'a>(icon: &'a str, text: &'a str) -> egui::Button<'a> {
    let icon = RichText::new(icon).size(15.0);
    if text.is_empty() { egui::Button::new(icon) } else { egui::Button::new((icon, text)) }.frame_when_inactive(false)
}

/// The button of what the user most likely wants next.
pub fn primary(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let fill = ui.visuals().selection.bg_fill;
    egui::Button::new(bold(ui, text).color(Color32::WHITE)).fill(fill).stroke(Stroke::new(1.0, fill))
}

/// The button of something that ends work.
pub fn danger(ui: &egui::Ui, icon: &str, text: &str) -> egui::Button<'static> {
    let red = ui.visuals().error_fg_color;
    let color = red.lerp_to_gamma(ui.visuals().strong_text_color(), 0.7);
    egui::Button::new((RichText::new(icon).size(11.0).color(color), bold(ui, text).color(color))).gap(8.0).stroke(Stroke::new(1.0, red))
}

/// A checkbox that is filled while it is on.
pub fn checkbox(ui: &mut egui::Ui, on: &mut bool, text: &str) -> egui::Response {
    // Not in a scope, which would keep it from going to the next line of a wrapped row.
    let style = ui.style().clone();
    let (fill, color) = (ui.visuals().selection.bg_fill, ui.visuals().text_color());
    let w = &mut ui.visuals_mut().widgets;
    for state in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active] {
        state.corner_radius = 3.into();
        if *on {
            state.bg_fill = fill;
            state.bg_stroke.color = fill;
            // The mark; the text would have this colour too.
            state.fg_stroke.color = Color32::WHITE;
        }
    }
    let response = ui.checkbox(on, RichText::new(text).color(color));
    ui.set_style(style);
    response
}

/// A rounded box around something that belongs together.
pub fn card(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::new().stroke(ui.visuals().widgets.inactive.bg_stroke).corner_radius(8.0).inner_margin(egui::Margin::symmetric(16, 12))
}

/// A thin bar, filled from the left up to `part` of it.
pub fn bar(ui: &mut egui::Ui, part: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
    ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.inactive.bg_stroke.color);
    if part > 0.0 {
        let width = (rect.width() * part.min(1.0)).max(4.0);
        ui.painter().rect_filled(egui::Rect::from_min_size(rect.min, vec2(width, 4.0)), 2.0, color);
    }
}

/// The dot that says how an agent is: a ring while it does nothing, two bars while it is paused, and it pulses while it
/// works.
pub fn dot(ui: &egui::Ui, center: egui::Pos2, state: NodeState) {
    match state {
        NodeState::Working => {
            let pulse = (0.5 + 0.5 * (ui.input(|i| i.time) * 4.0).sin()) as f32;
            ui.painter().circle_filled(center, 3.0 + 1.5 * pulse, state_color(ui, state).gamma_multiply(0.4 + 0.6 * pulse));
            ui.ctx().request_repaint();
        }
        NodeState::Off | NodeState::Idle => {
            ui.painter().circle_stroke(center, 3.0, Stroke::new(2.0, ui.visuals().weak_text_color()));
        }
        NodeState::Paused => {
            for x in [-2.5, 2.5] {
                ui.painter().vline(center.x + x, center.y - 4.5..=center.y + 4.5, Stroke::new(3.0, state_color(ui, state)));
            }
        }
        _ => {
            ui.painter().circle_filled(center, 4.0, state_color(ui, state));
        }
    }
}

/// `text` laid out in one line, cut at `width`.
pub fn one_line(ui: &egui::Ui, text: RichText, width: f32) -> std::sync::Arc<egui::Galley> {
    egui::WidgetText::from(text).into_galley(ui, Some(egui::TextWrapMode::Truncate), width, TextStyle::Body)
}

/// A row that can be picked, `text` with an icon before it and `end` at its right end.
pub fn nav(ui: &mut egui::Ui, icon: &str, text: &str, end: RichText, on: Option<Color32>) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, on.is_some(), text));
    let fill = on.or(response.hovered().then_some(ui.visuals().faint_bg_color));
    if let Some(fill) = fill {
        ui.painter().rect_filled(rect, 6.0, fill);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(rect, 6.0, Stroke::new(2.0, ui.visuals().hyperlink_color), egui::StrokeKind::Inside);
    }
    let color = if on.is_some() { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
    let color = if on == Some(ui.visuals().selection.bg_fill) { Color32::WHITE } else { color };
    let mut left = rect.left() + 12.0;
    if !icon.is_empty() {
        ui.painter().text(egui::pos2(left + 8.0, rect.center().y), egui::Align2::CENTER_CENTER, icon, FontId::proportional(16.0), color);
        left += 28.0;
    }
    let end = one_line(ui, end, rect.width() / 2.0);
    let right = rect.right() - 12.0 - end.size().x;
    let text = if on.is_some() { bold(ui, text) } else { RichText::new(text) };
    let text = one_line(ui, text.color(color), right - 8.0 - left);
    ui.painter().galley(egui::pos2(left, rect.center().y - text.size().y / 2.0), text, color);
    ui.painter().galley(egui::pos2(right, rect.center().y - end.size().y / 2.0), end, color);
    response
}

/// A button with an icon, whose text is left out where there is no room for it (not `wide`) and then in the hover. `look` changes
/// its looks.
pub fn tool(ui: &mut egui::Ui, icon: &'static str, text: &'static str, hover: &str, wide: bool, look: impl FnOnce(egui::Button<'static>) -> egui::Button<'static>) -> egui::Response {
    let button = quiet(icon, if wide { text } else { "" }).gap(8.0).stroke(Stroke::NONE).min_size(vec2(32.0, 32.0));
    let response = ui.add(look(button));
    if wide {
        return response.on_hover_text(hover);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), text));
    response.on_hover_text(format!("{text}\n{hover}"))
}

/// A line of text to type in, as high as a button.
pub fn field(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(egui::Margin::symmetric(10, 6))
}

/// `rows` lines of text to type in, or more, over the whole width.
pub fn area(text: &mut String, rows: usize) -> egui::TextEdit<'_> {
    egui::TextEdit::multiline(text).margin(egui::Margin::symmetric(10, 8)).desired_rows(rows).desired_width(f32::INFINITY)
}

/// A list that drops down, with `shown` picked.
pub fn combo(id: impl egui::AsIdSalt, shown: impl Into<egui::WidgetText>) -> egui::ComboBox {
    egui::ComboBox::from_id_salt(id).selected_text(shown).icon(|ui, rect, visuals, _| arrow(ui, rect, icon::OPEN, visuals.fg_stroke.color))
}

/// A title that a click folds away with what is under it.
pub fn fold(title: impl Into<egui::WidgetText>) -> egui::CollapsingHeader {
    egui::CollapsingHeader::new(title).icon(|ui, openness, response| arrow(ui, response.rect, if openness < 0.5 { icon::CLOSED } else { icon::OPEN }, ui.visuals().text_color()))
}

fn arrow(ui: &egui::Ui, rect: egui::Rect, icon: &str, color: Color32) {
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon, FontId::proportional(16.0), color);
}

/// `start`, and `end` at the right end of the same row, laid out first and from right to left.
pub fn split(ui: &mut egui::Ui, start: impl FnOnce(&mut egui::Ui), end: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            end(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), start);
        });
    });
}

/// Makes what follows in `ui` small, buttons included: the details of a card.
pub fn compact(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    style.override_text_style = Some(TextStyle::Small);
    style.spacing.button_padding = vec2(8.0, 3.0);
    style.spacing.interact_size.y = 24.0;
    style.spacing.item_spacing.y = 4.0;
}

/// A dialog over the window, `width` wide where there is room.
pub fn dialog<R>(ctx: &egui::Context, id: &'static str, width: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::ModalResponse<R> {
    let frame = egui::Frame::window(&ctx.global_style()).inner_margin(24);
    egui::Modal::new(id.into()).frame(frame).show(ctx, |ui| {
        ui.set_width(width.min(ctx.content_rect().width() - 80.0));
        ui.spacing_mut().item_spacing.y = 8.0;
        add(ui)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dark_themes_of_older_versions_are_the_dark_theme() {
        assert_eq!(serde_json::from_str::<Theme>("\"Snowfall\"").unwrap(), Theme::Snowfall);
        for old in ["Starfield", "Fireflies", "Dark"] {
            assert_eq!(serde_json::from_str::<Theme>(&format!("\"{old}\"")).unwrap(), Theme::Dark, "{old}");
        }
        assert_eq!(serde_json::from_str::<Theme>("\"Ember\"").unwrap(), Theme::Ember);
        // Older versions can read what is saved.
        for theme in Theme::ALL {
            let name = serde_json::to_string(&theme).unwrap();
            assert!(["\"Starfield\"", "\"Fireflies\"", "\"Snowfall\"", "\"Ember\"", "\"Daylight\""].contains(&name.as_str()), "{name}");
        }
    }

    #[test]
    fn the_icons_are_in_the_icon_font() {
        use skrifa::MetadataProvider;
        let defs = font_definitions();
        let font = skrifa::FontRef::new(defs.font_data["FontAwesome"].font.as_ref()).unwrap();
        for c in include_str!("theme.rs").split("\"\\u{").skip(1).filter_map(|s| u32::from_str_radix(s.split('}').next()?, 16).ok()) {
            assert!(font.charmap().map(c).is_some(), "{c:x}");
            // None of the fonts before it has something else there.
            let before = defs.families[&FontFamily::Proportional].iter().take_while(|n| *n != "FontAwesome");
            for name in before {
                let font = skrifa::FontRef::new(defs.font_data[name].font.as_ref()).unwrap();
                assert!(font.charmap().map(c).is_none(), "{c:x} is in {name}");
            }
        }
    }
}
