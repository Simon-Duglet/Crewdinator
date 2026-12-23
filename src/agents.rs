//! The list of the selected team's agents, with the teams on other machines under it.

use crate::runner::Thumbnail;
use crate::theme::{self, NodeState};
use bevy_egui::egui;
use egui::{Color32, Rect, RichText, Sense, Stroke, pos2, vec2};
use std::sync::Arc;

pub struct Row {
    /// The agent's name, or remote_view's key of one on another machine: what chats and clicks refer to.
    pub key: String,
    pub title: String,
    /// Empty for a lead.
    pub role: String,
    pub state: NodeState,
    /// The task it is on, as (id, subject).
    pub task: Option<(String, String)>,
    /// The last tool it ran, where that is known.
    pub activity: String,
    /// The agent's nested desktop, while it has one.
    pub thumbnail: Option<Arc<Thumbnail>>,
}

/// A team on another machine, lead first.
pub struct Group {
    pub title: String,
    /// How the link is.
    pub subtitle: String,
    pub rows: Vec<Row>,
}

impl Row {
    /// The line under the agent's name.
    fn status(&self) -> String {
        let doing = match (self.state, &self.task) {
            (NodeState::Working, Some((id, _))) => return format!("Working on #{id}"),
            (NodeState::Working, None) => return "Working".into(),
            (NodeState::Off, _) => "off",
            (NodeState::Starting, _) => "starting",
            (NodeState::Idle, _) => "idle",
            (NodeState::Paused, _) => "paused",
            (NodeState::Done, _) => "done",
            (NodeState::Failed, _) => "stopped",
        };
        match &self.task {
            _ if self.role.is_empty() => doing[..1].to_uppercase() + &doing[1..],
            Some((id, _)) if self.state != NodeState::Off => format!("{} · {doing}, on #{id}", self.role),
            _ => format!("{} · {doing}", self.role),
        }
    }
}

/// Draws the agents and returns the one that was clicked. `menu` fills the right-click menu of an agent, or of the space
/// below them.
pub fn list(ui: &mut egui::Ui, rows: &[Row], groups: &[Group], selected: &str, mut menu: impl FnMut(&mut egui::Ui, Option<&str>)) -> Option<String> {
    let mut clicked = None;
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(theme::bold(ui, "Agents"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            let working = rows.iter().filter(|r| r.state == NodeState::Working).count();
            ui.add(egui::Label::new(theme::small(ui, format!("{working} of {} working", rows.len()))).truncate());
        });
    });
    egui::ScrollArea::vertical().id_salt("agents").auto_shrink(false).show(ui, |ui| {
        team(ui, rows, selected, &mut clicked, &mut menu);
        for group in groups {
            ui.add_space(8.0);
            ui.separator();
            ui.add(egui::Label::new(theme::bold(ui, &group.title)).truncate());
            ui.add(egui::Label::new(theme::small(ui, &group.subtitle)).wrap());
            team(ui, &group.rows, selected, &mut clicked, &mut menu);
        }
        let below = ui.available_size_before_wrap().max(vec2(0.0, 48.0));
        ui.allocate_response(below, Sense::click()).context_menu(|ui| menu(ui, None));
    });
    clicked
}

/// A lead, and its agents on a line that hangs from it.
fn team(ui: &mut egui::Ui, rows: &[Row], selected: &str, clicked: &mut Option<String>, menu: &mut impl FnMut(&mut egui::Ui, Option<&str>)) {
    let Some((lead, members)) = rows.split_first() else { return };
    let mut show = |ui: &mut egui::Ui, r: &Row| {
        let response = row(ui, r, r.key == selected);
        if response.clicked() {
            *clicked = Some(r.key.clone());
        }
        response.context_menu(|ui| menu(ui, Some(&r.key)));
    };
    show(ui, lead);
    let line = ui.visuals().widgets.inactive.bg_stroke;
    let inside = Rect::from_min_max(ui.cursor().min + vec2(24.0, 0.0), ui.max_rect().right_bottom());
    let end = ui.scope_builder(egui::UiBuilder::new().max_rect(inside), |ui| members.iter().for_each(|m| show(ui, m))).response.rect;
    if !members.is_empty() {
        ui.painter().vline(end.left() - 8.5, end.y_range(), line);
    }
}

