//! "Recommended models…" on the Roles page: a starting model and effort for each role, previewed against what the
//! installed Claude Code offers. Only the lead's settings and the roles' change, and only on Apply.
use crate::models::{self, Catalogue, Model};
use crate::team::{Member, Role, Team, TeamRole};
use crate::{EFFORTS, MODELS, Running, pick, theme, wrap_before_combo};
use bevy_egui::egui;
use std::sync::{Arc, OnceLock};

/// A model and an effort, as in the settings; empty = not set.
type Setting = (String, String);

const REVIEW: [&str; 2] = ["reviewer", "review"];
const TEST: [&str; 5] = ["qa", "tester", "test", "testing", "quality"];
/// Not "engineer": a "QA engineer" tests.
const DEVELOPER: [&str; 3] = ["developer", "dev", "programmer"];

/// Whether one of `words` is in the role's name.
fn has(role: &str, words: &[&str]) -> bool {
    role.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| words.contains(&w))
}

/// Whether a role with that name checks the work of others. A "Test automation developer" does not: it writes code.
pub fn verifies(role: &str) -> bool {
    !has(role, &DEVELOPER) && (has(role, &REVIEW) || has(role, &TEST))
}

/// The setting to start from for a role with these words in its name; None for a role to leave alone. The narrower
/// job wins: a "Lead reviewer" reviews.
fn recommended(name: &str) -> Option<Setting> {
    let has = |words: &[&str]| has(name, words);
    let developer = has(&DEVELOPER) || has(&["engineer"]);
    let (model, effort) = if has(&REVIEW) {
        ("opus", "high")
    } else if verifies(name) {
        ("sonnet", "medium")
    } else if has(&["documentation", "docs", "writer", "exploration", "explorer"]) {
        ("haiku", "medium")
    } else if has(&["lead"]) || developer && has(&["senior", "sr", "staff", "principal"]) {
        ("opus", "high")
    } else if developer {
        ("sonnet", "high")
    } else {
        return None;
    };
    Some((model.into(), effort.into()))
}

#[derive(Debug, PartialEq)]
enum Target {
    Lead,
    /// The team's role at this place in the list.
    Role(usize),
    /// A built-in role the team's agents use, which gets a role of its own in the team to hold the setting.
    Builtin(Role),
}

#[derive(Debug)]
struct Row {
    target: Target,
    name: String,
    from: Setting,
    /// The recommendation, until the user picks something else.
    to: Setting,
}

impl Row {
    fn changes(&self) -> bool {
        self.from != self.to
    }

    /// What an empty setting stands for.
    fn unset(&self) -> &'static str {
        if self.target == Target::Lead { "default" } else { "lead's" }
    }

    /// What is wrong with the setting on a Claude Code with these `models`, in a team that is otherwise as `after`.
    fn problem(&self, models: &[Model], after: &Team) -> Option<String> {
        let or_lead = |own: &str, lead: &str| if own.is_empty() { lead.to_string() } else { own.to_string() };
        let (model, effort) = (or_lead(&self.to.0, &after.lead_model), or_lead(&self.to.1, &after.lead_effort));
        models::problem(models, &model, &effort, self.to.1.is_empty())
    }
}

/// The lead and every role with a recommendation, also those that already follow it.
fn plan(team: &Team) -> Vec<Row> {
    let row = |target, name: &str, from: (&str, &str)| {
        let to = recommended(name)?;
        Some(Row { target, name: name.into(), from: (from.0.into(), from.1.into()), to })
    };
    let lead = row(Target::Lead, "Lead", (&team.lead_model, &team.lead_effort));
    let roles = team.roles.iter().enumerate().filter_map(|(i, r)| row(Target::Role(i), r.name.trim(), (&r.model, &r.effort)));
    let builtins = Role::ALL.into_iter().filter(|b| {
        let mut agents = team.members.iter().filter(|m| m.role_label() == b.label()).peekable();
        // An agent whose own role of that name was deleted has no prompt: the built-in one would become its prompt.
        let same_prompt = |m: &Member| m.role == *b || m.override_prompt;
        agents.peek().is_some_and(|m| team.role_of(m).is_none()) && agents.all(same_prompt)
    });
    lead.into_iter().chain(roles).chain(builtins.filter_map(|b| row(Target::Builtin(b), b.label(), ("", "")))).collect()
}

fn apply(team: &mut Team, rows: &[Row]) {
    for row in rows.iter().filter(|r| r.changes()) {
        let role = match row.target {
            Target::Lead => {
                (team.lead_model, team.lead_effort) = row.to.clone();
                continue;
            }
            Target::Role(i) => team.roles.get_mut(i),
            Target::Builtin(b) => {
                team.roles.push(TeamRole::builtin(b));
                team.roles.last_mut()
            }
        };
        if let Some(role) = role {
            (role.model, role.effort) = row.to.clone();
        }
    }
}

fn shown((model, effort): &Setting, unset: &str) -> String {
    let or = |v: &str| if v.is_empty() { unset.to_string() } else { v.to_string() };
    format!("{} model, {} effort", or(model), or(effort))
}

/// The dialog: what Apply would do to one team.
pub struct Preview {
    /// The team's id, so it never writes into another team.
    team: String,
    rows: Vec<Row>,
    /// Empty while Claude Code is being asked.
    catalogue: Arc<OnceLock<Catalogue>>,
}

impl Preview {
    /// Asks a running agent of the team that is on the default model, else the installed Claude Code.
    pub fn open(team: &Team, running: &Running) -> Self {
        let models = models::offered(&team.name, running);
        Self::with(team, if models.is_empty() { models::check(team.working_dir()) } else { Arc::new(OnceLock::from(Ok(models))) })
    }

    fn with(team: &Team, catalogue: Arc<OnceLock<Catalogue>>) -> Self {
        Self { team: team.id.clone(), rows: plan(team), catalogue }
    }