fn row(ui: &mut egui::Ui, r: &Row, on: bool) -> egui::Response {
    let width = ui.available_width();
    let text_width = width - 28.0 - 12.0;
    let title = theme::one_line(ui, theme::bold(ui, &r.title), text_width);
    let color = match r.state {
        NodeState::Off | NodeState::Idle => ui.visuals().weak_text_color(),
        state => theme::state_color(ui, state),
    };
    let status = theme::one_line(ui, RichText::new(r.status()).size(12.0).color(color), text_width);
    let lines = title.size().y + status.size().y;
    let picture = r.thumbnail.as_ref().map(|t| vec2(text_width, text_width * t.height as f32 / t.width.max(1) as f32));
    let top = (lines + 8.0).max(48.0);
    let height = top + picture.map_or(0.0, |p| p.y + 8.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, on, format!("{}: {}", r.title, r.status())));
    if ui.is_rect_visible(rect) {
        if on || response.hovered() {
            ui.painter().rect_filled(rect, 6.0, ui.visuals().faint_bg_color);
        }
        if on || response.has_focus() {
            ui.painter().rect_stroke(rect, 6.0, Stroke::new(2.0, ui.visuals().hyperlink_color), egui::StrokeKind::Inside);
        }
        theme::dot(ui, pos2(rect.left() + 12.0, rect.top() + top / 2.0), r.state);
        let at = pos2(rect.left() + 28.0, rect.top() + (top - lines) / 2.0);
        let below = at + vec2(0.0, title.size().y);
        ui.painter().galley(at, title, color);
        ui.painter().galley(below, status, color);
        if let (Some(size), Some(thumbnail)) = (picture, &r.thumbnail) {
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().image(texture(ui, &r.key, thumbnail), Rect::from_min_size(pos2(at.x, rect.top() + top), size), uv, Color32::WHITE);
        }
    }
    // What does not fit in the row.
    response.on_hover_ui(|ui| {
        ui.label(theme::bold(ui, &r.title));
        ui.label(if r.role.is_empty() || r.status().starts_with(&r.role) { r.status() } else { format!("{} · {}", r.role, r.status()) });
        if let Some((id, subject)) = &r.task {
            ui.label(format!("#{id} {subject}"));
        }
        if !r.activity.is_empty() {
            ui.label(&r.activity);
        }
        if let Some(t) = &r.thumbnail {
            ui.image((texture(ui, &r.key, t), vec2(t.width as f32, t.height as f32)));
        }
    })
}

/// The agent's desktop as a texture, uploaded again only for a new snapshot.
fn texture(ui: &egui::Ui, key: &str, thumbnail: &Arc<Thumbnail>) -> egui::TextureId {
    let id = egui::Id::new(("thumbnail", key));
    let last = ui.data(|d| d.get_temp::<(Arc<Thumbnail>, egui::TextureHandle)>(id));
    let texture = match last {
        Some((shown, texture)) if Arc::ptr_eq(&shown, thumbnail) => texture,
        _ => {
            let image = egui::ColorImage::from_rgba_unmultiplied([thumbnail.width as usize, thumbnail.height as usize], &thumbnail.rgba);
            let texture = ui.ctx().load_texture(key, image, egui::TextureOptions::LINEAR);
            ui.data_mut(|d| d.insert_temp(id, (thumbnail.clone(), texture.clone())));
            texture
        }
    };
    texture.id()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str, role: &str, state: NodeState, task: Option<&str>) -> Row {
        Row { key: name.into(), title: name.into(), role: role.into(), state, task: task.map(|id| (id.into(), "Fix login".into())), activity: String::new(), thumbnail: None }
    }

    #[test]
    fn a_row_says_how_the_agent_is_and_what_it_is_on() {
        let status = |role: &str, state, task| agent("A", role, state, task).status();
        assert_eq!(status("", NodeState::Idle, None), "Idle");
        assert_eq!(status("", NodeState::Off, None), "Off");
        assert_eq!(status("Developer", NodeState::Working, Some("8")), "Working on #8");
        assert_eq!(status("Developer", NodeState::Working, None), "Working");
        assert_eq!(status("QA", NodeState::Idle, None), "QA · idle");
        assert_eq!(status("QA", NodeState::Idle, Some("8")), "QA · idle, on #8");
        assert_eq!(status("", NodeState::Paused, None), "Paused");
        assert_eq!(status("QA", NodeState::Paused, Some("8")), "QA · paused, on #8");
        assert_eq!(status("QA", NodeState::Failed, None), "QA · stopped");
        assert_eq!(status("QA", NodeState::Off, Some("8")), "QA · off");
    }

    #[test]
    fn a_click_picks_an_agent_here_or_on_another_machine() {
        let rows = [agent("T-lead", "", NodeState::Idle, None), agent("Dev", "Developer", NodeState::Working, Some("8"))];
        let groups = [Group { title: "Win team on PC".into(), subtitle: "connected, 0 of 1 busy".into(), rows: vec![agent("Far", "", NodeState::Idle, None)] }];
        for name in ["T-lead", "Dev", "Far"] {
            let mut clicked = None;
            crate::worktree::tests::draw(&egui::Context::default(), 208.0, Some(name), |ui| {
                clicked = list(ui, &rows, &groups, "Dev", |_, _| {}).or(clicked.take());
            });
            assert_eq!(clicked.as_deref(), Some(name));
        }
    }
}