    /// False once it is done with.
    fn show(&mut self, ctx: &egui::Context, team: &mut Team) -> bool {
        let catalogue = self.catalogue.get();
        let models = catalogue.and_then(|c| c.as_ref().ok()).map(Vec::as_slice);
        let mut after = team.clone();
        apply(&mut after, &self.rows);
        let (mut accept, mut cancel) = (false, false);
        let response = theme::dialog(ctx, "presets", 520.0, |ui| {
            ui.label(theme::bold(ui, "Recommended models").size(16.0));
            ui.label("A starting point for each role; pick something else where it does not suit you. Roles that are not listed keep their settings.");
            match catalogue {
                None => _ = ui.weak("Checking what the installed Claude Code offers…"),
                Some(Err(e)) => _ = ui.colored_label(ui.visuals().warn_fg_color, format!("Could not check what the installed Claude Code offers: {e}. You can still apply these.")),
                Some(Ok(_)) => {}
            }
            ui.add_space(4.0);
            let mut blocked = false;
            // What the text above and below takes at most, in a narrow window.
            let rest = 340.0;
            let height = (ctx.content_rect().height() - rest).max(120.0);
            // At its height at once: by itself it grows to that a bit every frame.
            egui::ScrollArea::vertical().id_salt("preset_rows").max_height(height).min_scrolled_height(height).show(ui, |ui| {
                for (i, row) in self.rows.iter_mut().enumerate() {
                    let problem = models.and_then(|m| row.problem(m, &after));
                    blocked |= row.changes() && problem.is_some();
                    row_ui(ui, i, row, models, &after, problem);
                }
                agents_ui(ui, team, &after, models);
            });
            ui.label(theme::small(ui, "Models and efforts picked for an agent in Design stay, and so do all prompts, summaries and MCP servers."));
            ui.add_space(8.0);
            let start = |ui: &mut egui::Ui| {
                if blocked {
                    ui.add(egui::Label::new(theme::small(ui, "First pick another setting where marked.")).wrap());
                }
            };
            theme::split(ui, start, |ui| {
                let ready = catalogue.is_some() && !blocked && self.rows.iter().any(Row::changes);
                accept = ui.add_enabled(ready, theme::primary(ui, "Apply")).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if accept {
            apply(team, &self.rows);
        }
        !(accept || cancel || response.should_close())
    }
}

fn row_ui(ui: &mut egui::Ui, i: usize, row: &mut Row, models: Option<&[Model]>, after: &Team, problem: Option<String>) {
    let unset = row.unset();
    theme::card(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::bold(ui, &row.name));
        let from = shown(&row.from, unset);
        ui.label(if row.changes() { format!("{from} → {}", shown(&row.to, unset)) } else { format!("{from}, no change") });
        if row.changes() && matches!(row.target, Target::Builtin(_)) {
            ui.label(theme::small(ui, "Adds this built-in role to the Roles page, with the same prompt and summary."));
        }
        // The current setting stays on offer, so a role can be left as it is.
        let from = row.from.clone();
        let offered = |from: &str, all: Vec<&str>| {
            let mut options = vec![String::new()];
            options.extend(all.into_iter().filter(|o| !o.is_empty()).map(String::from));
            if !options.iter().any(|o| o == from) {
                options.push(from.into());
            }
            options
        };
        let model = if row.to.0.is_empty() && row.target != Target::Lead { &after.lead_model } else { &row.to.0 };
        let efforts = models.and_then(|m| models::efforts(m, model)).map_or(EFFORTS.to_vec(), |l| l.iter().map(String::as_str).collect());
        let efforts = offered(&from.1, efforts);
        // No full ids: a lead in a terminal starts its team with the Agent tool, which only takes the short names.
        let names = MODELS.into_iter().filter(|name| models.is_none_or(|m| models::efforts(m, name).is_some())).collect();
        let names = offered(&from.0, names);
        ui.horizontal_wrapped(|ui| {
            for (label, value, options) in [("Model", &mut row.to.0, names), ("Effort", &mut row.to.1, efforts)] {
                wrap_before_combo(ui, label, if value.is_empty() { unset } else { value });
                ui.label(label);
                pick(ui, ("preset", label, i), value, &options.iter().map(String::as_str).collect::<Vec<_>>(), unset);
            }
        });
        if let Some(problem) = problem {
            ui.colored_label(ui.visuals().warn_fg_color, problem);
        }
    });
}

/// The agents Apply makes run differently, those that only follow the lead included, and what does not go with a
/// setting that has no row: an agent's own pick, or that of a role that is not listed.
fn agents_ui(ui: &mut egui::Ui, team: &Team, after: &Team, models: Option<&[Model]>) {
    let runs = |t: &Team, m: &Member| (t.model_of(m), t.effort_of(m));
    let changed: Vec<&Member> = team.members.iter().filter(|m| runs(team, m) != runs(after, m)).collect();
    if changed.is_empty() {
        return;
    }
    let list: Vec<String> = changed.iter().map(|m| format!("{} ({})", m.name.trim(), shown(&runs(after, m), "default"))).collect();
    ui.label(format!("Agents that change, from their next start: {}.", list.join(", ")));
    for m in changed {
        let (whose, inherited) = if !m.model.is_empty() || !m.effort.is_empty() {
            ("its own pick in Design", m.effort.is_empty())
        } else if let Some(r) = after.role_of(m)
            && recommended(&r.name).is_none()
            && (!r.model.is_empty() || !r.effort.is_empty())
        {
            ("its role's setting", r.effort.is_empty())
        } else {
            continue;
        };
        let (model, effort) = runs(after, m);
        if let Some(problem) = models.and_then(|l| models::problem(l, &model, &effort, inherited)) {
            ui.colored_label(ui.visuals().warn_fg_color, format!("{}, with {whose}: {problem}", m.name.trim()));
        }
    }
}

/// Shows the preview while it is open.
pub fn dialog(ctx: &egui::Context, open: &mut Option<Preview>, teams: &mut [Team]) {
    let Some(preview) = open else { return };
    let team = teams.iter_mut().find(|t| t.id == preview.team);
    if !team.is_some_and(|t| preview.show(ctx, t)) {
        *open = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Agent;

    fn set(model: &str, effort: &str) -> Setting {
        (model.into(), effort.into())
    }

    fn models() -> Vec<Model> {
        models::listed(&models::tests::answer()).unwrap()
    }

    fn with(team: &Team, catalogue: Option<Catalogue>) -> Preview {
        Preview::with(team, Arc::new(catalogue.map_or_else(OnceLock::new, OnceLock::from)))
    }

    /// Roles of its own with prompts, summaries and MCP picks, and agents with and without picks of their own.
    fn team() -> Team {
        let mut team = Team::new("T");
        let role = |name: &str| TeamRole { summary: format!("{name} summary"), mcp_servers: Some(vec![format!("{name} server")]), ..TeamRole::new(name, &format!("{name} prompt")) };
        team.roles = ["Senior developer", "Documentation writer", "Designer", "Reviewer"].map(role).into();
        (team.roles[3].model, team.roles[3].effort) = set("opus", "high");
        team.members = vec![Member::new("Dev", Role::Developer), Member::new("Tess", Role::Qa), Member::new("Rob", Role::Reviewer)];
        let custom = |name: &str, role: &str| Member { team_role: role.into(), ..Member::new(name, Role::Custom) };
        team.members.push(custom("Sam", "Senior developer"));
        team.members.push(custom("Dora", "Designer"));
        team.members.push(Member { model: "haiku".into(), effort: "low".into(), ..Member::new("Own", Role::Developer) });
        team.members.push(Member { override_prompt: true, instructions: "My prompt".into(), summary: "Mine".into(), effort: "xhigh".into(), ..Member::new("Tom", Role::Qa) });
        team
    }

    #[test]
    fn roles_are_known_by_the_words_in_their_name() {
        for (names, want) in [
            (&["Lead", "Tech lead", "Senior developer", "Sr. Dev", "Staff engineer", "Lead developer", "Reviewer", "Code review", "Lead reviewer"][..], Some(set("opus", "high"))),
            (&["Developer", "backend dev", "Software Engineer", "QA developer"][..], Some(set("sonnet", "high"))),
            (&["QA", "Tester", "QA lead", "Test-engineer"][..], Some(set("sonnet", "medium"))),
            (&["Documentation", "Documentation writer", "Developer docs", "Repository exploration", "Code explorer"][..], Some(set("haiku", "medium"))),
            (&["", "Custom", "Designer", "Leader", "Devops", "Senior designer", "Contest"][..], None),
        ] {
            for name in names {
                assert_eq!(recommended(name), want, "{name}");
            }
        }
    }

    #[test]
    fn a_developer_of_tests_does_not_check_the_work_of_others() {
        assert!(["QA", "Tester", "QA engineer", "Code review", "Lead reviewer"].iter().all(|r| verifies(r)));
        assert!(!["Developer", "Test automation developer", "QA dev", "Designer", ""].iter().any(|r| verifies(r)));
    }

    #[test]
    fn the_plan_is_exactly_what_apply_changes() {
        let mut team = team();
        let rows = plan(&team);
        let changes: Vec<(&str, String)> = rows.iter().filter(|r| r.changes()).map(|r| (r.name.as_str(), shown(&r.to, "-"))).collect();
        let want = [("Lead", "opus model, high effort"), ("Senior developer", "opus model, high effort"), ("Documentation writer", "haiku model, medium effort"), ("Developer", "sonnet model, high effort"), ("QA", "sonnet model, medium effort")];
        assert_eq!(changes, want.map(|(n, s)| (n, s.to_string())));
        // The reviewer already has it; the designer matches nothing.
        assert_eq!(rows.iter().filter(|r| !r.changes()).map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Reviewer"]);

        let before = team.clone();
        apply(&mut team, &rows);
        // Undoing the listed changes gives the old team back, so there were no others.
        let mut undone = team.clone();
        (undone.lead_model, undone.lead_effort) = rows[0].from.clone();
        for row in rows.iter().filter(|r| r.changes() && r.target != Target::Lead) {
            let role = undone.roles.iter_mut().find(|r| r.name == row.name).unwrap();
            assert_eq!((&role.model, &role.effort), (&row.to.0, &row.to.1));
            (role.model, role.effort) = row.from.clone();
        }
        assert_eq!(undone.roles.split_off(before.roles.len()).iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Developer", "QA"]);
        assert_eq!(serde_json::to_string(&undone).unwrap(), serde_json::to_string(&before).unwrap());
        // Once applied, there is nothing left to change.
        assert!(!plan(&team).iter().any(Row::changes));
    }

    #[test]
    fn prompts_picks_and_precedence_survive_apply() {
        let mut team = team();
        let before = team.clone();
        let rows = plan(&team);
        apply(&mut team, &rows);
        for (old, new) in before.members.iter().zip(&team.members) {
            assert_eq!((new.prompt(&team.roles), new.role_summary(&team.roles)), (old.prompt(&before.roles), old.role_summary(&before.roles)), "{}", new.name);
            assert_eq!(team.role_of(new).and_then(|r| r.mcp_servers.clone()), before.role_of(old).and_then(|r| r.mcp_servers.clone()), "{}", new.name);
        }
        let runs = |team: &Team, name: &str| {
            let m = team.members.iter().find(|m| m.name == name).unwrap();
            (team.model_of(m), team.effort_of(m))
        };
        // Its own pick, then its role's, then the lead's; Tom picked only an effort.
        assert_eq!(runs(&team, "Own"), set("haiku", "low"));
        assert_eq!(runs(&team, "Tom"), set("sonnet", "xhigh"));
        assert_eq!(runs(&team, "Dev"), set("sonnet", "high"));
        assert_eq!(runs(&team, "Tess"), set("sonnet", "medium"));
        assert_eq!(runs(&team, "Dora"), set("opus", "high"));
        (team.lead_model, team.lead_effort) = set("", "");
        assert_eq!(runs(&team, "Dora"), set("", ""));
    }

    #[test]
    fn a_built_in_role_is_only_added_for_agents_it_does_not_change_otherwise() {
        let mut team = Team::new("T");
        let names = |team: &Team| plan(team).iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&team), ["Lead"]);
        team.members = vec![Member::new("Tess", Role::Qa), Member::new("C", Role::Custom)];
        assert_eq!(names(&team), ["Lead", "QA"]);
        // Its role "QA" was deleted, so it has no prompt; a new role of that name would give it one.
        team.members.push(Member { team_role: "QA".into(), ..Member::new("Left", Role::Custom) });
        assert_eq!(names(&team), ["Lead"]);
        // A row set back to what it was adds no role either.
        team.members.pop();
        let mut rows = plan(&team);
        rows[1].to = rows[1].from.clone();
        apply(&mut team, &rows);
        assert!(team.roles.is_empty());
    }

    #[test]
    fn a_running_agent_of_the_team_says_what_is_on_offer() {
        let team = team();
        let agent = Agent::fake(4_000_801, "Dev-ab12");
        agent.replay(Some(&models::tests::answer().to_string()));
        let running = Running::from([(("T".to_string(), "Dev".to_string()), agent)]);
        assert_eq!(Preview::open(&team, &running).catalogue.get(), Some(&Ok(models())));
    }

    /// Draws the dialog and returns every text with its place, and the places of the controls.
    fn frame(ctx: &egui::Context, size: egui::Vec2, open: &mut Option<Preview>, team: &mut Team, events: Vec<egui::Event>) -> (Vec<(String, egui::Rect)>, Vec<egui::Rect>) {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)), events, ..Default::default() };
        let output = ctx.run_ui(input, |ui| dialog(ui.ctx(), open, std::slice::from_mut(team)));
        let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some((t.galley.text().to_string(), t.visual_bounding_rect())) } else { None });
        let texts = texts.collect();
        output.drop_without_applying_deltas();
        let controls = ctx.viewport(|v| v.prev_pass.widgets.layers().flat_map(|(_, w)| w).filter(|w| w.sense.senses_click() && w.rect.size() != size).map(|w| w.rect).collect());
        (texts, controls)
    }

    const WIDE: egui::Vec2 = egui::vec2(1440.0, 900.0);

    /// The dialog's text once laid out, in a window high enough for all of it.
    fn text(open: &mut Option<Preview>, team: &mut Team) -> String {
        let ctx = egui::Context::default();
        // The scroll area grows to its rows over the first frames.
        (0..4).for_each(|_| _ = frame(&ctx, WIDE * 2.0, open, team, vec![]));
        frame(&ctx, WIDE * 2.0, open, team, vec![]).0.into_iter().map(|(t, _)| t + "\n").collect()
    }

    /// Clicks Apply and returns whether that closed the dialog.
    fn click_apply(open: &mut Option<Preview>, team: &mut Team) -> bool {
        let ctx = egui::Context::default();
        frame(&ctx, WIDE, open, team, vec![]);
        let (texts, _) = frame(&ctx, WIDE, open, team, vec![]);
        let pos = texts.iter().find(|(t, _)| t == "Apply").expect("an Apply button").1.center();
        for pressed in [true, false] {
            let button = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(&ctx, WIDE, open, team, vec![egui::Event::PointerMoved(pos), button]);
        }
        open.is_none()
    }

    #[test]
    fn the_dialog_shows_the_changes_and_applies_them_on_apply_only() {
        let mut team = team();
        let before = serde_json::to_string(&team).unwrap();
        let mut open = Some(with(&team, Some(Ok(models()))));
        let shown = text(&mut open, &mut team);
        assert!(shown.contains("default model, default effort → opus model, high effort"), "{shown}");
        assert!(shown.contains("lead's model, lead's effort → haiku model, medium effort"), "{shown}");
        assert!(shown.contains("opus model, high effort, no change"), "{shown}");
        // Dora follows the lead; Own has picks of its own.
        assert!(shown.contains("Dora (opus model, high effort)") && !shown.contains("Own ("), "{shown}");
        assert_eq!(serde_json::to_string(&team).unwrap(), before);
        assert!(click_apply(&mut open, &mut team));
        assert_eq!((team.lead_model.as_str(), team.lead_effort.as_str(), team.roles.len()), ("opus", "high", 6));
    }

    #[test]
    fn what_is_not_on_offer_is_marked_until_another_setting_is_picked() {
        let mut team = team();
        // No Haiku but 4.5, which takes no effort level; the only Sonnet has no xhigh.
        let mut models = models();
        models.retain(|m| m.name != "haiku");
        models.iter_mut().find(|m| m.name == "sonnet").unwrap().efforts.retain(|e| e != "xhigh");
        let mut open = Some(with(&team, Some(Ok(models))));
        let shown = text(&mut open, &mut team);
        assert!(shown.contains("does not offer haiku") && shown.contains("First pick another setting"), "{shown}");
        // Tom's own effort does not go with the model his role gets; that is his pick to change.
        assert!(shown.contains("Tom, with its own pick in Design: sonnet does not take xhigh effort"), "{shown}");
        let before = serde_json::to_string(&team).unwrap();
        assert!(!click_apply(&mut open, &mut team));
        assert_eq!(serde_json::to_string(&team).unwrap(), before);

        let writer = |open: &mut Option<Preview>, to: Setting| open.as_mut().unwrap().rows.iter_mut().find(|r| r.name == "Documentation writer").unwrap().to = to;
        writer(&mut open, set("sonnet", "xhigh"));
        assert!(text(&mut open, &mut team).contains("First pick another setting"));
        assert!(!click_apply(&mut open, &mut team));
        writer(&mut open, set("sonnet", "medium"));
        assert!(!text(&mut open, &mut team).contains("First pick another setting"));
        assert!(click_apply(&mut open, &mut team));
        assert_eq!((team.roles[1].model.as_str(), team.roles[1].effort.as_str()), ("sonnet", "medium"));
    }

    #[test]
    fn what_a_role_without_a_row_gets_from_the_lead_is_checked_too() {
        let mut team = team();
        // Both roles only set an effort; the designer's has no row.
        (team.roles[0].effort, team.roles[2].effort) = ("xhigh".into(), "xhigh".into());
        let mut models = models();
        models.iter_mut().find(|m| m.name == "sonnet").unwrap().efforts.retain(|e| e != "xhigh");
        let mut open = Some(with(&team, Some(Ok(models))));
        let rows = &mut open.as_mut().unwrap().rows;
        rows[1].to = rows[1].from.clone();
        assert!(!text(&mut open, &mut team).contains("its role's setting"));
        open.as_mut().unwrap().rows[0].to = set("sonnet", "medium");
        let shown = text(&mut open, &mut team);
        assert!(shown.contains("Dora, with its role's setting: sonnet does not take xhigh effort"), "{shown}");
        // The senior developer's row says it for Sam.
        assert!(shown.contains("\nsonnet does not take xhigh effort") && !shown.contains("Sam, with"), "{shown}");
    }

    #[test]
    fn a_full_id_of_a_listed_model_can_stay() {
        let mut team = team();
        team.lead_model = "claude-sonnet-5-6".into();
        let mut open = Some(with(&team, Some(Ok(models()))));
        open.as_mut().unwrap().rows[0].to = set("claude-sonnet-5-6", "high");
        let shown = text(&mut open, &mut team);
        assert!(!shown.contains("does not offer"), "{shown}");
        assert!(click_apply(&mut open, &mut team));
        assert_eq!((team.lead_model.as_str(), team.lead_effort.as_str()), ("claude-sonnet-5-6", "high"));
    }

    #[test]
    fn the_pickers_offer_the_short_names_claude_code_does_and_the_current_setting() {
        let mut team = Team::new("T");
        team.lead_model = "opusplan".into();
        let mut models = models();
        models.retain(|m| m.name != "haiku");
        let mut open = Some(with(&team, Some(Ok(models))));
        let ctx = egui::Context::default();
        frame(&ctx, WIDE, &mut open, &mut team, vec![]);
        let (closed, _) = frame(&ctx, WIDE, &mut open, &mut team, vec![]);
        let pos = closed.iter().filter(|(t, _)| t == "opus").next_back().expect("the model picker").1.center();
        for pressed in [true, false] {
            let button = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(&ctx, WIDE, &mut open, &mut team, vec![egui::Event::PointerMoved(pos), button]);
        }
        frame(&ctx, WIDE, &mut open, &mut team, vec![]);
        let (texts, _) = frame(&ctx, WIDE, &mut open, &mut team, vec![]);
        let mut offered: Vec<&str> = texts.iter().map(|(t, _)| t.as_str()).filter(|t| !closed.iter().any(|(c, _)| c == t)).collect();
        offered.sort_unstable();
        assert_eq!(offered, ["default", "opusplan", "sonnet"]);
    }

    #[test]
    fn an_unknown_catalogue_blocks_nothing() {
        let mut team = team();
        let mut open = Some(with(&team, None));
        assert!(text(&mut open, &mut team).contains("Checking"));
        // Apply waits for the answer, which always comes: a timeout is one too.
        assert!(!click_apply(&mut open, &mut team));
        let mut open = Some(with(&team, Some(Err("it did not answer within 15 s".into()))));
        let shown = text(&mut open, &mut team);
        assert!(shown.contains("Could not check") && shown.contains("within 15 s") && !shown.contains("does not offer"), "{shown}");
        assert!(click_apply(&mut open, &mut team));
        assert_eq!((team.lead_model.as_str(), team.roles[1].model.as_str()), ("opus", "haiku"));
    }

    #[test]
    fn the_dialog_fits_a_narrow_panel() {
        let mut team = team();
        team.roles[1].name = "Documentation writer for the whole of the product and its website".into();
        let mut models = models();
        models.retain(|m| m.name != "haiku");
        // Two narrow windows, and one of the size that the app opens with.
        for size in [egui::vec2(470.0, 700.0), egui::vec2(340.0, 480.0), WIDE] {
            for catalogue in [None, Some(Ok(models.clone())), Some(Err("claude did not start: No such file or directory (os error 2)".into()))] {
                let ctx = egui::Context::default();
                let mut open = Some(with(&team, catalogue));
                // As wide as a model's name gets.
                open.as_mut().unwrap().rows[1].to = set("claude-haiku-4-5-20251001", "medium");
                for _ in 0..3 {
                    frame(&ctx, size, &mut open, &mut team, vec![]);
                }
                let (texts, controls) = frame(&ctx, size, &mut open, &mut team, vec![]);
                assert!(controls.len() > 5, "{} controls", controls.len());
                for (what, r) in texts.iter().map(|(t, r)| (t.as_str(), r)).chain(controls.iter().map(|r| ("a control", r))) {
                    assert!(r.left() >= 0.0 && r.right() <= size.x + 0.5, "{what} is at {r} on a width of {}", size.x);
                }
                // The rows scroll; the buttons below them stay on screen.
                let apply = texts.iter().find(|(t, _)| t == "Apply").expect("an Apply button").1;
                assert!(apply.bottom() < size.y, "Apply is at {apply}");
            }
        }
    }
}
