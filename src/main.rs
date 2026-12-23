// No console window behind the app on Windows. `crewloom session-start` still prints to the hook's pipe.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod attach;
mod chat_log;
mod handoff;
mod history;
mod ledger;
mod links;
mod live;
mod markdown;
mod mcp;
mod models;
mod os;
mod presets;
mod prompt;
mod queue_mcp;
mod remote;
mod remote_view;
mod runner;
mod scene;
mod secrets;
mod sessions;
mod setup;
mod tasks;
mod team;
mod usage;
mod usage_view;
mod wizard;
mod worktree;

use bevy::camera::visibility::RenderLayers;
use bevy::camera::{CameraOutputMode, Viewport};
use bevy::prelude::*;
use bevy::render::render_resource::BlendState;
use bevy::window::{PrimaryWindow, WindowResolution};
use bevy_egui::egui::{self, Color32, Key, KeyboardShortcut, LayerId, Modifiers, UiBuilder};
use bevy_egui::{EguiContexts, EguiGlobalSettings, EguiPlugin, EguiPrimaryContextPass, PrimaryEguiContext};
use chat_log::Log;
use handoff::Sends;
use runner::{Agent, Entry, Status};
use scene::{NodeSpec, NodeState, SceneCamera, SceneInput, SceneOutput};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use team::{Member, PastSession, Role, Store, Team};

/// Agents the app is running, keyed by (team name, member name).
type Running = HashMap<(String, String), Agent>;

#[derive(PartialEq)]
enum View {
    Design,
    Roles,
    Actions,
    Routines,
    Secrets,
    Remote,
    Usage,
    Chat,
}

const MODELS: [&str; 4] = ["", "opus", "sonnet", "haiku"];
/// `claude --effort` levels; "" = no flag.
const EFFORTS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];

/// An agent state's colour, readable on the current theme's panels.
fn state_color(ui: &egui::Ui, state: NodeState) -> Color32 {
    let [r, g, b] = state.rgb(ui.visuals().dark_mode);
    Color32::from_rgb(r, g, b)
}

fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// egui's look for a theme: its dark or light base, recoloured with the theme's palette.
fn theme_visuals(theme: scene::Theme) -> egui::Visuals {
    let p = theme.palette();
    let mut v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.text_options.subpixel_binning = false;
    v.panel_fill = rgb(p.panel);
    v.window_fill = rgb(p.window);
    v.window_stroke.color = rgb(p.line);
    v.extreme_bg_color = rgb(p.field);
    v.faint_bg_color = rgb(p.faint);
    v.code_bg_color = rgb(p.faint);
    v.hyperlink_color = rgb(p.accent);
    v.weak_text_color = Some(rgb(p.weak));
    v.selection.bg_fill = rgb(p.panel).lerp_to_gamma(rgb(p.accent), if p.dark { 0.45 } else { 0.3 });
    v.selection.stroke.color = rgb(p.text);
    v.text_cursor.stroke.color = rgb(p.accent);
    let w = &mut v.widgets;
    for (state, fill) in [(&mut w.noninteractive, p.panel), (&mut w.inactive, p.widget), (&mut w.hovered, p.hover), (&mut w.active, p.hover), (&mut w.open, p.widget)] {
        state.bg_fill = rgb(fill);
        state.weak_bg_fill = rgb(fill);
        state.fg_stroke.color = rgb(p.body);
    }
    w.noninteractive.bg_stroke.color = rgb(p.line);
    if let Some(outline) = p.outline {
        w.hovered.bg_stroke.color = rgb(outline);
        w.active.bg_stroke.color = rgb(outline);
    }
    w.hovered.fg_stroke.color = rgb(p.text);
    w.active.fg_stroke.color = rgb(p.text);
    v
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("session-start") {
        session_start();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("queue-mcp") {
        std::process::exit(queue_mcp::run());
    }
    if std::env::args().nth(1).as_deref() == Some("secret") {
        std::process::exit(secrets::cli(&std::env::args().skip(2).collect::<Vec<_>>()));
    }
    wizard::extend_path();
    #[cfg(unix)]
    wizard::fix_desktop_icon();
    let migrated = setup::migrate_from_legacy();
    let open_setup = std::env::args().nth(1).as_deref() == Some("setup") || wizard::first_run();
    let factory = Factory::new(open_setup, migrated);
    usage::start();
    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "Crewloom".into(),
                // Wayland app_id / X11 WM_CLASS; matches StartupWMClass in crewloom.desktop.
                name: Some("crewloom".into()),
                resolution: WindowResolution::new(1440, 900),
                ..default()
            }),
            ..default()
        }))
        .add_plugins(EguiPlugin::default())
        .add_plugins(scene::ScenePlugin)
        .insert_resource(factory.links.remotes.clone())
        .insert_resource(factory)
        .add_systems(Startup, setup_cameras)
        .add_systems(EguiPrimaryContextPass, (set_text_rendering, ui_system).chain())
        .add_systems(Update, set_window_icon)
        .add_systems(Last, (stop_agents_on_exit, save_on_exit).chain().after(bevy::window::ExitSystems))
        .run();
}

/// Stops every team when the app exits, so that what the agents did and used last is on record.
fn stop_agents_on_exit(mut exit: MessageReader<AppExit>, mut factory: ResMut<Factory>) {
    if exit.read().next().is_some() {
        factory.stop(None);
    }
}

/// The last autosave was before that.
fn save_on_exit(mut exit: MessageReader<AppExit>, mut factory: ResMut<Factory>) {
    if exit.read().next().is_some() {
        factory.autosave();
    }
}

/// Sets res/logo-256.png as the window icon once winit has created the window. Wayland ignores it and
/// takes the icon from crewloom.desktop instead.
fn set_window_icon(window: Query<Entity, With<PrimaryWindow>>, mut done: Local<bool>, _main_thread: bevy::ecs::system::NonSendMarker) {
    let Ok(entity) = window.single() else { return };
    if *done {
        return;
    }
    bevy::winit::WINIT_WINDOWS.with_borrow(|windows| {
        let Some(window) = windows.get_window(entity) else { return };
        let image = image::load_from_memory(include_bytes!("../res/logo-256.png")).expect("res/logo-256.png is a valid PNG");
        // 128 px: 256x256 is just over X11's 65535-word request limit and the property is silently dropped.
        let image = image.resize(128, 128, image::imageops::FilterType::Lanczos3).into_rgba8();
        let (w, h) = image.dimensions();
        window.set_window_icon(winit::window::Icon::from_rgba(image.into_raw(), w, h).ok());
        *done = true;
    });
}

/// Sharper text than egui's defaults, at the same size so the layout does not move: Ubuntu Regular instead of
/// the thin Ubuntu Light, whose stems came out as soft grey antialiasing, and glyphs snapped to whole pixels instead
/// of drawn at fractional offsets (sub-pixel binning), which blurred them further.
fn set_text_rendering(mut contexts: EguiContexts, mut done: Local<bool>) -> Result {
    if *done {
        return Ok(());
    }
    let ctx = contexts.ctx_mut()?;
    ctx.set_fonts(font_definitions());
    ctx.all_styles_mut(|style| style.visuals.text_options.subpixel_binning = false);
    *done = true;
    Ok(())
}

fn font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "Ubuntu-Regular".into(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!("../res/fonts/Ubuntu-Regular.ttf"))),
    );
    for family in fonts.families.values_mut() {
        for name in family.iter_mut().filter(|n| *n == "Ubuntu-Light") {
            *name = "Ubuntu-Regular".into();
        }
    }
    fonts.font_data.remove("Ubuntu-Light");
    // Ubuntu and the emoji fonts lack common symbols that the UI and agents' messages use (← → ● ✕ ✗ ✘), which
    // drew as empty boxes. DejaVu Sans has them with proportional spacing; Hack, already loaded for code, comes last
    // for anything DejaVu lacks (its arrows fill a whole monospace cell, so "← Back" read as "←Back").
    fonts.font_data.insert(
        "DejaVuSans".into(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!("../res/fonts/DejaVuSans.ttf"))),
    );
    fonts.families.entry(egui::FontFamily::Proportional).or_default().extend(["DejaVuSans".into(), "Hack".into()]);
    fonts
}

fn setup_cameras(mut commands: Commands, mut egui_settings: ResMut<EguiGlobalSettings>) {
    // The scene camera only draws in the area the panels leave free; egui gets its own camera on top.
    egui_settings.auto_create_primary_context = false;
    commands.spawn((Camera2d, SceneCamera));
    commands.spawn((
        PrimaryEguiContext,
        Camera2d,
        RenderLayers::none(),
        Camera {
            order: 1,
            output_mode: CameraOutputMode::Write {
                blend_state: Some(BlendState::ALPHA_BLENDING),
                clear_color: ClearColorConfig::None,
            },
            clear_color: ClearColorConfig::Custom(Color::NONE),
            ..default()
        },
    ));
}

#[derive(Resource)]
struct Factory {
    store: Store,
    saved: String,
    selected: usize,
    status: String,
    sessions: Vec<live::Session>,
    /// The teams' shared task lists, refreshed with the live sessions.
    board: tasks::Board,
    last_poll: Instant,
    installed: bool,
    view: View,
    running: Running,
    /// The random suffix of each running team's session names, by team name; the UI strips it back off.
    tags: HashMap<String, String>,
    chat_with: String,
    draft: String,
    /// Files pasted into the chat input, sent with the next message.
    attachments: Vec<std::path::PathBuf>,
    /// The agent copied from the scene's context menu, for Paste.
    copied: Option<Member>,
    /// The node the scene's context menu was opened on; None on empty canvas.
    menu_on: Option<String>,
    history: HistoryView,
    /// The chats as shown, by (team, agent), or by remote_view's key and no team for a worker's agent.
    chats: HashMap<(String, String), chat_log::View>,
    /// Notifications, as (team, message, whether it is of a pause), shown until dismissed or until that pause is over.
    notifications: Vec<(String, String, bool)>,
    /// The user's picks on pending questions, by request id: per question, the options ticked and the "Other" text.
    answers: HashMap<String, Vec<(Vec<bool>, String)>>,
    /// When each enabled routine fires next, by (team, routine name, schedule) so an edit reschedules it.
    routine_next: HashMap<(String, String, team::Schedule), i64>,
    planner: sessions::Planner,
    handoffs: handoff::Handoffs,
    /// What each team's agents used.
    ledger: ledger::Ledger,
    /// The Git worktrees of the teams' tasks.
    workspaces: worktree::Workspaces,
    secret_form: SecretForm,
    /// The action being created or edited in the Actions tab's dialog.
    action_edit: Option<ActionEdit>,
    /// The action whose fields are being filled in before it is sent.
    action_run: Option<ActionRun>,
    /// The Roles tab's recommended models, while they are previewed.
    preset: Option<presets::Preview>,
    /// The setup wizard, while it is open.
    wizard: Option<wizard::Wizard>,
    /// Each team's link to Crewloom on another machine.
    links: remote::Links,
    remote_form: remote::Form,
}

/// The Actions tab's edit dialog: a copy of the action, saved back on Save.
struct ActionEdit {
    /// The team's id, so the dialog never writes into another team.
    team: String,
    /// Which action it replaces; None = a new one.
    index: Option<usize>,
    action: team::Action,
    error: Option<String>,
}

/// The Actions tab's run dialog: one value per field, a checkbox's as "true"/"false".
struct ActionRun {
    team: String,
    index: usize,
    values: Vec<String>,
}

/// What the user is typing in the Secrets tab. Values go to the keychain on Save and are cleared here.
#[derive(Default)]
struct SecretForm {
    name: String,
    value: String,
    /// The secret whose value is being replaced, with the new value.
    editing: Option<(String, String)>,
}

/// The chat panel's History mode: an agent's past conversations, and the one being read.
#[derive(Default)]
struct HistoryView {
    open: bool,
    /// The (team, agent) `list` was built for; None rebuilds it.
    for_key: Option<(String, String)>,
    list: Vec<history::Summary>,
    viewing: Option<(history::Summary, chat_log::View)>,
}

impl Factory {
    fn new(open_setup: bool, migrated: Option<String>) -> Self {
        let (store, new_ids) = Store::load_filling_ids();
        // New team ids must reach teams.json before an agent is started with one, so autosave right away.
        let saved = if new_ids { String::new() } else { serde_json::to_string(&store).unwrap_or_default() };
        runner::reap_leftovers();
        let status = match setup::write_mod() {
            Ok(()) => migrated.unwrap_or_default(),
            Err(e) => format!("Could not write the mod to {}: {e}", setup::mod_dir()),
        };
        Self {
            saved,
            status,
            sessions: live::read_sessions(),
            installed: setup::is_installed(),
            wizard: open_setup.then(wizard::Wizard::new),
            ..Self::of(
                store,
                tasks::Board::new(dirs::home_dir().expect("no home directory").join(".claude/tasks")),
                ledger::Ledger::new(team::data_dir().join("usage")),
                worktree::Workspaces::new(team::worktrees_dir()),
            )
        }
    }

    /// The app on `store`, `board`, `ledger` and `workspaces`, with nothing running and nothing read yet.
    fn of(store: Store, board: tasks::Board, ledger: ledger::Ledger, workspaces: worktree::Workspaces) -> Self {
        Self {
            store,
            saved: String::new(),
            selected: 0,
            status: String::new(),
            sessions: Vec::new(),
            board,
            last_poll: Instant::now(),
            installed: false,
            view: View::Design,
            running: Running::new(),
            tags: HashMap::new(),
            chat_with: String::new(),
            draft: String::new(),
            attachments: Vec::new(),
            copied: None,
            menu_on: None,
            history: HistoryView::default(),
            chats: HashMap::new(),
            notifications: Vec::new(),
            answers: HashMap::new(),
            routine_next: HashMap::new(),
            planner: sessions::Planner::default(),
            handoffs: handoff::Handoffs::default(),
            ledger,
            workspaces,
            secret_form: SecretForm::default(),
            action_edit: None,
            action_run: None,
            preset: None,
            wizard: None,
            links: remote::Links::default(),
            remote_form: remote::Form::default(),
        }
    }

    // Autosave: the store is tiny, so comparing its JSON every frame is cheaper than tracking edits.
    fn autosave(&mut self) {
        let Ok(now) = serde_json::to_string(&self.store) else { return };
        if now != self.saved {
            self.status = match self.store.save() {
                Ok(()) => "Saved".into(),
                Err(e) => format!("Save failed: {e}"),
            };
            self.saved = now;
        }
    }

    fn poll_live(&mut self) {
        if self.poll_due() {
            self.sessions = live::read_sessions();
            self.refresh_teams();
            self.last_poll = Instant::now();
        }
    }

    fn poll_due(&self) -> bool {
        // A team just switched to, renamed or cleared has no list yet: read it now, not at the next second.
        let unread = self.store.teams.get(self.selected).is_some_and(|t| self.board.list(t).is_none());
        unread || self.last_poll.elapsed() >= Duration::from_secs(1)
    }

    /// Reads the task lists, once, and does what follows from them.
    fn refresh_teams(&mut self) {
        // Before the task lists: what an agent did until it came to rest is then on them.
        let mut seats = sessions::seats(&self.running);
        self.ledger.collect(&self.store.teams, &self.running);
        self.planner.collect(&self.running);
        self.board.refresh(&self.store.teams, self.selected, &seats, &self.tags);
        self.record_sessions();
        self.workspaces.refresh(&self.store.teams, self.selected, &self.board, &self.running, Instant::now());
        self.handoffs.tick(&mut self.running, &self.tags, Instant::now(), Agent::registered);
        self.run_routines();
        // A message may have started a turn since.
        seats.iter_mut().for_each(|(k, s)| s.at_rest &= self.running[k].at_rest());
        let restarts = self.planner.decide(&mut self.store, &self.board, &seats, &mut self.workspaces);
        self.notifications.retain(|(team, text, pause)| !pause || self.planner.holds(team, text));
        self.ledger.refresh(&self.store.teams, self.selected, &self.board, &self.running, Instant::now(), Agent::registered);
        self.planner.raises.drain(..).for_each(|r| self.ledger.escalated(r));
        for (key, text) in self.planner.notes.drain(..) {
            if let Some(agent) = self.running.get(&key) {
                agent.note(text);
            }
        }
        for (key, task, text) in self.planner.tells.drain(..) {
            if let Some(agent) = self.running.get_mut(&key) {
                agent.send(&text, &[]);
                agent.given = task.map(|task| (task, text)).or(agent.given.take());
            }
        }
        for r in restarts {
            let Some(team) = self.store.teams.iter().find(|t| t.name == r.team) else { continue };
            sessions::restart_seat(team, r, None, &mut self.running, &mut self.tags, &mut self.ledger);
        }
        remote::tick(self, &seats);
    }

    /// Stops the team called `team`, or all of them, after a last look at the tasks: some may be done since the last
    /// refresh.
    fn stop(&mut self, team: Option<&str>) {
        let seats = sessions::seats(&self.running);
        self.ledger.collect(&self.store.teams, &self.running);
        self.planner.collect(&self.running);
        self.board.refresh(&self.store.teams, self.selected, &seats, &self.tags);
        self.record_sessions();
        self.planner.record(&mut self.store, &self.board, &seats, &mut self.workspaces);
        self.ledger.refresh(&self.store.teams, self.selected, &self.board, &self.running, Instant::now(), Agent::registered);
        self.ledger.stop(team, &mut self.running);
    }

    /// Displays another team.
    fn show_team(&mut self, index: usize) {
        self.selected = index;
        // A remote agent of the team left behind would keep its own team's tasks and chat on screen.
        if remote_view::parse(&self.chat_with).is_some() {
            self.chat_with.clear();
        }
    }

    /// Empties the displayed team's task list, or says what is still on it.
    fn clear_tasks(&mut self) {
        let Some(team) = self.store.teams.get(self.selected).cloned() else { return };
        let cleared = self.planner.clear(&mut self.store, &mut self.board, &team);
        if let Ok(left) = &cleared {
            self.ledger.cleared(&team, left);
            self.handoffs.cleared(&team.name, left);
            self.workspaces.cleared(&team, left);
        }
        let problem = match cleared {
            Ok(left) if left.is_empty() => return,
            Ok(left) => format!("The task list was not fully cleared. Still on it: #{}", left.join(", #")),
            Err(e) => format!("The task list was not cleared: {e}"),
        };
        self.notifications.push((team.name, problem, false));
    }

    /// Sends each due routine's prompt to its team's lead. A run that finds the lead stopped is skipped, not queued,
    /// and runs missed while the app was closed are not caught up.
    fn run_routines(&mut self) {
        let now = history::now();
        let mut live = HashMap::new();
        for team in &mut self.store.teams {
            let lead = (team.name.clone(), team.lead_name());
            for r in team.routines.iter_mut().filter(|r| r.enabled) {
                let key = (team.name.clone(), r.name.clone(), r.schedule.clone());
                let next = *self.routine_next.entry(key.clone()).or_insert_with(|| {
                    let n = r.schedule.next_after(r.last_run);
                    if n > now { n } else { r.schedule.next_after(now) }
                });
                if now < next {
                    live.insert(key, next);
                    continue;
                }
                live.insert(key, r.schedule.next_after(now));
                if let Some(agent) = self.running.get_mut(&lead)
                    && agent.status() != Status::Exited
                {
                    agent.send(&format!("[Routine: {}]\n{}", r.name, r.prompt.trim()), &[]);
                    r.last_run = now;
                }
            }
        }
        // Drops disabled, renamed and rescheduled routines, so they start fresh when they come back.
        self.routine_next = live;
    }

    /// Saves each running agent's session to the store's history, with its first message once it has one.
    fn record_sessions(&mut self) {
        for ((team, name), agent) in &self.running {
            let Some(id) = agent.session_id() else { continue };
            let i = self.store.history.iter().position(|h| h.id == id).unwrap_or_else(|| {
                let started_at = history::now();
                self.store.history.push(PastSession { team: team.clone(), agent: name.clone(), id, started_at, preview: String::new(), completed: Vec::new() });
                self.store.history.len() - 1
            });
            let past = &mut self.store.history[i];
            if past.preview.is_empty()
                && let Some((from, text)) = agent.first_message()
            {
                let first = match from {
                    Some(from) => format!("From {}: {text}", history::untag(&from)),
                    None => text,
                };
                past.preview = history::preview(&first);
            }
        }
    }
}

/// Writes the bundled mod and turns agent teams on in Claude's settings. Returns the status line text.
fn claude_setup() -> String {
    if let Err(e) = setup::write_mod() {
        return format!("Could not write the mod to {}: {e}", setup::mod_dir());
    }
    match setup::install() {
        Ok(()) => "Claude set up. Start a new Claude session to pick it up.".into(),
        Err(e) => format!("Setup failed: {e}"),
    }
}

fn ui_system(
    mut contexts: EguiContexts,
    mut factory: ResMut<Factory>,
    mut scene: ResMut<SceneInput>,
    mut output: ResMut<SceneOutput>,
    mut camera: Single<&mut Camera, With<SceneCamera>>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut styled: Local<Option<scene::Theme>>,
    remotes: Option<Res<remote::Remotes>>,
) -> Result {
    let ctx = contexts.ctx_mut()?.clone();
    let remotes = remotes.map(|r| r.clone());
    let f = &mut *factory;
    if *styled != Some(f.store.theme) {
        *styled = Some(f.store.theme);
        let visuals = theme_visuals(f.store.theme);
        let mode = if visuals.dark_mode { egui::Theme::Dark } else { egui::Theme::Light };
        ctx.set_visuals_of(mode, visuals);
        ctx.set_theme(mode);
    }
    f.poll_live();
    let delivered = f.handoffs.route_messages(&f.running, &f.tags, Instant::now(), Agent::registered);
    let mut news: Vec<_> = f.planner.alerts.drain(..).map(|(team, text)| (team, text, true)).collect();
    for ((team, _), agent) in &f.running {
        news.extend(agent.take_notifications().into_iter().map(|text| (team.clone(), text, false)));
    }
    for (team, text, pause) in news {
        os::notify(&format!("Crewloom: {team}"), &text, false);
        f.links.forward_notification(&f.store.teams, &team, &text);
        f.notifications.push((team, text, pause));
    }
    if let Some(target) = output.right_clicked.take() {
        f.menu_on = target;
    }
    if let Some(key) = output.clicked.take()
        && !click_on_ui(&ctx)
    {
        f.chat_with = key;
        f.view = View::Chat;
    }

    let mut root = egui::Ui::new(ctx.clone(), "root".into(), UiBuilder::new().layer_id(LayerId::background()).max_rect(ctx.viewport_rect()));

    let top = egui::Panel::top("top")
        .show(&mut root, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Crewloom");
                ui.separator();
                if f.installed {
                    ui.colored_label(state_color(ui, NodeState::Working), "Claude is set up: agent teams on, Crewloom mod loaded");
                } else if ui
                    .button("Set up Claude")
                    .on_hover_text(format!(
                        "Adds to ~/.claude/settings.json env:\n  {}=1\n  {} += {}\nA backup is written next to it.",
                        setup::TEAMS_VAR,
                        setup::PLUGIN_DIRS_VAR,
                        setup::mod_dir()
                    ))
                    .clicked()
                {
                    f.status = claude_setup();
                    f.installed = setup::is_installed();
                }
                if ui.button("Setup…").on_hover_text("Install Claude Code, the app, its menu entry and the programs it uses").clicked() {
                    f.wizard = Some(wizard::Wizard::new());
                }
                ui.separator();
                // Nested desktops are X11 (Xephyr): there are none to preview on Windows.
                if cfg!(unix) {
                    ui.checkbox(&mut f.store.desktop_preview, "Desktop previews")
                        .on_hover_text("Live thumbnails of the agents' nested desktops. Off: no screenshots are taken.");
                    runner::DESKTOP_PREVIEW.store(f.store.desktop_preview, std::sync::atomic::Ordering::Relaxed);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(&f.status));
            });
        })
        .response
        .rect
        .height();

    // A collapsed panel leaves a strip with the button that opens it again. Widths come back from the store on
    // startup; after that egui keeps them, and the store copies egui's settled width (it skips it mid-drag).
    let left = if !f.store.layout.teams_open {
        collapsed_strip(&mut root, egui::Panel::left("teams_strip"), "▶", "Show the teams panel", &mut f.store.layout.teams_open)
    } else {
        let width = egui::Panel::left("teams")
            .default_size(f.store.layout.teams_width)
            .size_range(140.0..=400.0)
            .show(&mut root, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Teams");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("◀").on_hover_text("Collapse the teams panel").clicked() {
                            f.store.layout.teams_open = false;
                        }
                    });
                });
                let mut selected = f.selected;
                for (i, t) in f.store.teams.iter().enumerate() {
                    let live = f.sessions.iter().filter(|s| uses_team(&f.store, s, &t.name)).count();
                    let mut label = t.name.clone();
                    if !t.enabled {
                        label += " (off)";
                    }
                    if live > 0 {
                        label += &format!("  ({live} live)");
                    }
                    if ui.selectable_label(selected == i, label).clicked() {
                        selected = i;
                    }
                }
                ui.separator();
                if ui.button("+ New team").clicked() {
                    f.store.teams.push(Team::new(&format!("Team {}", f.store.teams.len() + 1)));
                    selected = f.store.teams.len() - 1;
                }
                if ui.button("Import team…").clicked()
                    && let Some(path) = pick_file(false, "")
                {
                    f.status = match f.store.import(&path) {
                        Ok(i) => {
                            selected = i;
                            format!("Imported {}", f.store.teams[i].name)
                        }
                        Err(e) => format!("Import failed: {e}"),
                    };
                }
                if selected != f.selected {
                    f.show_team(selected);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), usage_panel);
                ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
            })
            .response
            .rect
            .width();
        if let Some(state) = egui::PanelState::load(&ctx, "teams".into()) {
            f.store.layout.teams_width = state.size().x.round();
        }
        width
    };

    let task_panel = if !f.store.layout.tasks_open {
        collapsed_strip(&mut root, egui::Panel::right("tasks_strip"), "◀", "Show the tasks panel", &mut f.store.layout.tasks_open)
    } else {
        let width = egui::Panel::right("tasks")
            .resizable(true)
            .default_size(f.store.layout.tasks_width)
            .size_range(200.0..=480.0)
            .show(&mut root, |ui| {
                task_panel(ui, f, remotes.as_ref());
                ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
            })
            .response
            .rect
            .width();
        if let Some(state) = egui::PanelState::load(&ctx, "tasks".into()) {
            f.store.layout.tasks_width = state.size().x.round();
        }
        width
    };

    // Capped so a long line in the chat can never push the panel over the scene.
    let right = egui::Panel::right("details")
        .resizable(true)
        .default_size(470.0)
        .size_range(340.0..=760.0)
        .show(&mut root, |ui| {
            // Laid out in a child that the panel does not size itself from: a row wider than the panel would
            // otherwise grow the panel's rect past its edge, so egui drew its resize line inside the content and the
            // scene got a viewport sized for that wider panel.
            let rect = ui.available_rect_before_wrap();
            let mut inner = ui.new_child(UiBuilder::new().id_salt("details").max_rect(rect));
            inner.set_clip_rect(rect.intersect(ui.clip_rect()));
            details_panel(&mut inner, f, &mut scene.messages, remotes.as_ref());
            ui.allocate_rect(rect, egui::Sense::hover());
        })
        .response
        .rect
        .width();

    // The Bevy scene fills what the panels leave free. The panel widths are in egui points, so convert them with
    // egui's own scale: the window's times the zoom (Ctrl +/-). With the window's scale alone, a zoomed UI left the
    // scene click area stretched over the panels, where it swallowed every click.
    let scale = ctx.pixels_per_point();
    let pos = UVec2::new((left * scale) as u32, (top * scale) as u32);
    let used = pos + UVec2::new(((right + task_panel) * scale) as u32, 0);
    let size = UVec2::new(window.physical_width().saturating_sub(used.x).max(1), window.physical_height().saturating_sub(used.y).max(1));
    camera.viewport = Some(Viewport { physical_position: pos, physical_size: size, ..default() });

    let scene_rect = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(size.x as f32 / scale, size.y as f32 / scale));
    legend(&ctx, scene_rect, f.store.teams.is_empty());
    if let Some(w) = &mut f.wizard
        && !w.show(&ctx)
    {
        f.wizard = None;
        f.installed = setup::is_installed();
    }
    notifications(&ctx, scene_rect, f);
    if ctx.input(|i| i.pointer.primary_pressed()) {
        scene.press_on_ui = press_on_ui(&ctx);
    }
    if let Some(team) = f.store.teams.get_mut(f.selected) {
        root.interact(scene_rect, scene_id(), egui::Sense::click())
            .context_menu(|ui| scene_menu(ui, team, f.menu_on.as_deref(), &mut f.copied, &mut f.store.theme));
    }

    scene.nodes.clear();
    scene.headers.clear();
    scene.theme = f.store.theme;
    scene.selected = if f.view == View::Chat { f.chat_with.clone() } else { String::new() };
    if let Some(team) = f.store.teams.get(f.selected) {
        let sessions: Vec<&live::Session> = f.sessions.iter().filter(|s| uses_team(&f.store, s, &team.name)).collect();
        scene.nodes = node_specs(team, &f.running, &sessions, f.board.list(team).map_or(&[], |l| &l.tasks));
        let (remote_nodes, headers) = remote_view::scene(&remote_view::shown(team, remotes.as_ref()));
        scene.nodes.extend(remote_nodes);
        scene.headers = headers;
        scene.messages.extend(delivered.into_iter().filter(|(t, _, _)| *t == team.name).map(|(_, from, to)| (from, to)));
    }

    f.autosave();
    Ok(())
}

/// The egui widget that covers the scene.
fn scene_id() -> egui::Id {
    egui::Id::new("scene")
}

/// Whether a press at the pointer goes to a widget other than the scene. The rect alone can't tell: a panel's resize
/// handle reaches a few points into the scene, and windows float over it.
fn press_on_ui(ctx: &egui::Context) -> bool {
    ctx.viewport(|v| v.hits.click.iter().chain(&v.hits.drag).any(|w| w.id != scene_id()))
}

/// Whether the click the scene reports went to egui instead: a click on a context menu item also lands on the node
/// under it, and the scene cannot know yet who got a press that is released in the same frame.
fn click_on_ui(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx) || ctx.input(|i| i.pointer.primary_pressed()) && press_on_ui(ctx)
}

fn legend(ctx: &egui::Context, rect: egui::Rect, empty: bool) {
    let items = [
        ("not started", NodeState::Off),
        ("starting", NodeState::Starting),
        ("working", NodeState::Working),
        ("idle", NodeState::Idle),
        ("stopped", NodeState::Failed),
    ];
    // Painted dots: the default egui font has no bullet glyph.
    egui::Area::new("legend".into())
        .fixed_pos(rect.left_bottom() + egui::vec2(14.0, -22.0 * items.len() as f32 - 8.0))
        .interactable(false)
        .show(ctx, |ui| {
            for (label, state) in items {
                let color = state_color(ui, state);
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 4.5, color);
                    ui.weak(label);
                });
            }
        });
    egui::Area::new("hint".into())
        .fixed_pos(rect.left_top() + egui::vec2(14.0, 10.0))
        .interactable(false)
        .show(ctx, |ui| {
            // An area keeps the width it last had, so without this the hint runs over the details panel once a side
            // panel reopens and the scene narrows.
            ui.set_max_width((rect.width() - 28.0).max(0.0));
            ui.weak(if empty { "Create a team with \"+ New team\"." } else { "Click an agent to chat with it. Scroll to zoom, drag to move." });
        });
}

/// The agents' pending questions, then their notifications newest first, in the scene's top-right corner.
fn notifications(ctx: &egui::Context, rect: egui::Rect, f: &mut Factory) {
    let questions: Vec<_> = f.running.iter().flat_map(|((team, agent), a)| a.questions().into_iter().map(move |q| (team, agent, a, q))).collect();
    if f.notifications.is_empty() && questions.is_empty() {
        return;
    }
    let list = &mut f.notifications;
    let mut dismiss = None;
    egui::Area::new("notifications".into())
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(rect.right() - ctx.content_rect().right() - 10.0, rect.top() + 10.0))
        .show(ctx, |ui| {
            ui.set_max_width(320.0);
            for (team, agent, a, q) in &questions {
                if q.new {
                    let first = q.input["questions"][0]["question"].as_str().unwrap_or("");
                    os::notify(&format!("{agent} ({team}) asks"), first, true);
                    f.links.forward_notification(&f.store.teams, team, &format!("{agent} asks: {first}"));
                }
                let picks = f.answers.entry(q.request_id.clone()).or_default();
                if let Some(answers) = question_card(ui, agent, &q.input, picks) {
                    a.answer(&q.request_id, answers);
                    f.answers.remove(&q.request_id);
                }
            }
            for (i, (team, text, _)) in list.iter().enumerate().rev() {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(team);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("🗙").on_hover_text("Dismiss").clicked() {
                                dismiss = Some(i);
                            }
                        });
                    });
                    links::label(ui, text, None);
                });
            }
            if list.len() > 1 && ui.small_button("Dismiss all").clicked() {
                dismiss = Some(usize::MAX);
            }
        });
    match dismiss {
        Some(usize::MAX) => list.clear(),
        Some(i) => _ = list.remove(i),
        None => {}
    }
}

/// One AskUserQuestion: every question with its options and an "Other" field; returns the answers once submitted.
fn question_card(ui: &mut egui::Ui, agent: &str, input: &serde_json::Value, picks: &mut Vec<(Vec<bool>, String)>) -> Option<serde_json::Map<String, serde_json::Value>> {
    let questions = input["questions"].as_array().map(Vec::as_slice).unwrap_or_default();
    picks.resize_with(questions.len(), Default::default);
    let mut submit = false;
    egui::Frame::popup(ui.style()).stroke(egui::Stroke::new(1.5, state_color(ui, NodeState::Idle))).show(ui, |ui| {
        ui.strong(format!("{agent} asks"));
        for (q, (ticked, other)) in questions.iter().zip(picks.iter_mut()) {
            let options = q["options"].as_array().map(Vec::as_slice).unwrap_or_default();
            ticked.resize(options.len(), false);
            let multi = q["multiSelect"] == true;
            ui.separator();
            links::label(ui, q["question"].as_str().unwrap_or(""), None);
            for (i, o) in options.iter().enumerate() {
                let label = o["label"].as_str().unwrap_or("");
                if ui.selectable_label(ticked[i], label).on_hover_text(o["description"].as_str().unwrap_or("")).clicked() {
                    if !multi {
                        ticked.iter_mut().for_each(|t| *t = false);
                        other.clear();
                    }
                    ticked[i] = !ticked[i] || !multi;
                }
            }
            if ui.add(egui::TextEdit::singleline(other).hint_text("Other…")).changed() && !multi && !other.is_empty() {
                ticked.iter_mut().for_each(|t| *t = false);
            }
        }
        let ready = picks.iter().all(|(t, o)| t.contains(&true) || !o.trim().is_empty());
        submit = ui.add_enabled(ready, egui::Button::new("Answer")).clicked();
    });
    submit.then(|| question_answers(questions, picks))
}

/// The AskUserQuestion `answers` map: question text to the ticked labels and the "Other" text, comma-separated.
fn question_answers(questions: &[serde_json::Value], picks: &[(Vec<bool>, String)]) -> serde_json::Map<String, serde_json::Value> {
    questions
        .iter()
        .zip(picks)
        .map(|(q, (ticked, other))| {
            let mut chosen: Vec<&str> = q["options"].as_array().into_iter().flatten().zip(ticked).filter(|(_, t)| **t).filter_map(|(o, _)| o["label"].as_str()).collect();
            if !other.trim().is_empty() {
                chosen.push(other.trim());
            }
            (q["question"].as_str().unwrap_or("").to_string(), chosen.join(", ").into())
        })
        .collect()
}

fn details_panel(ui: &mut egui::Ui, f: &mut Factory, messages: &mut Vec<(String, String)>, remotes: Option<&remote::Remotes>) {
    if f.store.teams.is_empty() {
        ui.label("Create a team with \"+ New team\".");
        return;
    }
    f.selected = f.selected.min(f.store.teams.len() - 1);
    // Wrapped: eight tabs overflow a narrow details panel.
    ui.horizontal_wrapped(|ui| {
        for (view, name) in [
            (View::Design, "Design"),
            (View::Roles, "Roles"),
            (View::Actions, "Actions"),
            (View::Routines, "Routines"),
            (View::Secrets, "Secrets"),
            (View::Remote, "Remote link"),
            (View::Usage, "Usage"),
            (View::Chat, "Chat"),
        ] {
            ui.selectable_value(&mut f.view, view, egui::RichText::new(name).heading());
        }
    });
    ui.separator();
    let mut delete = false;
    let mut export = false;
    let mut stop = false;
    let team = &mut f.store.teams[f.selected];
    match f.view {
        View::Design => {
            egui::ScrollArea::vertical().show(ui, |ui| {
                team_editor(ui, team, &models::offered(&team.name, &f.running), &mut delete, &mut export);
                ui.add_space(8.0);
                section(ui, "Git worktrees", |ui| f.workspaces.settings(ui, team, &f.running, &f.sessions));
                section(ui, "Agents", |ui| members_editor(ui, team));
                section(ui, "Prompt sent at session start", |ui| prompt_preview(ui, team));
            });
        }
        View::Roles => {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Roles");
                    if ui.button("Recommended models…").on_hover_text("See a model and effort for each role, and apply them if you like them").clicked() {
                        f.preset = Some(presets::Preview::open(team, &f.running));
                    }
                });
                roles_editor(ui, team);
            });
        }
        View::Actions => {
            egui::ScrollArea::vertical().show(ui, |ui| actions_tab(ui, team, &mut f.action_edit, &mut f.action_run));
        }
        View::Routines => {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Routines");
                routines_editor(ui, team);
            });
        }
        View::Secrets => {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Secrets");
                if let Some(status) = secrets_editor(ui, team, &mut f.secret_form, &secrets::Keychain) {
                    f.status = status;
                }
            });
        }
        View::Remote => {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Remote link");
                if let Some(status) = remote::settings_ui(ui, team, &mut f.remote_form, &mut f.links) {
                    f.status = status;
                }
            });
        }
        View::Usage => {
            egui::ScrollArea::vertical().show(ui, |ui| usage_view::tab(ui, f.ledger.book(team), f.board.list(team).map(|l| &**l)));
        }
        View::Chat if remote_view::parse(&f.chat_with).is_some() => {
            if let Some(status) = remote_view::panel(ui, remotes, &mut f.chats, &mut f.chat_with, &mut f.draft) {
                f.status = status;
            }
        }
        View::Chat => {
            let chat = Chat {
                views: &mut f.chats,
                running: &mut f.running,
                tags: &mut f.tags,
                handoffs: &mut f.handoffs,
                planner: &mut f.planner,
                ledger: &mut f.ledger,
                board: &f.board,
                workspaces: &mut f.workspaces,
                chat_with: &mut f.chat_with,
                draft: &mut f.draft,
                attachments: &mut f.attachments,
                stop: &mut stop,
            };
            chat_view(ui, team, chat, &mut f.history, &f.store.history, messages)
        }
    }
    action_dialogs(ui.ctx(), f, messages);
    presets::dialog(ui.ctx(), &mut f.preset, &mut f.store.teams);
    if export && let Some(path) = pick_file(true, &format!("{}.json", f.store.teams[f.selected].name)) {
        f.status = match Store::export(&f.store.teams[f.selected], &path) {
            Ok(()) => format!("Exported to {}", path.display()),
            Err(e) => format!("Export failed: {e}"),
        };
    }
    if stop || delete {
        let name = f.store.teams[f.selected].name.clone();
        f.stop(Some(&name));
    }
    if delete {
        let team = f.store.teams.remove(f.selected);
        if let Err(e) = secrets::remove_all(&secrets::Keychain, &team) {
            f.status = format!("Deleted {}, but not all of its secrets: {e}", team.name);
        }
        if let Some(dir) = f.workspaces.left_by(&team) {
            let left = format!("The team is deleted; the Git worktrees and branches of its tasks are not. The folders are in {}", dir.display());
            f.notifications.push((team.name, left, false));
        }
        f.show_team(f.selected.saturating_sub(1));
    }
}

fn state_of_agent(status: Status) -> NodeState {
    match status {
        Status::Starting => NodeState::Starting,
        Status::Working => NodeState::Working,
        Status::Idle => NodeState::Idle,
        Status::Exited => NodeState::Failed,
    }
}

/// What a terminal session's subagent status (reported by the mod) looks like in the scene.
fn state_of_live(status: &str) -> NodeState {
    match status {
        "running" | "pending" => NodeState::Working,
        "idle" | "waiting" => NodeState::Idle,
        "completed" => NodeState::Done,
        _ => NodeState::Failed,
    }
}

/// The scene's nodes, lead first: what the app runs, else what the mod reports from a terminal session.
fn node_specs(team: &Team, running: &Running, sessions: &[&live::Session], tasks: &[tasks::Task]) -> Vec<NodeSpec> {
    // The task an agent is on reads better than its bare status.
    let current = |name: &str| tasks.iter().find(|t| t.in_progress() && t.owner.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(name)));
    let thumbnail = |name: &str| running.get(&(team.name.clone(), name.to_string())).and_then(|a| a.thumbnail());
    let state = |name: &str, live: Option<NodeState>| -> (NodeState, Option<String>) {
        if let Some(agent) = running.get(&(team.name.clone(), name.to_string())) {
            let s = agent.status();
            return (state_of_agent(s), Some(s.label().into()));
        }
        match live {
            Some(s) => (s, Some(format!("{s:?}").to_lowercase())),
            None => (NodeState::Off, None),
        }
    };
    let subtitle = |role: &str, status: Option<String>| match status {
        // Bevy's built-in font has no middle dot.
        Some(s) => format!("{role} - {s}"),
        None => role.to_string(),
    };
    let lead = team.lead_name();
    let (lead_state, lead_status) = state(&lead, (!sessions.is_empty()).then_some(NodeState::Working));
    let mut specs = vec![NodeSpec {
        thumbnail: thumbnail(&lead),
        key: lead,
        title: "Team lead".into(),
        subtitle: subtitle(&team.name, lead_status),
        state: lead_state,
        is_lead: true,
        group: 0,
    }];
    for m in &team.members {
        let live = sessions.iter().find_map(|s| s.agent(&m.name)).map(|a| state_of_live(&a.status));
        let (st, mut status) = state(&m.name, live);
        if let Some(task) = current(&m.name) {
            status = Some(format!("#{} {}", task.id, ellipsize(&task.subject, 22)));
        }
        specs.push(NodeSpec { key: m.name.clone(), title: m.name.clone(), subtitle: subtitle(m.role_label(), status), state: st, is_lead: false, thumbnail: thumbnail(&m.name), group: 0 });
    }
    specs
}

fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.into() } else { format!("{}…", text.chars().take(max - 1).collect::<String>()) }
}

/// What a collapsed side panel leaves: a narrow strip with the button that opens it again. Returns its width.
fn collapsed_strip(root: &mut egui::Ui, panel: egui::Panel, icon: &str, hover: &str, open: &mut bool) -> f32 {
    panel
        .resizable(false)
        .exact_size(30.0)
        .show(root, |ui| {
            if ui.button(icon).on_hover_text(hover).clicked() {
                *open = true;
            }
            ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
        })
        .response
        .rect
        .width()
}

/// The tasks panel's collapse button, at the right end of its header row.
fn collapse_tasks(ui: &mut egui::Ui, open: &mut bool) {
    if ui.small_button("▶").on_hover_text("Collapse the tasks panel").clicked() {
        *open = false;
    }
}

fn task_panel(ui: &mut egui::Ui, f: &mut Factory, remotes: Option<&remote::Remotes>) {
    let Some(team) = f.store.teams.get(f.selected) else {
        ui.horizontal(|ui| {
            ui.heading("Tasks");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| collapse_tasks(ui, &mut f.store.layout.tasks_open));
        });
        return;
    };
    // A right panel that lays out wider than itself is drawn under the details panel, cut on the left: wrap
    // everything, rows and long paths included.
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    // A remote agent picked in the scene shows its own team's list, read-only.
    if f.view == View::Chat
        && let Some((machine, remote_team, _)) = remote_view::parse(&f.chat_with)
    {
        let (list, stale, runs) = remotes
            .and_then(|r| r.snapshots().into_iter().find(|s| s.machine == machine && s.team == remote_team))
            .map(|s| (s.tasks, s.stale, s.members.into_iter().filter(|m| s.connected && s.running && m.activity != "stopped").map(|m| m.name).collect::<Vec<_>>()))
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.heading("Tasks");
            if !list.is_empty() {
                ui.weak(format!("{}/{} done", list.iter().filter(|t| t.done()).count(), list.len()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| collapse_tasks(ui, &mut f.store.layout.tasks_open));
        });
        ui.weak(format!("{remote_team} on {machine}, read-only"));
        ui.separator();
        stale_note(ui, stale.as_deref());
        if !list.is_empty() {
            task_list(ui, &list, &runs, &mut |_, _| {});
        } else if stale.is_none() {
            ui.label("No tasks on that team's list.");
        }
        return;
    }
    let list = f.board.list(team).cloned();
    let can_clear = f.board.can_clear(team);
    let mut clear = false;
    ui.horizontal(|ui| {
        ui.heading("Tasks");
        let tasks = list.as_ref().map_or(&[][..], |l| &l.tasks);
        if !tasks.is_empty() {
            ui.weak(format!("{}/{} done", tasks.iter().filter(|t| t.done()).count(), tasks.len()));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            collapse_tasks(ui, &mut f.store.layout.tasks_open);
            // Also for an unreadable list: clearing it is a way out.
            if !tasks.is_empty() || list.as_ref().is_some_and(|l| l.stale.is_some()) {
                clear = ui
                    .add_enabled(can_clear, egui::Button::new("Clear").small())
                    .on_hover_text("Delete every task of this team's list")
                    .on_disabled_hover_text("The last Clear failed. Available again once the whole list can be read.")
                    .clicked();
            }
        });
    });
    ui.weak(format!("Shared list ~/.claude/tasks/{}", team.task_list_id()));
    ui.separator();
    if clear {
        f.clear_tasks();
    }
    let team = &f.store.teams[f.selected];
    let runs = f.running.iter().filter(|((t, _), a)| *t == team.name && a.status() != Status::Exited).map(|((_, name), _)| name.clone()).collect::<Vec<_>>();
    team_list(ui, list.as_deref(), &runs, &mut |ui, task| {
        // One with a worktree has its results on record, with the commit.
        if let Some(failures @ 1..) = f.store.check(&team.name, task).map(|c| c.failures)
            && !sessions::Places::has(&mut f.workspaces, team, task)
        {
            let times = if failures == 1 { String::new() } else { format!(" {failures} times in a row") };
            ui.colored_label(state_color(ui, NodeState::Failed), format!("QA: failed{times}"));
        }
        f.workspaces.card(ui, team, task, list.as_deref().unwrap_or(&tasks::List::default()), &mut f.running);
        let cost = f.ledger.book(team).map_or(0.0, |b| b.cost_of(task));
        let (sent, failed) = f.handoffs.about(&team.name, &task.id);
        let cost = (cost > 0.0).then(|| dollars(cost));
        let sent = (sent > 0).then(|| format!("{sent} message{}", if sent == 1 { "" } else { "s" }));
        let trace: Vec<String> = cost.into_iter().chain(sent).chain((failed > 0).then(|| format!("{failed} not sent"))).collect();
        if !trace.is_empty() {
            let who = task.owner.clone().filter(|o| team.members.iter().any(|m| m.name == *o)).unwrap_or_else(|| team.lead_name());
            let line = egui::Label::new(egui::RichText::new(trace.join(" · ")).weak()).sense(egui::Sense::click());
            let hover = format!("What agents used on this task alone, and their messages that name it since the app was started. Click for the chat of {who}.");
            if ui.add(line).on_hover_text(hover).clicked() {
                (f.chat_with, f.view) = (who, View::Chat);
            }
        }
    });
}

/// The displayed team's own list, or that it is not read yet. `runs`: the agents that run; `more` adds to a task's card.
fn team_list(ui: &mut egui::Ui, list: Option<&tasks::List>, runs: &[String], more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) {
    stale_note(ui, list.and_then(|l| l.stale.as_deref()));
    match list {
        Some(l) if !l.tasks.is_empty() => task_list(ui, &l.tasks, runs, more),
        Some(l) if l.version > 0 => {
            ui.label("No tasks yet. The lead plans the work here once you give it something to do.");
        }
        _ => {
            ui.label("Loading…");
        }
    }
}

/// Says that a task list may be out of date, and why.
fn stale_note(ui: &mut egui::Ui, stale: Option<&str>) {
    if let Some(why) = stale {
        ui.colored_label(state_color(ui, NodeState::Failed), format!("Not up to date, part of the list cannot be read: {why}"));
    }
}

/// The task cards: what is being worked on first, then what is waiting, then what is done.
fn task_list(ui: &mut egui::Ui, list: &[tasks::Task], runs: &[String], more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) {
    egui::ScrollArea::vertical().id_salt("tasks").show(ui, |ui| {
        let order = |t: &tasks::Task| if t.in_progress() { 0 } else if t.done() { 2 } else { 1 };
        let mut sorted: Vec<&tasks::Task> = list.iter().collect();
        sorted.sort_by_key(|t| order(t));
        let time = ui.input(|i| i.time);
        for task in sorted {
            let blocked = task.waits(list);
            let (icon, color) = if task.in_progress() {
                ("", state_color(ui, NodeState::Working))
            } else if task.done() {
                ("✔", state_color(ui, NodeState::Done))
            } else if blocked {
                ("⏸", ui.visuals().weak_text_color())
            } else {
                ("○", state_color(ui, NodeState::Idle))
            };
            let frame = egui::Frame::group(ui.style()).fill(if task.in_progress() {
                state_color(ui, NodeState::Working).gamma_multiply(0.09)
            } else {
                Color32::TRANSPARENT
            });
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if task.in_progress() {
                        // A pulsing painted dot (the egui font has no bullet) marks the task being worked on now.
                        let pulse = (0.55 + 0.45 * (time * 4.0).sin()) as f32;
                        let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.5 + 1.5 * pulse, color.gamma_multiply(0.5 + 0.5 * pulse));
                    } else {
                        ui.colored_label(color, icon);
                    }
                    let subject = egui::RichText::new(format!("#{} {}", task.id, task.subject));
                    ui.label(if task.done() { subject.weak().strikethrough() } else { subject.strong() });
                });
                let mut meta = Vec::new();
                if let Some(owner) = &task.owner {
                    meta.push(if task.in_progress() && runs.contains(owner) { format!("{owner} is on it") } else { owner.clone() });
                }
                if blocked {
                    meta.push(format!("waits on #{}", task.blocked_by.join(", #")));
                }
                if !meta.is_empty() {
                    ui.weak(meta.join(" · "));
                }
                if task.in_progress() && task.description.trim() != task.subject.trim() && !task.description.trim().is_empty() {
                    ui.label(egui::RichText::new(ellipsize(task.description.trim(), 160)).small());
                }
                more(ui, task);
            });
        }
    });
}

fn uses_team(store: &Store, session: &live::Session, team: &str) -> bool {
    session.is_live() && store.team_for_dir(&session.cwd).is_some_and(|t| t.name == team)
}

/// SessionStart hook: reads the hook's JSON on stdin and prints the team prompt for its cwd.
/// Prints nothing on any problem, so a broken setup never blocks a Claude session.
fn session_start() {
    // The app's own agents already carry their member prompt; the lead prompt would contradict it.
    if std::env::var_os(runner::AGENT_ENV).is_some() {
        return;
    }
    let mut input = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
    let cwd = serde_json::from_str::<serde_json::Value>(&input)
        .ok()
        .and_then(|v| v["cwd"].as_str().map(String::from))
        .or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()))
        .unwrap_or_default();
    if let Some(team) = Store::load().team_for_dir(&cwd) {
        let output = serde_json::json!({
            "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": prompt::render(team) }
        });
        println!("{output}");
    }
}

/// A native dialog for a team JSON file; blocks the UI until it closes.
fn pick_file(save: bool, default_name: &str) -> Option<std::path::PathBuf> {
    os::pick_file(save, default_name)
}

/// Folder picked by `pick_dir`, as (team name, path), waiting for that team's editor to take it.
static PICKED_DIR: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

fn take_picked_dir(team: &str) -> Option<String> {
    let mut picked = PICKED_DIR.lock().unwrap();
    if picked.as_ref().is_some_and(|(t, _)| t == team) { picked.take().map(|(_, dir)| dir) } else { None }
}

/// Opens a folder chooser on a thread so the UI keeps running.
fn pick_dir(ctx: egui::Context, team: String, current: &str) {
    let start = if current.is_empty() { dirs::home_dir().unwrap_or_default().display().to_string() } else { current.to_string() };
    std::thread::spawn(move || {
        if let Some(dir) = os::pick_dir(&start) {
            *PICKED_DIR.lock().unwrap() = Some((team, dir));
            ctx.request_repaint();
        }
    });
}

/// A grid cell whose widgets wrap onto more lines when the panel is narrow. Straight in a grid, a wrapped row
/// overlaps the next one: the vertical scope makes the grid see its full height.
fn wrapped_cell(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| ui.horizontal_wrapped(add));
}

/// A Design tab section under a heading that collapses it, open by default. The id comes from the title alone, so
/// a section stays open or closed when switching teams. Returns what `add` returned, or None while collapsed.
fn section<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> Option<R> {
    let r = egui::CollapsingHeader::new(egui::RichText::new(title).heading()).id_salt(("design_section", title)).default_open(true).show(ui, add);
    ui.add_space(8.0);
    r.body_returned
}

/// `offered`: the models Claude Code is known to offer the team; empty when that is not known.
fn team_editor(ui: &mut egui::Ui, team: &mut Team, offered: &[models::Model], delete: &mut bool, export: &mut bool) {
    egui::Grid::new("team").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Name");
        wrapped_cell(ui, |ui| {
            ui.add(egui::TextEdit::singleline(&mut team.name).desired_width(160.0));
            ui.checkbox(&mut team.enabled, "Send at session start");
            if ui.button("Export…").on_hover_text("Save this team to a JSON file").clicked() {
                *export = true;
            }
            if ui.button("Delete team").clicked() {
                *delete = true;
            }
        });
        ui.end_row();
        ui.label("Directory");
        ui.horizontal(|ui| {
            if let Some(dir) = take_picked_dir(&team.name) {
                team.directory = dir;
            }
            let browse = ui.button("Browse…").on_hover_text("Choose the folder");
            ui.add(
                egui::TextEdit::singleline(&mut team.directory)
                    .hint_text("Only sessions started in this folder get the team (empty = every session)")
                    .desired_width(f32::INFINITY),
            );
            if browse.clicked() {
                pick_dir(ui.ctx().clone(), team.name.clone(), &team.directory);
            }
        });
        ui.end_row();
        ui.label("Lead model");
        wrapped_cell(ui, |ui| {
            let shown = if team.lead_model.is_empty() { "default" } else { team.lead_model.as_str() };
            egui::ComboBox::from_id_salt("lead_model").selected_text(shown).show_ui(ui, |ui| {
                for model in MODELS {
                    ui.selectable_value(&mut team.lead_model, model.to_string(), if model.is_empty() { "default" } else { model });
                }
            });
            wrap_before_combo(ui, "Effort", if team.lead_effort.is_empty() { "default" } else { &team.lead_effort });
            ui.label("Effort");
            pick(ui, "lead_effort", &mut team.lead_effort, &EFFORTS, "default");
            ui.label(egui::RichText::new("Also used by agents and roles left on \"lead's\"").weak());
        });
        ui.end_row();
        ui.label("Sessions");
        wrapped_cell(ui, |ui| {
            use team::SessionPolicy::Adaptive;
            let label = |p: team::SessionPolicy| if p == Adaptive { "Adaptive (pilot)" } else { p.label() };
            egui::ComboBox::from_id_salt("sessions").selected_text(label(team.sessions)).show_ui(ui, |ui| {
                for p in team::SessionPolicy::ALL {
                    ui.selectable_value(&mut team.sessions, p, label(p)).on_hover_text(p.explained());
                }
            });
            if team.sessions == Adaptive {
                ui.label("Context limit");
                ui.add(egui::DragValue::new(&mut team.context_limit).speed(1000).range(10_000..=1_000_000).suffix(" tokens"))
                    .on_hover_text("A session that holds this much gets no other task: the agent starts a new one. At least 10,000.");
            }
            ui.label(egui::RichText::new(team.sessions.explained()).weak());
        });
        ui.end_row();
        ui.label("Escalate to");
        wrapped_cell(ui, |ui| {
            // Nothing is weaker than Haiku.
            let mut names: Vec<&str> = MODELS.into_iter().filter(|m| *m != "haiku" && (m.is_empty() || offered.is_empty() || models::efforts(offered, m).is_some())).collect();
            let picked = team.escalate_to.clone();
            if !names.contains(&picked.as_str()) {
                names.push(&picked);
            }
            pick(ui, "escalate_to", &mut team.escalate_to, &names, "off");
            ui.label(egui::RichText::new("The stronger model an agent goes on with once a task of it failed QA twice in a row, for that task only. An agent with a model of its own keeps it.").weak());
        });
        ui.end_row();
        ui.label("Team rules");
        ui.add(
            egui::TextEdit::multiline(&mut team.rules)
                .hint_text("e.g. This team works on MyApp. All developer work is tested by QA. Never create PRs.")
                .desired_rows(4)
                .desired_width(f32::INFINITY),
        );
        ui.end_row();
    });
}

/// Right-click menu of the scene: copy or remove the agent under the cursor, paste or add one.
fn scene_menu(ui: &mut egui::Ui, team: &mut Team, on: Option<&str>, copied: &mut Option<Member>, theme: &mut scene::Theme) {
    // None for the lead and empty canvas: neither can be copied or removed.
    let member = on.and_then(|key| team.members.iter().position(|m| m.name == key));
    if let Some(i) = member {
        if ui.button("Copy").clicked() {
            *copied = Some(team.members[i].clone());
        }
        if ui.button("Remove agent").clicked() {
            team.members.remove(i);
        }
        ui.separator();
    }
    if ui.add_enabled(copied.is_some(), egui::Button::new("Paste")).clicked()
        && let Some(m) = copied.clone()
    {
        add_member(team, m);
    }
    ui.menu_button("Add agent", |ui| {
        for role in Role::ALL {
            if ui.button(role.label()).clicked() {
                add_member(team, Member::new(role.label(), role));
            }
        }
    });
    if on.is_none() {
        ui.menu_button("Theme", |ui| {
            for t in scene::Theme::ALL {
                ui.radio_value(theme, t, t.label());
            }
        });
    }
}

/// Appends `m`, numbering its name ("Developer 2") if another agent already has it.
fn add_member(team: &mut Team, mut m: Member) {
    let taken = |team: &Team, name: &str| team.members.iter().any(|o| o.name == name) || name == team.lead_name();
    if taken(team, &m.name) {
        let base = m.name.clone();
        m.name = (2..).map(|n| format!("{base} {n}")).find(|n| !taken(team, n)).unwrap();
    }
    team.members.push(m);
}

/// The one line teammates get about an agent in place of its full prompt.
fn summary_field(ui: &mut egui::Ui, summary: &mut String, enabled: bool) {
    ui.horizontal(|ui| {
        ui.label("Summary").on_hover_text("What teammates are told this agent does. The lead and the agent itself get the full prompt.");
        ui.add_enabled(enabled, egui::TextEdit::singleline(summary).hint_text("Empty = teammates only see the role's name").desired_width(f32::INFINITY));
    });
}

fn members_editor(ui: &mut egui::Ui, team: &mut Team) {
    let mut remove = None;
    let mut swap = None;
    let last = team.members.len().saturating_sub(1);
    let team_roles = team.roles.clone();
    for (i, m) in team.members.iter_mut().enumerate() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            // Wraps onto a second line when the panel is narrow.
            ui.horizontal_wrapped(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut m.name).desired_width(140.0));
                wrap_before_combo(ui, "Role", m.role_label());
                ui.label("Role");
                egui::ComboBox::from_id_salt(("role", i)).selected_text(m.role_label().to_string()).show_ui(ui, |ui| {
                    for r in Role::ALL {
                        if ui.selectable_label(m.team_role.is_empty() && m.role == r, r.label()).clicked() {
                            m.role = r;
                            m.team_role.clear();
                        }
                    }
                    // Team roles named like a built-in one already apply through it.
                    for r in team_roles.iter().filter(|r| !r.name.trim().is_empty() && !Role::ALL.iter().any(|b| b.label() == r.name.trim())) {
                        if ui.selectable_label(m.team_role == r.name.trim(), r.name.trim()).clicked() {
                            m.role = Role::Custom;
                            m.team_role = r.name.trim().to_string();
                        }
                    }
                });
                let was = m.override_prompt;
                ui.checkbox(&mut m.override_prompt, "Override role prompt")
                    .on_hover_text("On: this agent uses its own prompt below. Off: it uses its role's prompt from the Roles tab, and follows its edits.");
                if m.override_prompt && !was {
                    m.start_override(&team_roles);
                }
                wrap_before_combo(ui, "Model", if m.model.is_empty() { "role's / lead's" } else { &m.model });
                ui.label("Model");
                pick(ui, ("model", i), &mut m.model, &MODELS, "role's / lead's");
                wrap_before_combo(ui, "Effort", if m.effort.is_empty() { "role's / lead's" } else { &m.effort });
                ui.label("Effort");
                pick(ui, ("effort", i), &mut m.effort, &EFFORTS, "role's / lead's");
                // Members are laid out left to right in this order, so these move the node in the graph.
                if ui.add_enabled(i > 0, egui::Button::new("◀")).on_hover_text("Move left in the graph").clicked() {
                    swap = Some(i - 1);
                }
                if ui.add_enabled(i < last, egui::Button::new("▶")).on_hover_text("Move right in the graph").clicked() {
                    swap = Some(i);
                }
                if ui.button("Remove").clicked() {
                    remove = Some(i);
                }
            });
            if m.override_prompt {
                summary_field(ui, &mut m.summary, true);
                ui.add(
                    egui::TextEdit::multiline(&mut m.instructions)
                        .hint_text("What this agent does and must not do")
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
            } else {
                summary_field(ui, &mut m.role_summary(&team_roles).to_string(), false);
                let mut shown = m.prompt(&team_roles).to_string();
                ui.add_enabled(false, egui::TextEdit::multiline(&mut shown).hint_text("This role has no prompt").desired_rows(2).desired_width(f32::INFINITY));
            }
        });
    }
    if let Some(i) = swap {
        team.members.swap(i, i + 1);
    }
    if let Some(i) = remove {
        team.members.remove(i);
    }
    ui.horizontal_wrapped(|ui| {
        for role in Role::ALL {
            if ui.button(format!("+ {}", role.label())).clicked() {
                add_member(team, Member::new(&format!("{} {}", role.label(), team.members.len() + 1), role));
            }
        }
        for r in team_roles.iter().filter(|r| !r.name.trim().is_empty() && !Role::ALL.iter().any(|b| b.label() == r.name.trim())) {
            if ui.button(format!("+ {}", r.name.trim())).clicked() {
                let mut m = Member::new(&format!("{} {}", r.name.trim(), team.members.len() + 1), Role::Custom);
                m.team_role = r.name.trim().to_string();
                add_member(team, m);
            }
        }
    });
}

/// A dropdown over `options`, where "" is shown as `unset`.
/// In a `horizontal_wrapped` row, starts a new line unless `label` and a ComboBox showing `selected` fit on this one.
/// A ComboBox only allocates its size after laying itself out, so the row cannot wrap it: it would run past the
/// panel's edge and widen everything below it, which then wraps text to that wider, clipped width.
fn wrap_before_combo(ui: &mut egui::Ui, label: &str, selected: &str) {
    let text_width = |text: &str, style| egui::WidgetText::from(text).into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style).size().x;
    let s = ui.spacing();
    let combo = (text_width(selected, egui::TextStyle::Button) + s.icon_spacing + s.icon_width + 2.0 * s.button_padding.x).max(s.combo_width);
    let label = if label.is_empty() { 0.0 } else { text_width(label, egui::TextStyle::Body) + s.item_spacing.x };
    // Not `available_width()`: in a wrapping row that is the whole row's width, wherever the cursor is.
    let left = ui.max_rect().right() - ui.cursor().min.x;
    let line_start = ui.cursor().min.x <= ui.max_rect().min.x + 0.5;
    if !line_start && left < label + combo {
        ui.end_row();
    }
}

fn pick(ui: &mut egui::Ui, id: impl egui::AsIdSalt, value: &mut String, options: &[&str], unset: &str) {
    let shown = if value.is_empty() { unset } else { value.as_str() }.to_string();
    egui::ComboBox::from_id_salt(id).selected_text(shown).show_ui(ui, |ui| {
        for o in options {
            ui.selectable_value(value, o.to_string(), if o.is_empty() { unset } else { o });
        }
    });
}

fn roles_editor(ui: &mut egui::Ui, team: &mut Team) {
    let servers = mcp::available_cached(&team.working_dir());
    ui.weak("Default prompts for this team's agents. An agent uses its role's prompt, model and effort here, and follows edits to them, unless \"Override role prompt\" is ticked on it in Design. A role named Developer, QA or Reviewer replaces that built-in role's prompt.");
    let mut remove = None;
    let mut renamed = None;
    for (i, r) in team.roles.iter_mut().enumerate() {
        let before = r.name.trim().to_string();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            // Wraps onto more lines when the panel is narrow, as the Agents cards do.
            ui.horizontal_wrapped(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut r.name).desired_width(180.0));
                if r.name.trim() != before {
                    renamed = Some((before.clone(), r.name.trim().to_string()));
                }
                wrap_before_combo(ui, "Model", if r.model.is_empty() { "lead's" } else { &r.model });
                ui.label("Model");
                pick(ui, ("role_model", i), &mut r.model, &MODELS, "lead's");
                wrap_before_combo(ui, "Effort", if r.effort.is_empty() { "lead's" } else { &r.effort });
                ui.label("Effort");
                pick(ui, ("role_effort", i), &mut r.effort, &EFFORTS, "lead's");
                if ui.button("Delete").clicked() {
                    remove = Some(i);
                }
            });
            summary_field(ui, &mut r.summary, true);
            ui.add(
                egui::TextEdit::multiline(&mut r.prompt)
                    .hint_text("The default prompt: what an agent in this role does and must not do")
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            mcp_picker(ui, i, r, &servers);
        });
    }
    // Agents follow their role across a rename.
    if let Some((old, new)) = renamed {
        for m in team.members.iter_mut().filter(|m| !old.is_empty() && m.team_role == old) {
            m.team_role = new.clone();
        }
    }
    if let Some(i) = remove {
        team.roles.remove(i);
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("+ Role").clicked() {
            team.roles.push(team::TeamRole::new(&format!("Role {}", team.roles.len() + 1), ""));
        }
        // Starting points: copies of the built-in roles, skipped once a role of that name exists.
        for builtin in Role::ALL.into_iter().filter(|r| *r != Role::Custom) {
            if !team.roles.iter().any(|r| r.name == builtin.label())
                && ui.button(format!("+ {}", builtin.label())).on_hover_text("Copy the built-in role").clicked()
            {
                team.roles.push(team::TeamRole::builtin(builtin));
            }
        }
    });
}

/// "All" or a checklist of the servers the role's agents load. Takes effect when an agent next starts.
fn mcp_picker(ui: &mut egui::Ui, i: usize, role: &mut team::TeamRole, servers: &[mcp::Server]) {
    let mut all = role.mcp_servers.is_none();
    ui.horizontal(|ui| {
        ui.label("MCP servers");
        if ui.checkbox(&mut all, "All").on_hover_text("Load every MCP server Claude Code would, as a normal session does").changed() {
            // Unticking starts from the full list, so the user only unticks what the role doesn't need.
            role.mcp_servers = if all { None } else { Some(servers.iter().map(|s| s.name.clone()).collect()) };
        }
    });
    let Some(selected) = role.mcp_servers.as_mut() else { return };
    let n = selected.iter().filter(|n| servers.iter().any(|s| s.name == **n)).count();
    egui::CollapsingHeader::new(format!("{n} of {} servers selected", servers.len())).id_salt(("role_mcp", i)).show(ui, |ui| {
        ui.weak("Applies when an agent next starts. Picking a claude.ai connector starts every server and hides the tools of the unpicked ones; otherwise unpicked servers don't start at all.");
        ui.horizontal_wrapped(|ui| {
            for s in servers {
                let mut on = selected.contains(&s.name);
                if ui.checkbox(&mut on, &s.name).on_hover_text(format!("{} server", s.source)).changed() {
                    if on { selected.push(s.name.clone()) } else { selected.retain(|n| *n != s.name) }
                }
            }
        });
    });
}

fn routines_editor(ui: &mut egui::Ui, team: &mut Team) {
    use team::{Routine, Schedule};
    ui.weak("Prompts sent to the lead on a schedule, while the app and the lead are running. Missed runs are skipped.");
    let mut remove = None;
    for (i, r) in team.routines.iter_mut().enumerate() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut r.name).desired_width(140.0));
                ui.checkbox(&mut r.enabled, "Enabled");
                ui.weak(if r.last_run == 0 { "never run".to_string() } else { format!("last run {}", history::format_time(r.last_run)) });
                if ui.button("Remove").clicked() {
                    remove = Some(i);
                }
            });
            ui.horizontal_wrapped(|ui| {
                let every = matches!(r.schedule, Schedule::Every { .. });
                egui::ComboBox::from_id_salt(("schedule", i)).selected_text(if every { "Every" } else { "Daily at" }).show_ui(ui, |ui| {
                    if ui.selectable_label(every, "Every").clicked() && !every {
                        r.schedule = Schedule::Every { n: 1, hours: true };
                    }
                    if ui.selectable_label(!every, "Daily at").clicked() && every {
                        r.schedule = Schedule::Daily { hour: 9, minute: 0, days: [true, true, true, true, true, false, false] };
                    }
                });
                match &mut r.schedule {
                    Schedule::Every { n, hours } => {
                        ui.add(egui::DragValue::new(n).range(1..=999));
                        wrap_before_combo(ui, "", "minutes");
                        egui::ComboBox::from_id_salt(("unit", i)).selected_text(if *hours { "hours" } else { "minutes" }).show_ui(ui, |ui| {
                            ui.selectable_value(hours, false, "minutes");
                            ui.selectable_value(hours, true, "hours");
                        });
                    }
                    Schedule::Daily { hour, minute, days } => {
                        ui.add(egui::DragValue::new(hour).range(0..=23).custom_formatter(|v, _| format!("{v:02}")));
                        ui.label(":");
                        ui.add(egui::DragValue::new(minute).range(0..=59).custom_formatter(|v, _| format!("{v:02}")));
                        for (day, on) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].iter().zip(days.iter_mut()) {
                            ui.checkbox(on, *day);
                        }
                    }
                }
            });
            ui.add(
                egui::TextEdit::multiline(&mut r.prompt)
                    .hint_text("What the lead should do each time, e.g. Check the open PRs and report their CI status.")
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            );
        });
    }
    if let Some(i) = remove {
        team.routines.remove(i);
    }
    if ui.button("+ Routine").clicked() {
        team.routines.push(Routine::new(&format!("Routine {}", team.routines.len() + 1)));
    }
}

/// The team's actions, each with buttons to run, edit and delete it, and a button to create one.
fn actions_tab(ui: &mut egui::Ui, team: &mut Team, edit: &mut Option<ActionEdit>, run: &mut Option<ActionRun>) {
    ui.heading("Actions");
    ui.add(
        egui::Label::new(
            egui::RichText::new("Prompts you send to the team lead with ▶, after filling in their fields. Write {{key}} in a prompt where a field's value goes.").weak(),
        )
        .wrap(),
    );
    ui.add_space(4.0);
    let confirm_id = ui.make_persistent_id(("delete_action", &team.id));
    let mut confirm: Option<usize> = ui.data(|d| d.get_temp(confirm_id)).flatten();
    let mut remove = None;
    for (i, action) in team.actions.iter().enumerate() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if ui.button("▶").on_hover_text("Run this action").clicked() {
                    *run = Some(ActionRun { team: team.id.clone(), index: i, values: action.fields.iter().map(|f| f.kind.initial_value()).collect() });
                }
                ui.strong(&action.name);
                if !action.fields.is_empty() {
                    let keys: Vec<&str> = action.fields.iter().map(|f| f.key.as_str()).collect();
                    ui.weak(format!("({})", keys.join(", ")));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if confirm == Some(i) {
                        if ui.small_button("No").clicked() {
                            confirm = None;
                        }
                        if ui.small_button("Yes").clicked() {
                            remove = Some(i);
                            confirm = None;
                        }
                        ui.label("Delete?");
                    } else {
                        if ui.small_button("🗑").on_hover_text("Delete this action").clicked() {
                            confirm = Some(i);
                        }
                        if ui.small_button("✏").on_hover_text("Edit this action").clicked() {
                            *edit = Some(ActionEdit { team: team.id.clone(), index: Some(i), action: action.clone(), error: None });
                        }
                    }
                });
            });
            let first = action.prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            ui.add(egui::Label::new(egui::RichText::new(first).weak()).truncate());
        });
    }
    if let Some(i) = remove {
        team.actions.remove(i);
    }
    ui.data_mut(|d| d.insert_temp(confirm_id, confirm));
    if team.actions.is_empty() {
        ui.weak("No actions yet.");
    }
    ui.add_space(4.0);
    if ui.button("+ New action").clicked() {
        *edit = Some(ActionEdit { team: team.id.clone(), index: None, action: team::Action::default(), error: None });
    }
}

/// The Actions tab's dialogs: creating or editing an action, and filling in one's fields to send it to the lead.
fn action_dialogs(ctx: &egui::Context, f: &mut Factory, messages: &mut Vec<(String, String)>) {
    use team::{ActionField, FieldKind};
    let escape = || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if let Some(form) = &mut f.action_edit {
        let Some(team) = f.store.teams.iter_mut().find(|t| t.id == form.team) else {
            f.action_edit = None;
            return;
        };
        let (mut save, mut cancel) = (false, false);
        // Not closed by a click outside, so a stray click does not lose the edits.
        egui::Modal::new("action_edit".into()).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(if form.index.is_some() { "Edit action" } else { "New action" });
            ui.add_space(4.0);
            let a = &mut form.action;
            egui::Grid::new("action_form").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut a.name).hint_text("e.g. Fix an issue").desired_width(f32::INFINITY));
                ui.end_row();
                ui.label("Prompt");
                egui::ScrollArea::vertical().id_salt("action_prompt").max_height(200.0).show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut a.prompt)
                            .hint_text("e.g. Fix issue {{issue}} and open a PR.")
                            .desired_rows(5)
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.end_row();
            });
            ui.add_space(6.0);
            ui.strong("Fields");
            if a.fields.is_empty() {
                ui.weak("None: the prompt is sent as it is.");
            }
            let mut remove = None;
            egui::ScrollArea::vertical().id_salt("action_fields").max_height(240.0).show(ui, |ui| {
                for (i, field) in a.fields.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut field.label).hint_text("Label").desired_width(150.0));
                        ui.add(egui::TextEdit::singleline(&mut field.key).hint_text("key").desired_width(110.0)).on_hover_text("Write {{key}} in the prompt where the value goes.");
                        egui::ComboBox::from_id_salt(("field_kind", i)).selected_text(field.kind.label()).show_ui(ui, |ui| {
                            for kind in FieldKind::ALL {
                                ui.selectable_value(&mut field.kind, kind, kind.label());
                            }
                        });
                        if ui.small_button("🗙").on_hover_text("Remove this field").clicked() {
                            remove = Some(i);
                        }
                    });
                }
            });
            if let Some(i) = remove {
                a.fields.remove(i);
            }
            if ui.button("+ Field").clicked() {
                let n = (1..).find(|n| a.fields.iter().all(|f| f.key.trim() != format!("field{n}"))).unwrap();
                a.fields.push(ActionField { label: format!("Field {n}"), key: format!("field{n}"), kind: FieldKind::Text });
            }
            ui.add_space(6.0);
            if let Some(e) = &form.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.separator();
            ui.horizontal(|ui| {
                save = ui.button("Save").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save {
            match form.action.problem() {
                Some(e) => form.error = Some(e),
                None => {
                    let mut action = form.action.clone();
                    action.name = action.name.trim().into();
                    action.fields.iter_mut().for_each(|f| f.key = f.key.trim().into());
                    match form.index.filter(|&i| i < team.actions.len()) {
                        Some(i) => team.actions[i] = action,
                        None => team.actions.push(action),
                    }
                    f.action_edit = None;
                }
            }
        } else if cancel || escape() {
            f.action_edit = None;
        }
        return;
    }

    let Some(run) = &mut f.action_run else { return };
    let Some(team) = f.store.teams.iter().find(|t| t.id == run.team) else {
        f.action_run = None;
        return;
    };
    let Some(action) = team.actions.get(run.index) else {
        f.action_run = None;
        return;
    };
    run.values.resize_with(action.fields.len(), String::new);
    let lead = (team.name.clone(), team.lead_name());
    let lead_running = f.running.get(&lead).is_some_and(|a| a.status() != Status::Exited);
    let (mut execute, mut cancel) = (false, false);
    let response = egui::Modal::new("action_run".into()).show(ctx, |ui| {
        ui.set_width(480.0);
        ui.heading(&action.name);
        ui.add_space(4.0);
        if !action.fields.is_empty() {
            egui::Grid::new("action_values").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for (field, value) in action.fields.iter().zip(run.values.iter_mut()) {
                    let label = if field.label.trim().is_empty() { field.key.as_str() } else { field.label.as_str() };
                    match field.kind {
                        FieldKind::Checkbox => {
                            ui.label("");
                            let mut on = value == "true";
                            if ui.checkbox(&mut on, label).changed() {
                                *value = on.to_string();
                            }
                        }
                        FieldKind::Text => {
                            ui.label(label);
                            ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY));
                        }
                        FieldKind::Multiline => {
                            ui.label(label);
                            ui.add(egui::TextEdit::multiline(value).desired_rows(3).desired_width(f32::INFINITY));
                        }
                    }
                    ui.end_row();
                }
            });
            ui.add_space(4.0);
        }
        egui::CollapsingHeader::new("Message to the lead").default_open(action.fields.is_empty()).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("action_preview").max_height(160.0).show(ui, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(action.render(&run.values)).weak()).wrap());
            });
        });
        ui.separator();
        ui.horizontal(|ui| {
            execute = ui.add_enabled(lead_running, egui::Button::new("Execute")).clicked();
            cancel = ui.button("Cancel").clicked();
            if !lead_running {
                ui.weak("Start the team in the Chat tab to run actions.");
            }
        });
    });
    if execute && let Some(agent) = f.running.get_mut(&lead) {
        agent.send(&action.render(&run.values), &[]);
        messages.push((scene::YOU.to_string(), lead.1.clone()));
        f.chat_with = lead.1;
        f.history.open = false;
        f.view = View::Chat;
        f.action_run = None;
    } else if cancel || response.should_close() {
        f.action_run = None;
    }
}

/// Names of the team's secrets, with masked fields to add or replace a value; stored values are never shown.
/// Returns a status line after a keychain operation.
fn secrets_editor(ui: &mut egui::Ui, team: &mut Team, form: &mut SecretForm, store: &dyn secrets::SecretStore) -> Option<String> {
    ui.add(egui::Label::new(egui::RichText::new("Passwords and tokens the team's agents fetch when they need one. Values stay in the OS keychain and are never shown again.").weak()).wrap());
    let mut status = None;
    let mut done = |r: Result<(), String>, ok: String| status = Some(r.map_or_else(|e| format!("Secret not saved: {e}"), |()| ok));
    let mut delete = None;
    let mut hint = "";
    for name in &team.secrets {
        ui.horizontal_wrapped(|ui| {
            ui.monospace(name);
            ui.weak("••••••••");
            match &mut form.editing {
                Some((editing, value)) if editing == name => {
                    let field = ui.add(egui::TextEdit::singleline(value).password(true).hint_text("New value").desired_width(200.0));
                    let save = ui.add_enabled(!value.is_empty(), egui::Button::new("Save")).clicked()
                        || (field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !value.is_empty());
                    if save {
                        done(store.set(&team.id, name, value), format!("Secret {name} updated"));
                        form.editing = None;
                    } else if ui.button("Cancel").clicked() {
                        form.editing = None;
                    }
                }
                _ => {
                    if ui.button("Change value").clicked() {
                        form.editing = Some((name.clone(), String::new()));
                    }
                    if ui.button("Delete").clicked() {
                        delete = Some(name.clone());
                    }
                }
            }
        });
    }
    if let Some(name) = delete {
        let r = secrets::remove(store, team, &name);
        done(r, format!("Secret {name} deleted"));
    }
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::TextEdit::singleline(&mut form.name).hint_text("Name, e.g. GITHUB_TOKEN").desired_width(180.0));
        let field = ui.add(egui::TextEdit::singleline(&mut form.value).password(true).hint_text("Value").desired_width(200.0));
        let name = form.name.trim().to_string();
        let taken = team.secrets.contains(&name);
        let ready = secrets::valid_name(&name) && !taken && !form.value.is_empty();
        let add = ui.add_enabled(ready, egui::Button::new("+ Secret")).clicked() || (ready && field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
        if add {
            let r = secrets::put(store, team, &name, &form.value);
            if r.is_ok() {
                *form = SecretForm::default();
            }
            done(r, format!("Secret {name} saved to the OS keychain"));
        }
        hint = if taken {
            "A secret with this name exists: use its Change value."
        } else if !name.is_empty() && !secrets::valid_name(&name) {
            "Names use letters, digits, _ - and . only."
        } else {
            ""
        };
    });
    // Below the row: at the end of it, the panel's edge clips it.
    if !hint.is_empty() {
        ui.add(egui::Label::new(egui::RichText::new(hint).weak()).wrap());
    }
    status
}

fn prompt_preview(ui: &mut egui::Ui, team: &Team) {
    let mut text = prompt::render(team);
    if ui.button("Copy").on_hover_text("Copy the prompt to the clipboard").clicked() {
        ui.ctx().copy_text(text.clone());
    }
    // Wrapped to the panel: a long line no longer runs under the Tasks panel.
    ui.add(egui::TextEdit::multiline(&mut text).code_editor().interactive(false).desired_width(ui.available_width()));
}

/// The chat panel's share of the app state.
struct Chat<'a> {
    views: &'a mut HashMap<(String, String), chat_log::View>,
    running: &'a mut Running,
    tags: &'a mut HashMap<String, String>,
    handoffs: &'a mut handoff::Handoffs,
    planner: &'a mut sessions::Planner,
    ledger: &'a mut ledger::Ledger,
    board: &'a tasks::Board,
    workspaces: &'a mut worktree::Workspaces,
    chat_with: &'a mut String,
    draft: &'a mut String,
    attachments: &'a mut Vec<std::path::PathBuf>,
    /// Set when Stop team is clicked.
    stop: &'a mut bool,
}

/// Tallest the chat input grows before it scrolls inside.
const CHAT_INPUT_MAX_HEIGHT: f32 = 160.0;

fn chat_view(ui: &mut egui::Ui, team: &mut Team, chat: Chat, hv: &mut HistoryView, past: &[PastSession], messages: &mut Vec<(String, String)>) {
    let Chat { views, running, tags, handoffs, planner, ledger, board, workspaces, chat_with, draft, attachments, stop } = chat;
    let team_running = running.keys().any(|(t, _)| *t == team.name);
    ui.horizontal(|ui| {
        if team_running {
            *stop = ui.button("Stop team").clicked();
        } else if ui.add_enabled(!team.members.is_empty(), egui::Button::new("Start team")).clicked() {
            start_team(team, running, tags, planner);
        }
        ui.label("Permissions");
        ui.add_enabled_ui(!team_running, |ui| {
            egui::ComboBox::from_id_salt("perm").selected_text(&team.permission_mode).show_ui(ui, |ui| {
                for mode in team::PERMISSION_MODES {
                    ui.selectable_value(&mut team.permission_mode, mode.to_string(), mode);
                }
            });
        })
        .response
        .on_hover_text("The agents run without a terminal, so nobody can answer a permission prompt: anything the mode does not allow is denied.");
        ui.add(egui::Label::new(egui::RichText::new(format!("in {}", team.working_dir())).weak()).truncate());
    });

    let lead = team.lead_name();
    if *chat_with != lead && team.members.iter().all(|m| m.name != *chat_with) {
        *chat_with = lead.clone();
    }

    ui.horizontal(|ui| {
        ui.selectable_value(chat_with, lead.clone(), "Lead");
        for m in &team.members {
            ui.selectable_value(chat_with, m.name.clone(), &m.name);
        }
        ui.separator();
        if ui.toggle_value(&mut hv.open, "🕘 History").on_hover_text("This agent's past conversations").clicked() {
            hv.for_key = None;
        }
    });
    if team_running {
        let session = running.get(&(team.name.clone(), chat_with.clone())).and_then(|a| a.session_id());
        usage_view::line(ui, ledger.book(team), if *chat_with == lead { "Lead" } else { chat_with }, session.as_deref());
    }
    let key = (team.name.clone(), chat_with.clone());
    if hv.open {
        let live = running.get(&key);
        if let Some((summary, entries)) = history_view(ui, team, &key.1, past, hv, live.and_then(|a| a.session_id()), live.and_then(unrest)) {
            let why = "Reopened from the history".into();
            let restart = sessions::Restart { team: team.name.clone(), agent: key.1.clone(), resume: Some(summary.id), raised: planner.raised(&key), why, ..Default::default() };
            sessions::restart_by_hand(team, restart, Some(entries), running, tags, planner, ledger, board, workspaces);
            hv.open = false;
            hv.viewing = None;
        }
        return;
    }
    // Without its agent a chat is not shown: let go of its text.
    views.retain(|(team, agent), _| team.is_empty() || running.contains_key(&(team.clone(), agent.clone())));
    let Some(agent) = running.get_mut(&key) else {
        ui.label(if team_running {
            "This agent is not running. Stop and start the team to add it."
        } else {
            "Start the team to talk to its agents."
        });
        return;
    };

    let mut restart = session_line(ui, team, &key.1, agent, planner.raised(&key));
    // Declared before the log so the log takes what is left; the input grows with its text up to a limit, then scrolls.
    egui::Panel::bottom("chat_input_panel").frame(egui::Frame::NONE).show(ui, |ui| {
        ui.separator();
        let temp = std::env::temp_dir();
        let mut removed = None;
        ui.horizontal_wrapped(|ui| {
            for (i, path) in attachments.iter().enumerate() {
                let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                ui.label(format!("📎 {name}")).on_hover_text(path.display().to_string());
                if ui.small_button("🗙").on_hover_text("Remove this attachment").clicked() {
                    removed = Some(i);
                }
            }
        });
        if let Some(i) = removed {
            attach::remove(attachments, i, &temp);
        }
        ui.horizontal(|ui| {
            let edit_id = ui.make_persistent_id("chat_input");
            paste_attachments(ui, edit_id, attachments, &temp);
            let picked = skill_popup_keys(ui, edit_id, draft, &agent.commands());
            let edit = egui::TextEdit::multiline(draft)
                .id(edit_id)
                .hint_text(format!("Message {} (Enter to send, Shift+Enter for a new line, / for skills, Ctrl+V to attach)", key.1))
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter));
            // The scroll area keeps the caret in view once the text is taller than the limit.
            let response = egui::ScrollArea::vertical()
                .id_salt("chat_input_scroll")
                .max_height(CHAT_INPUT_MAX_HEIGHT)
                .max_width(ui.available_width() - 70.0)
                .auto_shrink([false, true])
                .show(ui, |ui| ui.add(edit))
                .inner;
            input_menu(&response, draft);
            skill_popup(ui, &response, draft, picked);
            let enter = response.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
            if (ui.button("Send").clicked() || enter) && !(draft.trim().is_empty() && attachments.is_empty()) {
                agent.send(draft.trim(), attachments);
                messages.push((scene::YOU.to_string(), key.1.clone()));
                draft.clear();
                attachments.clear();
                response.request_focus();
            }
        });
    });

    let (working, exited, at_rest) = (agent.status() == Status::Working, agent.status() == Status::Exited, agent.at_rest());
    let again = exited.then(|| start_again(team, &key.1, agent, planner.raised(&key)));
    let tag = tags.get(&team.name).map_or("", |t| t.as_str());
    let view = views.entry(key.clone()).or_insert_with(chat_log::View::live);
    agent.log(|log| view.follow(log));
    let entry = |ui: &mut egui::Ui, entry: &Entry, sends: &Sends| {
        chat_entry(ui, &key.1, entry, tag, sends);
        if let Entry::Send(attempt) = entry {
            handoffs.retry_button(ui, agent, &key.1, attempt, sends);
        }
    };
    view.show(ui, true, entry, |ui| {
        if working {
            ui.weak(format!("{} is working…", key.1));
        }
        if let Some(again) = again {
            ui.colored_label(state_color(ui, NodeState::Failed), format!("{} is stopped.", key.1));
            ui.horizontal(|ui| {
                for (label, hover, choice) in again {
                    if ui.button(label).on_hover_text(hover).clicked() {
                        restart = Some(choice);
                    }
                }
            });
        }
        for offer in planner.offers(&key) {
            ui.label(if offer.done == offer.task {
                format!("Task #{} was reopened. Another session of this agent completed it.", offer.task)
            } else {
                format!("Task #{} follows task #{}, which another session of this agent completed.", offer.task, offer.done)
            });
            let button = ui
                .add_enabled(at_rest || exited, egui::Button::new(format!("Resume the session of task #{}", offer.done)))
                .on_hover_text("Restart this agent on that session. Until you do, it keeps the one it is on.")
                .on_disabled_hover_text("Once the agent is at rest.");
            if button.clicked() {
                restart = Some(sessions::take_offer(team, &key.1, offer));
            }
        }
    });
    if let Some(r) = restart {
        sessions::restart_by_hand(team, r, None, running, tags, planner, ledger, board, workspaces);
    }
}

/// Why the user is not to restart the agent now. Nothing is lost by restarting one that is stopped.
fn unrest(agent: &Agent) -> Option<String> {
    let busy = agent.busy().filter(|_| agent.status() != Status::Exited)?;
    Some(format!("Once the agent is at rest. {busy}"))
}

/// When the agent goes on to another session, and the button to do so now. Returns the restart when that is clicked.
fn session_line(ui: &mut egui::Ui, team: &Team, name: &str, agent: &Agent, raised: bool) -> Option<sessions::Restart> {
    ui.horizontal_wrapped(|ui| {
        if name == team.lead_name() {
            ui.weak("Sessions: the lead keeps its own").on_hover_text("The team's session policy is for its other agents.");
        } else {
            ui.weak(format!("Sessions: {}", team.sessions.label())).on_hover_text(team.sessions.explained());
        }
        if agent.raised {
            ui.weak(format!("· on {}", team.escalate_to)).on_hover_text("The team's stronger model, for a task that failed QA twice in a row.");
        }
        let busy = unrest(agent);
        let button = ui
            .add_enabled(busy.is_none(), egui::Button::new("New session").small())
            .on_hover_text("Restart this agent without what it remembers. The chat stays here, and the old session in History.")
            .on_disabled_hover_text(busy.unwrap_or_default());
        button.clicked().then(|| new_session(team, name, agent, raised))
    })
    .inner
}

/// The restart on a new session that the user asks for. One that never got to read what it was restarted for is told again.
fn new_session(team: &Team, name: &str, agent: &Agent, raised: bool) -> sessions::Restart {
    let task = agent.given.clone().filter(|_| agent.context().is_none()).map(|(task, _)| task);
    let prompt = task.as_deref().map(sessions::next_prompt);
    sessions::Restart { team: team.name.clone(), agent: name.into(), raised, why: "New session, as you asked".into(), task, prompt, ..Default::default() }
}

/// The ways on from an agent that stopped or did not start: (label, hover, restart).
fn start_again(team: &Team, name: &str, agent: &Agent, raised: bool) -> Vec<(&'static str, &'static str, sessions::Restart)> {
    let mut ways = vec![("New session", "Start this agent without what it remembers. The chat stays here.", new_session(team, name, agent, raised))];
    if let Some(session) = agent.conversation() {
        let (task, prompt) = agent.given.clone().filter(|_| agent.context().is_none()).unzip();
        let restart = sessions::Restart { team: team.name.clone(), agent: name.into(), resume: Some(session), raised, why: "Started again on the same session".into(), task, prompt, spot: None };
        ways.insert(0, ("Start again", "Start this agent on the same session, so it goes on where it left off", restart));
    }
    ways
}

/// Right-click menu of the chat input: Copy for its selected text, and Paste.
fn input_menu(response: &egui::Response, draft: &str) {
    response.context_menu(|ui| {
        let selected = egui::TextEdit::load_state(ui.ctx(), response.id)
            .and_then(|s| s.cursor.char_range())
            .map(|r| r.slice_str(draft).to_string())
            .filter(|t| !t.is_empty());
        if ui.add_enabled(selected.is_some(), egui::Button::new("Copy")).clicked()
            && let Some(t) = selected
        {
            ui.ctx().copy_text(t);
        }
        if ui.button("Paste").clicked() {
            // Done next frame by `paste_attachments`, once the input has its focus back.
            ui.memory_mut(|m| m.request_focus(response.id));
            ui.data_mut(|d| d.insert_temp(response.id.with("menu_paste"), true));
        }
    });
}

/// On Ctrl+V or the context menu's Paste in the chat input, turns copied files or a raw image into attachments
/// instead of pasted text. Runs before the text field, so it can drop the text egui would otherwise insert (file
/// managers also put the files' URIs or paths there).
fn paste_attachments(ui: &mut egui::Ui, edit_id: egui::Id, attachments: &mut Vec<std::path::PathBuf>, temp: &std::path::Path) {
    let from_menu = ui.data_mut(|d| d.remove_temp::<bool>(edit_id.with("menu_paste"))).unwrap_or(false);
    // The menu has no key event behind it: feed the clipboard text in as the paste Ctrl+V would bring.
    if from_menu && let Some(t) = arboard::Clipboard::new().ok().and_then(|mut cb| cb.get_text().ok()) {
        ui.input_mut(|i| i.events.push(egui::Event::Paste(t)));
    }
    let pasting = from_menu || (ui.memory(|m| m.has_focus(edit_id)) && ui.input(|i| i.modifiers.command && i.key_pressed(Key::V)));
    if !pasting {
        return;
    }
    let text = ui.input(|i| {
        i.events.iter().find_map(|e| match e {
            egui::Event::Text(t) | egui::Event::Paste(t) => Some(t.clone()),
            _ => None,
        })
    });
    let Some(paste) = attach::read_clipboard().or(text.map(attach::Paste::Text)) else { return };
    match attach::attachments(paste, temp) {
        Ok(files) if files.is_empty() => {}
        Ok(files) => {
            attachments.extend(files);
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_))));
        }
        Err(e) => eprintln!("Could not attach the pasted image: {e}"),
    }
}

/// The "/word" being typed at the end of the draft, as (byte offset of the "/", lowercase query), when the "/"
/// starts the draft or follows whitespace.
/// shortcut: looks at the end of the draft, not the cursor; track the cursor if people edit mid-text.
fn slash_query(draft: &str) -> Option<(usize, String)> {
    let word = draft.rsplit(char::is_whitespace).next()?;
    Some((draft.len() - word.len(), word.strip_prefix('/')?.to_lowercase()))
}

/// Popup state kept in egui memory between frames.
#[derive(Clone, Default)]
struct SkillPopup {
    /// Commands matching the current query, prefix matches first.
    matches: Vec<(String, String)>,
    selected: usize,
    /// The draft as it was when Esc closed the popup; it stays closed until the draft changes.
    dismissed: Option<String>,
    /// The draft last frame, to reset the selection when the query changes.
    last_draft: String,
    open: bool,
    /// The selection moved with the keyboard this frame: bring it into view.
    scroll: bool,
}

/// Runs before the chat input so the arrows, Tab, Enter and Esc go to the popup instead of the text field.
/// Returns the command picked with the keyboard.
fn skill_popup_keys(ui: &mut egui::Ui, edit_id: egui::Id, draft: &str, commands: &[(String, String)]) -> Option<String> {
    let popup_id = edit_id.with("skills");
    let mut p: SkillPopup = ui.data(|d| d.get_temp(popup_id)).unwrap_or_default();
    if p.last_draft != draft {
        p.selected = 0;
        p.dismissed = None;
        p.last_draft = draft.to_string();
    }
    p.matches = match slash_query(draft) {
        Some((_, q)) => {
            let mut m: Vec<_> = commands.iter().filter(|(name, _)| name.to_lowercase().contains(&q)).cloned().collect();
            m.sort_by_key(|(name, _)| !name.to_lowercase().starts_with(&q));
            m
        }
        None => Vec::new(),
    };
    let focused = ui.memory(|m| m.has_focus(edit_id));
    p.open = focused && !p.matches.is_empty() && p.dismissed.is_none();
    let mut picked = None;
    p.scroll = false;
    if p.open {
        let n = p.matches.len();
        p.selected = p.selected.min(n - 1);
        ui.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                p.selected = (p.selected + 1) % n;
                p.scroll = true;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                p.selected = (p.selected + n - 1) % n;
                p.scroll = true;
            }
            if i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::Enter) {
                picked = Some(p.matches[p.selected].0.clone());
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                p.dismissed = Some(draft.to_string());
                p.open = false;
            }
        });
        // egui already queued a Tab focus move at the start of the frame; cancel it so the cursor stays in the input.
        if picked.is_some() {
            ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
    }
    ui.data_mut(|d| d.insert_temp(popup_id, p));
    picked
}

/// Draws the skill list above the chat input and inserts the picked command ("/name ") in place of the query.
fn skill_popup(ui: &mut egui::Ui, input: &egui::Response, draft: &mut String, mut picked: Option<String>) {
    let popup_id = input.id.with("skills");
    let p: SkillPopup = ui.data(|d| d.get_temp(popup_id)).unwrap_or_default();
    if p.open && picked.is_none() {
        egui::Area::new(popup_id)
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::LEFT_BOTTOM)
            .fixed_pos(input.rect.left_top())
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(input.rect.width());
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for (i, (name, description)) in p.matches.iter().enumerate() {
                            let line = description.lines().next().unwrap_or("");
                            let line: String = line.chars().take(100).collect();
                            let text = egui::RichText::new(format!("/{name}  {line}"));
                            let item = ui.add(egui::Button::selectable(i == p.selected, text));
                            if i == p.selected && p.scroll {
                                item.scroll_to_me(None);
                            }
                            if item.clicked() {
                                picked = Some(name.clone());
                            }
                        }
                    });
                });
            });
    }
    let (Some(name), Some((start, _))) = (picked, slash_query(draft)) else { return };
    draft.truncate(start);
    draft.push_str(&format!("/{name} "));
    // Put the cursor after the inserted command, and keep typing there after a click on the list.
    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), input.id) {
        let end = egui::text::CCursor::new(draft.chars().count());
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
        state.store(ui.ctx(), input.id);
    }
    input.request_focus();
}

/// Session names must be unique on the machine: a leftover session or another team's "Developer 1" would
/// make SendMessage ambiguous, so every launch gets its own suffix.
fn new_tag() -> String {
    use std::hash::{BuildHasher, Hasher};
    format!("{:04x}", std::collections::hash_map::RandomState::new().build_hasher().finish() as u16)
}

fn start_team(team: &Team, running: &mut Running, tags: &mut HashMap<String, String>, planner: &sessions::Planner) {
    let tag = new_tag();
    let names = std::iter::once(team.lead_name()).chain(team.members.iter().map(|m| m.name.clone()));
    for name in names {
        let key = (team.name.clone(), name.clone());
        let start = sessions::Restart { agent: name, raised: planner.raised(&key), ..Default::default() };
        if let Some(agent) = sessions::take_seat(team, &tag, start, Log::default()) {
            running.insert(key, agent);
        }
    }
    tags.insert(team.name.clone(), tag);
}

/// Starts the lead or a member as `start` says; None when the team has no such agent. Whatever is the project's, such as
/// its MCP servers, is that of the team folder, also for one that works in another.
fn start_seat(team: &Team, tag: &str, start: &sessions::Restart) -> Option<std::io::Result<Agent>> {
    let name = start.agent.as_str();
    // The lead runs on the team's lead model; each member on its own pick, or the lead's when it has none.
    let dir = team.working_dir();
    let (model, effort, system_prompt, mcp_args) = if name == team.lead_name() {
        (team.lead_model.clone(), team.lead_effort.clone(), prompt::render_lead(team, tag), lead_mcp_args(team))
    } else {
        let m = team.members.iter().find(|m| m.name == name)?;
        let mcp_args = team.role_of(m).and_then(|r| r.mcp_servers.as_ref()).map_or_else(Vec::new, |sel| mcp::launch_args(&mcp::available(&dir), sel));
        (team.runs_on(m, start.raised), team.effort_of(m), prompt::render_member(team, m, tag, start.spot.as_ref()), mcp_args)
    };
    let session_name = prompt::tagged(name.trim(), tag);
    let launch = runner::Launch {
        name: &session_name,
        cwd: start.spot.as_ref().map_or(&dir, |s| &s.cwd),
        model: &model,
        effort: &effort,
        permission_mode: &team.permission_mode,
        system_prompt,
        task_list_id: &team.task_list_id(),
        resume: start.resume.as_deref(),
        mcp_args,
        team_id: &team.id,
    };
    // Bevy redraws every frame, so the reader threads need no wake-up call.
    Some(Agent::start(launch, || {}).inspect_err(|e| eprintln!("could not start {name}: {e}")))
}

/// The lead's extra MCP servers: the remote queue tools when the team's remote link is on (plus the worker-team
/// tools on a master).
fn lead_mcp_args(team: &Team) -> Vec<String> {
    let Some(url) = team.remote.queue_url() else { return Vec::new() };
    let token = remote::token(&team.id).inspect_err(|e| eprintln!("could not read the remote link token: {e}")).ok().flatten();
    queue_mcp::launch_args(&url, &token.unwrap_or_default(), &team.remote.machine_name(), team.remote.mode == remote::Mode::Master)
}

/// Whether a task owner's session name is member `name`'s, under the current launch `tag` or an earlier one: a task
/// keeps the name its owner had when it was taken, across app and team restarts.
fn owned_by(owner: &str, name: &str, tag: &str) -> bool {
    owner == name || (!tag.is_empty() && untag(owner, tag) == name) || history::untag(owner) == name
}

/// The lead or member of `team` a task owner names, under any launch tag.
fn seat_of(team: &Team, owner: &str, tag: &str) -> Option<String> {
    std::iter::once(team.lead_name()).chain(team.members.iter().map(|m| m.name.clone())).find(|n| owned_by(owner, n, tag))
}

/// The History mode of the chat panel. Returns the conversation to reopen, with its entries, when asked.
fn history_view(
    ui: &mut egui::Ui,
    team: &Team,
    agent: &str,
    past: &[PastSession],
    hv: &mut HistoryView,
    live_id: Option<String>,
    busy: Option<String>,
) -> Option<(history::Summary, Log)> {
    let key = (team.name.clone(), agent.to_string());
    if hv.for_key.as_ref() != Some(&key) {
        hv.list = history_list(team, agent, past);
        hv.for_key = Some(key);
        hv.viewing = None;
    }

    if let Some((summary, view)) = &mut hv.viewing {
        let mut back = false;
        let mut reopen = None;
        let live = live_id.as_deref() == Some(summary.id.as_str());
        ui.horizontal(|ui| {
            back = ui.button("← Back").clicked();
            let button = ui
                .add_enabled(!live && busy.is_none(), egui::Button::new("Reopen"))
                .on_hover_text("Restart this agent on this conversation, so it continues where it left off")
                .on_disabled_hover_text(busy.filter(|_| !live).unwrap_or_else(|| "This conversation is the one running now".into()));
            if button.clicked() {
                reopen = Some((summary.clone(), view.log().fork()));
            }
            ui.weak(history::format_time(summary.started_at));
        });
        ui.separator();
        let empty = view.log().len() == 0;
        view.show(ui, live, |ui, entry, sends| chat_entry(ui, agent, entry, "", sends), |ui| {
            if empty {
                ui.weak("Nothing to show: the transcript is empty or unreadable.");
            }
        });
        if back {
            hv.viewing = None;
        }
        return reopen;
    }

    ui.horizontal(|ui| {
        ui.weak(format!("{} past conversations of {agent}", hv.list.len()));
        if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
            hv.for_key = None;
        }
    });
    if hv.list.is_empty() {
        ui.label("No past conversations yet.");
        return None;
    }
    let mut open = None;
    egui::ScrollArea::vertical().id_salt("past_list").auto_shrink(false).show(ui, |ui| {
        for s in &hv.list {
            let mark = if live_id.as_deref() == Some(s.id.as_str()) { "● " } else { "" };
            let preview = if s.preview.is_empty() { "(no messages)" } else { s.preview.as_str() };
            let text = format!("{mark}{}  {preview}", history::format_time(s.started_at));
            let row = ui.add_enabled(s.path.is_some(), egui::Button::selectable(false, text).truncate());
            if row.on_disabled_hover_text("Claude no longer has this transcript").clicked() {
                open = Some(s.clone());
            }
        }
    });
    if let Some(s) = open {
        let log = s.path.as_deref().map(history::load).unwrap_or_default();
        hv.viewing = Some((s, chat_log::View::past(&log)));
    }
    None
}

/// The agent's sessions the app recorded, plus transcripts named after it in the team's folder, newest first.
fn history_list(team: &Team, agent: &str, past: &[PastSession]) -> Vec<history::Summary> {
    let cwd = team.working_dir();
    let mut list = history::discover(&cwd, agent);
    // Another team in the same folder may have an agent of the same name: trust the record over the name.
    list.retain(|s| !past.iter().any(|p| p.id == s.id && (p.team != team.name || p.agent != agent)));
    for p in past.iter().filter(|p| p.team == team.name && p.agent == agent) {
        match list.iter_mut().find(|s| s.id == p.id) {
            Some(s) if !p.preview.is_empty() => s.preview = p.preview.clone(),
            Some(_) => {}
            None => list.push(history::Summary {
                id: p.id.clone(),
                started_at: p.started_at,
                preview: p.preview.clone(),
                path: history::find(&cwd, &p.id),
            }),
        }
    }
    list.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    list
}

/// Removes a launch tag from a session name, or from text that mentions session names.
fn untag(text: &str, tag: &str) -> String {
    text.replace(&format!("-{tag}"), "")
}

/// Gives a long chat the theme's strongest text, and weak text halfway to it, for this ui and its children only.
fn brighten_chat_text(ui: &mut egui::Ui) {
    let visuals = &mut ui.style_mut().visuals;
    let strong = visuals.strong_text_color();
    visuals.weak_text_color = Some(visuals.weak_text_color().lerp_to_gamma(strong, 0.3));
    visuals.widgets.noninteractive.fg_stroke.color = strong;
}

/// The theme's accent: the "You" label, and faintly behind the user's own messages.
fn you_color(ui: &egui::Ui) -> Color32 {
    ui.visuals().hyperlink_color
}

fn chat_entry(ui: &mut egui::Ui, agent: &str, entry: &Entry, tag: &str, sends: &Sends) {
    if let Entry::User(text) = entry {
        let clean = if tag.is_empty() { text.clone() } else { untag(text, tag) };
        ui.add_space(4.0);
        egui::Frame::new().fill(you_color(ui).gamma_multiply(0.12)).corner_radius(4.0).inner_margin(6.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            // What the app itself tells an agent is on record as the user's.
            let (who, clean) = match clean.strip_prefix("[Crewloom] ") {
                Some(text) => ("Crewloom", text),
                None if clean.starts_with("[Remote task ") => ("Crewloom", clean.as_str()),
                None => ("You", clean.as_str()),
            };
            ui.colored_label(you_color(ui), egui::RichText::new(who).strong());
            copy_menu(markdown::show(ui, clean), clean.into());
        });
        return;
    }
    // Agents write each other's tagged session names; the user only knows the plain ones.
    let clean = |t: &str| if tag.is_empty() { t.to_string() } else { untag(t, tag) };
    let tool = |ui: &mut egui::Ui, t: &str| {
        let weak = ui.visuals().weak_text_color();
        copy_menu(links::label(ui, &format!("  ⚙ {}", clean(t)), Some(weak)), clean(t));
    };
    let (who, color, text) = match entry {
        Entry::User(_) => return,
        Entry::Incoming { from, text } => {
            ui.add_space(4.0);
            ui.colored_label(state_color(ui, NodeState::Idle), egui::RichText::new(format!("From {}", clean(from))).strong());
            copy_menu(markdown::show(ui, &clean(text)), clean(text));
            return;
        }
        Entry::Assistant(t) => (agent, state_color(ui, NodeState::Working), t.as_str()),
        Entry::Tool(t) => return tool(ui, t),
        Entry::Send(attempt) => return handoff::show(ui, attempt, sends, &clean),
        Entry::Outcome(o) if sends.draws(o) => return,
        Entry::Outcome(o) => return tool(ui, &o.summary()),
        Entry::Error(t) => ("Error", state_color(ui, NodeState::Failed), t.as_str()),
    };
    ui.add_space(4.0);
    ui.colored_label(color, egui::RichText::new(who).strong());
    copy_menu(markdown::show(ui, &clean(text)), clean(text));
}

/// Right-click menu on a chat message: Copy for its whole text, Copy selection for the text selected in the log.
/// Opens on a right-click anywhere over `response`, even one that only senses hover (a markdown message).
fn copy_menu(response: egui::Response, text: String) {
    let ctx = response.ctx.clone();
    let right_clicked = response.contains_pointer() && ctx.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary));
    let open = right_clicked.then_some(egui::SetOpenCommand::Bool(true));
    let menu = egui::Popup::menu(&response).open_memory(open).at_pointer_fixed().show(|ui| {
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(text);
        }
        let selected = all_selected(ui.ctx()) || ui.ctx().plugin::<egui::text_selection::LabelSelectionState>().lock().has_selection();
        if ui.add_enabled(selected, egui::Button::new("Copy selection")).clicked() {
            // Only egui can read the selected text, on a Copy event; `keep_label_selection` sends one next frame.
            ui.data_mut(|d| d.insert_temp(egui::Id::new(COPY_SELECTION), true));
        }
    });
    if menu.is_some() {
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(OPEN_MENU), true));
    }
}

const COPY_SELECTION: &str = "copy_label_selection";

/// Set by a chat entry whose menu is open, for the list to keep drawing it.
const OPEN_MENU: &str = "chat_open_menu";

/// Draws the chat log with its label text selection surviving a right-click: it cannot change while the right button is
/// involved or a menu is open.
/// Also: Ctrl+A selects the whole log, off-screen text included, until the next click or Esc; and a drag that
/// leaves the log scrolls it, so the selection can grow past the edge.
fn keep_label_selection(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    use egui::{Event, PointerButton::Secondary, text_selection::LabelSelectionState};
    let copying = ui.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(COPY_SELECTION))).unwrap_or(false);
    if copying {
        // Labels gather the selected text on a Copy event; egui copies it at the end of the pass, after any TextEdit.
        ui.input_mut(|i| i.events.push(Event::Copy));
    }
    let keep = ui.input(|i| i.pointer.button_down(Secondary) || i.pointer.button_released(Secondary)) || egui::Popup::is_any_open(ui.ctx());
    LabelSelectionState::keep_selection(ui.ctx(), keep);
    let all = select_all_state(ui, keep);
    LabelSelectionState::select_all(ui.ctx(), all);
    LabelSelectionState::scope(ui.ctx(), Some(ui.id()));
    add(ui);
    LabelSelectionState::scope(ui.ctx(), None);
    LabelSelectionState::select_all(ui.ctx(), false);
    scroll_while_selecting(ui);
}

const SELECT_ALL: &str = "chat_select_all";

/// Whether the whole log is selected: Ctrl+A turns it on (unless a text field has the keyboard, where it selects
/// the field's text), a press or Esc turns it off (`keep`: the right-click menu is in use, leave it).
fn select_all_state(ui: &mut egui::Ui, keep: bool) -> bool {
    let id = egui::Id::new(SELECT_ALL);
    let mut on = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    // Not for the right-click menu, which works on the selection.
    if !keep && ui.input(|i| i.pointer.any_pressed() || i.key_pressed(Key::Escape)) {
        on = false;
    }
    if !ui.ctx().egui_wants_keyboard_input() && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A)) {
        ui.ctx().plugin::<egui::text_selection::LabelSelectionState>().lock().clear_selection();
        on = true;
    }
    ui.data_mut(|d| d.insert_temp(id, on));
    on
}

/// Whether the log is selected as a whole, for the right-click menu.
fn all_selected(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::new(SELECT_ALL))).unwrap_or(false)
}

/// While a drag that began in the log is held above or below it, scrolls the log, faster the further out the pointer
/// is. The selection follows, as it is laid out under the pointer. Call at the end of the scroll area's content.
fn scroll_while_selecting(ui: &egui::Ui) {
    let id = egui::Id::new("chat_drag_from_log");
    let view = ui.clip_rect();
    let (pressed, down, pos, dt) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.interact_pos(), i.stable_dt));
    if pressed {
        ui.data_mut(|d| d.insert_temp(id, pos.is_some_and(|p| view.contains(p))));
    }
    let from_log = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    // Once a frame, also when the list lays itself out twice.
    let Some(pos) = pos.filter(|_| down && from_log && ui.ctx().current_pass_index() == 0) else { return };
    let outside = if pos.y < view.top() {
        view.top() - pos.y
    } else if pos.y > view.bottom() {
        view.bottom() - pos.y
    } else {
        return;
    };
    // Points per second: 300 right at the edge, more as the pointer moves away, capped.
    let speed = 300.0 + outside.abs().min(200.0) * 8.0;
    ui.scroll_with_delta(egui::vec2(0.0, speed * dt * outside.signum()));
    ui.ctx().request_repaint();
}

#[cfg(test)]
mod tests {
    use super::{font_definitions, owned_by, question_answers, seat_of, slash_query};
    use crate::team::{Member, PastSession, Role, Store, Team};
    use bevy_egui::egui;

    #[test]
    fn task_owners_match_their_seat_under_any_launch_tag() {
        let mut team = Team::new("T");
        team.members.push(Member::new("Dev", Role::Developer));
        team.members.push(Member::new("QA-Lead", Role::Qa));
        for owner in ["Dev", "Dev-ab12", "Dev-71d1"] {
            assert!(owned_by(owner, "Dev", "ab12"), "{owner}");
            assert_eq!(seat_of(&team, owner, "ab12").as_deref(), Some("Dev"));
            // With no running launch (no tag), a tagged owner still maps back.
            assert_eq!(seat_of(&team, owner, "").as_deref(), Some("Dev"));
        }
        assert_eq!(seat_of(&team, "QA-Lead-71d1", "ab12").as_deref(), Some("QA-Lead"));
        assert_eq!(seat_of(&team, "QA-Lead", "").as_deref(), Some("QA-Lead"));
        assert_eq!(seat_of(&team, "T-lead-71d1", "ab12"), Some(team.lead_name()));
        assert!(!owned_by("Dev-71d1", "QA-Lead", "ab12"));
        assert!(!owned_by("Developer", "Dev", "ab12"));
        assert_eq!(seat_of(&team, "Someone-71d1", "ab12"), None);
    }

    /// Every non-ASCII character in the string literals of the files that build UI text, skipping comment lines.
    fn ui_symbols() -> Vec<char> {
        let sources = [include_str!("main.rs"), include_str!("runner.rs"), include_str!("history.rs"), include_str!("markdown.rs"), include_str!("sessions.rs"), include_str!("tasks.rs"), include_str!("handoff.rs"), include_str!("models.rs"), include_str!("presets.rs"), include_str!("usage_view.rs"), include_str!("remote_view.rs"), include_str!("chat_log.rs"), include_str!("team.rs"), include_str!("worktree.rs")];
        let mut symbols: Vec<char> = sources
            .iter()
            .flat_map(|s| s.lines())
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(|l| l.split('"').skip(1).step_by(2))
            .flat_map(str::chars)
            .filter(|c| !c.is_ascii())
            .collect();
        symbols.sort_unstable();
        symbols.dedup();
        symbols
    }

    #[test]
    fn the_ui_font_has_every_symbol_the_ui_and_agents_use() {
        let symbols = ui_symbols();
        // Guards the scan itself: these are known to be in the UI.
        assert!(['←', '●', '🗙', '…'].iter().all(|c| symbols.contains(c)), "{symbols:?}");
        use skrifa::MetadataProvider;
        let defs = font_definitions();
        let faces: Vec<skrifa::FontRef> = defs.families[&egui::FontFamily::Proportional]
            .iter()
            .map(|name| skrifa::FontRef::new(defs.font_data[name].font.as_ref()).expect("a valid font"))
            .collect();
        // Symbols agents often write, beyond those in the UI's own strings.
        let in_messages = "✓✔✗✘✕✖❌✅⚠★→←↑↓↔⇒≥≤≠≈±×•●○▶◀─│┌┐└┘├┤┼…–—“”°™©®€π√∞";
        let missing: String = symbols
            .into_iter()
            .chain(in_messages.chars())
            .filter(|c| faces.iter().all(|f| f.charmap().map(*c).is_none()))
            .collect();
        assert!(missing.is_empty(), "drawn as empty boxes: {missing}");
    }

    #[test]
    fn a_task_list_says_when_it_is_not_read_or_not_up_to_date() {
        use crate::tasks::{List, Task};
        let shown = |list: Option<&List>| {
            let output = egui::Context::default().run_ui(egui::RawInput::default(), |ui| super::team_list(ui, list, &[], &mut |_, _| {}));
            let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t.galley.text().to_string()) } else { None });
            let text = texts.collect::<Vec<_>>().join("\n");
            output.drop_without_applying_deltas();
            text
        };
        let task: Task = serde_json::from_str(r#"{"id":"1","subject":"Fix login","status":"pending"}"#).unwrap();
        let (tasks, stale) = (vec![task], Some("2.json: bad".to_string()));
        assert_eq!(shown(None), "Loading…");
        let unread = shown(Some(&List { stale: stale.clone(), ..List::default() }));
        assert!(unread.contains("2.json: bad") && unread.contains("Loading…"), "{unread}");
        let partial = shown(Some(&List { tasks: tasks.clone(), version: 1, stale, ..List::default() }));
        assert!(partial.contains("2.json: bad") && partial.contains("#1 Fix login"), "{partial}");
        assert!(shown(Some(&List { version: 2, ..List::default() })).starts_with("No tasks yet"));
        assert!(!shown(Some(&List { tasks, version: 3, ..List::default() })).contains("Not up to date"));
        // Nobody is on a task of an agent that is stopped.
        let task: Task = serde_json::from_str(r#"{"id":"1","subject":"Fix login","status":"in_progress","owner":"Dev"}"#).unwrap();
        let list = List { tasks: vec![task], version: 4, ..List::default() };
        assert!(!shown(Some(&list)).contains("is on it"));
        let texts = crate::worktree::tests::draw(&egui::Context::default(), 400.0, None, |ui| super::team_list(ui, Some(&list), &["Dev".into()], &mut |_, _| {}));
        assert!(texts.iter().any(|(_, t)| t == "Dev is on it"), "{texts:?}");
    }

    /// The app with teams A and B on temporary task lists, and nothing running.
    fn app(lists: &crate::tasks::tests::Lists) -> super::Factory {
        // In the folder of the lists, which is removed with them.
        app_with(lists, &crate::ledger::tests::Records(lists.dir(&Team::new("A")).with_file_name("usage")))
    }

    fn app_with(lists: &crate::tasks::tests::Lists, records: &crate::ledger::tests::Records) -> super::Factory {
        super::Factory::of(Store { teams: vec![Team::new("A"), Team::new("B")], ..Store::default() }, lists.board(), records.ledger(), crate::worktree::Workspaces::new(records.0.join("worktrees")))
    }

    #[test]
    fn what_agents_used_last_is_saved_when_the_app_exits() {
        use bevy::prelude::*;
        let lists = crate::tasks::tests::Lists::new("app-exit");
        let records = crate::ledger::tests::Records::new("app-exit");
        let mut f = app_with(&lists, &records);
        let teams = f.store.teams.clone();
        for (i, t) in teams.iter().enumerate() {
            f.running.insert((t.name.clone(), t.lead_name()), crate::runner::Agent::fake(50 + i as u32, "lead"));
        }
        let end_turn = |f: &super::Factory, session: &str, total: f64| {
            f.running.values().zip(["1", "2"]).for_each(|(a, n)| a.replay(Some(&crate::ledger::tests::result(&format!("{session}{n}"), total, 0.1))));
        };
        end_turn(&f, "s", 0.1);
        f.refresh_teams();
        end_turn(&f, "s", 0.2);
        // Done since the last refresh too.
        teams.iter().for_each(|t| lists.put(t, 1, "one", "completed", None));
        let mut app = App::new();
        app.insert_resource(f).add_systems(Last, super::stop_agents_on_exit);
        app.update();
        assert_eq!(app.world().resource::<super::Factory>().running.len(), 2);
        app.world_mut().write_message(AppExit::Success);
        app.update();
        assert!(app.world().resource::<super::Factory>().running.is_empty());
        for t in &teams {
            let runs = records.read(t).runs;
            assert!(runs.len() == 1 && runs[0].end == crate::ledger::End::Stopped && (runs[0].total().cost_usd - 0.2).abs() < 1e-9, "{runs:?}");
            assert_eq!(runs[0].completed.len(), 1);
        }
    }

    #[test]
    fn a_team_that_is_stopped_keeps_the_tasks_it_just_completed() {
        let lists = crate::tasks::tests::Lists::new("app-stop");
        let records = crate::ledger::tests::Records::new("app-stop");
        let mut f = app_with(&lists, &records);
        let team = f.store.teams[0].clone();
        f.running.insert((team.name.clone(), team.lead_name()), crate::runner::Agent::fake(55, "lead"));
        f.refresh_teams();
        lists.put(&team, 1, "one", "completed", None);
        // Cannot be read: the one above is complete all the same.
        lists.write(&team, 2, "{\"id\":");
        f.running.values().for_each(|a| a.replay(Some(&crate::ledger::tests::result("s", 0.5, 0.5))));
        f.stop(Some("A"));
        assert!(f.running.is_empty());
        assert_eq!(records.read(&team).runs[0].cost_per_task(), Some(0.5));
    }

    #[test]
    fn a_session_is_listed_with_its_own_first_message() {
        use crate::runner::{Agent, Entry};
        let lists = crate::tasks::tests::Lists::new("app-preview");
        let mut f = app(&lists);
        let key = ("A".to_string(), f.store.teams[0].lead_name());
        let init = |id: &str| serde_json::json!({ "type": "system", "subtype": "init", "session_id": id }).to_string();
        let mut previews = |agent: Agent, said: Option<&str>| {
            agent.preload([Entry::User("Of an earlier session".into())].into_iter().collect());
            f.running.insert(key.clone(), agent);
            f.record_sessions();
            let agent = f.running.get_mut(&key).unwrap();
            said.into_iter().for_each(|text| agent.send(text, &[]));
            f.record_sessions();
            f.store.history.iter().map(|h| format!("{}: {}", h.id, h.preview)).collect::<Vec<_>>()
        };
        let new = Agent::fake(56, "lead");
        new.replay(Some(&init("s1")));
        assert_eq!(previews(new, None), ["s1: "], "it has none yet");
        let new = Agent::fake(57, "lead");
        new.replay(Some(&init("s2")));
        assert_eq!(previews(new, Some("Fix login")), ["s1: ", "s2: Fix login"]);
        // Its transcript says what the first one was.
        assert_eq!(previews(Agent::fake(58, "lead").resuming("s0"), Some("Go on")), ["s1: ", "s2: Fix login", "s0: "]);
    }

    #[test]
    fn a_team_that_is_stopped_keeps_what_its_agents_just_recorded() {
        let lists = crate::tasks::tests::Lists::new("app-stop-verdict");
        let mut f = app(&lists);
        f.store.teams[0].members.extend([Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa)]);
        let team = f.store.teams[0].clone();
        for (pid, name) in [(56, "Dev"), (57, "QA")] {
            let agent = crate::runner::Agent::fake(pid, name);
            agent.replay(Some(&serde_json::json!({ "type": "system", "session_id": format!("{name} 1") }).to_string()));
            f.running.insert(("A".into(), name.into()), agent);
        }
        lists.put(&team, 1, "one", "completed", Some("Dev"));
        lists.put(&team, 2, "two", "in_progress", Some("Dev"));
        f.refresh_teams();
        // One second before Stop team: a verdict on the first task, and the second one is completed.
        for (name, input) in [("QA", serde_json::json!({ "taskId": "1", "metadata": { "qa": "fail" } })), ("Dev", serde_json::json!({ "taskId": "2", "status": "completed" }))] {
            for event in [
                serde_json::json!({ "type": "assistant", "message": { "model": "claude-sonnet-5-6", "usage": { "input_tokens": 5 }, "content": [{ "type": "tool_use", "id": "t1", "name": "TaskUpdate", "input": input }] } }),
                serde_json::json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "Updated task" }] } }),
            ] {
                f.running[&("A".to_string(), name.to_string())].replay(Some(&event.to_string()));
            }
        }
        lists.put(&team, 2, "two", "completed", Some("Dev"));
        f.stop(Some("A"));
        assert!(f.running.is_empty());
        let tasks = f.board.list(&team).unwrap().tasks.clone();
        assert_eq!(f.store.check("A", &tasks[0]).map(|c| c.failures), Some(1));
        assert_eq!(f.store.task_session("A", &tasks[1]).map(|h| h.id.as_str()), Some("Dev 1"));
    }

    /// The texts of the task panel, after a click on `click`.
    fn tasks(f: &mut super::Factory, click: Option<&str>) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut frame = |events| {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 900.0));
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| super::task_panel(ui, f, None));
            let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some((t.galley.text().to_string(), t.visual_bounding_rect())) } else { None });
            let texts: Vec<_> = texts.collect();
            output.drop_without_applying_deltas();
            texts
        };
        frame(vec![]);
        let texts = frame(vec![]);
        if let Some(label) = click {
            let pos = texts.iter().find(|(t, _)| t == label).unwrap_or_else(|| panic!("no {label:?} in {texts:?}")).1.center();
            let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            frame(vec![egui::Event::PointerMoved(pos)]);
            frame(vec![button(true)]);
            frame(vec![button(false)]);
        }
        texts.into_iter().map(|(t, _)| t).collect()
    }

    #[test]
    fn a_task_shows_what_it_cost_and_what_was_said_and_found_about_it() {
        let lists = crate::tasks::tests::Lists::new("app-card");
        let mut f = app(&lists);
        f.store.teams[0].members.push(Member::new("Dev", Role::Developer));
        let team = f.store.teams[0].clone();
        let (lead, dev) = ((team.name.clone(), team.lead_name()), (team.name.clone(), "Dev".to_string()));
        f.running = [(lead.clone(), crate::runner::Agent::fake(58, "A-lead")), (dev.clone(), crate::runner::Agent::fake(59, "Dev"))].into();
        lists.put(&team, 1, "one", "in_progress", Some("Dev"));
        f.refresh_teams();
        let line = |texts: &[String]| texts.iter().filter(|t| t.contains('$') || t.contains("message") || t.starts_with("QA")).cloned().collect::<Vec<_>>();
        assert_eq!(line(&tasks(&mut f, None)), [""; 0]);

        f.running[&dev].replay(Some(&crate::ledger::tests::result("d1", 0.5, 0.5)));
        for (id, sent) in [("m1", false), ("m2", true), ("m3", false)] {
            for event in [
                serde_json::json!({ "type": "assistant", "session_id": "l1", "message": { "content": [{ "type": "tool_use", "id": id, "name": "SendMessage", "input": { "to": "Dev", "message": "Do task #1" } }] } }),
                serde_json::json!({ "type": "user", "session_id": "l1", "message": { "content": [{ "type": "tool_result", "tool_use_id": id, "content": serde_json::json!({ "success": sent, "message": "" }).to_string() }] } }),
            ] {
                f.running[&lead].replay(Some(&event.to_string()));
            }
        }
        f.handoffs.route_messages(&f.running, &f.tags, std::time::Instant::now(), |_| true);
        f.refresh_teams();
        // The second one is the first one again.
        assert_eq!(line(&tasks(&mut f, Some("$0.50 · 1 message · 1 not sent"))), ["$0.50 · 1 message · 1 not sent"]);
        assert!(f.chat_with == "Dev" && f.view == super::View::Chat);

        let task = f.board.list(&team).unwrap().tasks[0].clone();
        for (failures, text) in [(1, "QA: failed"), (2, "QA: failed 2 times in a row")] {
            f.store.check_mut("A", &task).failures = failures;
            assert!(line(&tasks(&mut f, None)).contains(&text.to_string()));
        }

        // Another task with that id has nothing of the old one.
        f.clear_tasks();
        lists.put(&team, 1, "one", "in_progress", Some("Dev"));
        f.refresh_teams();
        assert_eq!(line(&tasks(&mut f, None)), [""; 0]);
        f.running[&dev].replay(Some(&crate::ledger::tests::result("d1", 0.75, 0.25)));
        f.refresh_teams();
        assert_eq!(line(&tasks(&mut f, None)), ["$0.25"]);
    }

    #[test]
    fn a_past_conversation_is_reopened_only_while_the_agent_is_at_rest() {
        let working = crate::runner::Agent::fake(66, "Dev");
        assert_eq!(super::unrest(&working), None);
        working.replay(Some(r#"{"type":"command_lifecycle","state":"started"}"#));
        let busy = super::unrest(&working);
        assert_eq!(busy.as_deref(), Some("Once the agent is at rest. It is in the middle of a turn."));
        working.replay(None);
        assert_eq!(super::unrest(&working), None, "nothing is lost once it stopped");
        for (live, busy, reopens) in [(None, None, true), (None, busy, false), (Some("s1"), None, false)] {
            let summary = super::history::Summary { id: "s1".into(), started_at: 0, preview: String::new(), path: None };
            let mut hv = super::HistoryView { for_key: Some(("A".into(), "Dev".into())), viewing: Some((summary, super::chat_log::View::past(&Default::default()))), ..Default::default() };
            let mut reopened = false;
            crate::worktree::tests::draw(&egui::Context::default(), 600.0, Some("Reopen"), |ui| {
                reopened |= super::history_view(ui, &Team::new("A"), "Dev", &[], &mut hv, live.map(String::from), busy.clone()).is_some();
            });
            assert_eq!(reopened, reopens, "{live:?} {busy:?}");
        }
    }

    #[test]
    fn the_chat_says_which_session_a_task_can_go_back_to_and_what_the_app_said() {
        let lists = crate::tasks::tests::Lists::new("app-offer");
        let mut f = app(&lists);
        let team = &mut f.store.teams[0];
        team.members.push(Member::new("Dev", Role::Developer));
        team.sessions = crate::team::SessionPolicy::Persistent;
        let team = team.clone();
        let past = PastSession { team: "A".into(), agent: "Dev".into(), id: "d1".into(), started_at: 0, preview: String::new(), completed: vec![("1".into(), "one".into())] };
        f.store.history.push(past);
        lists.put(&team, 1, "one", "completed", Some("Dev"));
        for (pid, name) in [(63, "A-lead"), (64, "Dev")] {
            let agent = crate::runner::Agent::fake(pid, name);
            agent.replay(Some(&serde_json::json!({ "type": "system", "session_id": format!("{name} 2") }).to_string()));
            f.running.insert(("A".into(), name.into()), agent);
        }
        f.refresh_teams();
        f.chat_with = "Dev".into();
        lists.write(&team, 2, r#"{"id":"2","subject":"two","status":"pending","owner":"Dev","metadata":{"follows":"1"}}"#);
        f.refresh_teams();
        let texts = chat(&mut f, None);
        for text in ["Task #2 follows task #1, which another session of this agent completed.", "Resume the session of task #1"] {
            assert!(texts.iter().any(|t| t == text), "{texts:?}");
        }
        lists.put(&team, 1, "one", "pending", Some("Dev"));
        f.refresh_teams();
        assert!(chat(&mut f, None).iter().any(|t| t == "Task #1 was reopened. Another session of this agent completed it."));

        let you = |texts: &[String]| texts.iter().filter(|t| *t == "You" || *t == "Crewloom").cloned().collect::<Vec<_>>();
        let dev = f.running.get_mut(&("A".to_string(), "Dev".to_string())).unwrap();
        dev.send("[Crewloom] Go on with task #1.", &[]);
        dev.send("Hello", &[]);
        dev.send("[Remote task q-3 from main] Fix login", &[]);
        let texts = chat(&mut f, None);
        assert_eq!(you(&texts), ["Crewloom", "You", "Crewloom"]);
        assert!(texts.iter().any(|t| t == "Go on with task #1."), "{texts:?}");
    }

    #[test]
    fn an_escalated_task_starts_its_agent_on_the_stronger_model() {
        use crate::runner::{Entry, STARTED};
        STARTED.set(Some(Vec::new()));
        // The (name without its tag, --model, --resume) of what was started since the last call.
        let started = || {
            let flag = |args: &[String], flag: &str| args.iter().position(|a| a == flag).map_or(String::new(), |i| args[i + 1].clone());
            let all = STARTED.with_borrow_mut(|s| std::mem::take(s.as_mut().unwrap()));
            all.iter().map(|a| (super::history::untag(&flag(a, "--name")).to_string(), flag(a, "--model"), flag(a, "--resume"))).collect::<Vec<_>>()
        };
        let agent = |name: &str, model: &str, resume: &str| (name.to_string(), model.to_string(), resume.to_string());
        let lists = crate::tasks::tests::Lists::new("app-start-raised");
        let mut f = app(&lists);
        let team = &mut f.store.teams[0];
        team.members.extend([Member::new("Dev", Role::Developer), Member { model: "haiku".into(), ..Member::new("Pinned", Role::Developer) }]);
        (team.lead_model, team.escalate_to) = ("sonnet".into(), "opus".into());
        let team = team.clone();
        for (id, owner) in [(1, "Dev"), (2, "Pinned")] {
            lists.put(&team, id, "login", "in_progress", Some(owner));
            let task = serde_json::from_value(serde_json::json!({ "id": id.to_string(), "subject": "login", "status": "in_progress" })).unwrap();
            let check = f.store.check_mut("A", &task);
            (check.failures, check.escalated) = (2, id == 1);
        }
        f.refresh_teams();
        chat(&mut f, Some("Start team"));
        assert_eq!(started(), [agent("A-lead", "sonnet", ""), agent("Dev", "opus", ""), agent("Pinned", "haiku", "")]);

        // One that may not move is told why, once.
        f.refresh_teams();
        f.refresh_teams();
        f.chat_with = "Pinned".into();
        let why = "Task #2 failed QA 2 times in a row, but does not move to opus. Pinned has a model of its own, haiku.";
        let texts = chat(&mut f, None);
        assert_eq!((texts.iter().filter(|t| t.ends_with(why)).count(), started()), (1, vec![]), "{texts:?}");

        // Done, so the next session is on its own model. Reopened, it is back on the stronger one, and told what to do.
        let dev = ("A".to_string(), "Dev".to_string());
        f.running[&dev].replay(Some(r#"{"type":"assistant","session_id":"d1","message":{"model":"claude-opus-5-6","usage":{"input_tokens":5},"content":[]}}"#));
        f.refresh_teams();
        for (status, start) in [("completed", agent("Dev", "sonnet", "")), ("pending", agent("Dev", "opus", "d1"))] {
            lists.put(&team, 1, "login", status, Some("Dev"));
            f.refresh_teams();
            assert_eq!(started(), [start], "{status}");
        }
        let told = |e: &Entry| matches!(e, Entry::User(text) if text.contains("Task #1, which you completed in this session, was reopened"));
        assert!(f.running[&dev].log(|log| log.iter().any(|e| told(e))));
    }

    #[test]
    fn a_team_keeps_the_seat_of_an_agent_that_could_not_be_started() {
        let lists = crate::tasks::tests::Lists::new("app-start-failed");
        let mut f = app(&lists);
        let team = &mut f.store.teams[0];
        team.members.push(Member::new("Dev", Role::Developer));
        // Nothing starts in a folder that is not there.
        team.directory = lists.dir(team).join("missing").display().to_string();
        super::start_team(&f.store.teams[0], &mut f.running, &mut f.tags, &f.planner);
        for name in ["A-lead", "Dev"] {
            let agent = &f.running[&("A".to_string(), name.to_string())];
            let error = |e: &crate::runner::Entry| matches!(e, crate::runner::Entry::Error(text) if text.starts_with(&format!("{name} could not be started: ")));
            assert!(agent.status() == crate::runner::Status::Exited && agent.log(|log| log.iter().any(error)), "{name}");
        }
    }

    #[test]
    fn a_refresh_goes_through_the_planner() {
        let lists = crate::tasks::tests::Lists::new("app-planner");
        let mut f = app(&lists);
        lists.put(&f.store.teams[0], 1, "one", "completed", None);
        let past = |completed| PastSession { team: "A".into(), agent: "Dev".into(), id: "d1".into(), started_at: 0, preview: String::new(), completed };
        f.store.history.push(past(vec![("1".into(), "one".into()), ("2".into(), "deleted".into())]));
        f.refresh_teams();
        assert_eq!(f.store.history[0].completed, [("1".to_string(), "one".to_string())]);
    }

    #[test]
    fn switching_teams_reads_the_new_teams_list_at_once_and_leaves_a_remote_agent() {
        let lists = crate::tasks::tests::Lists::new("app-switch");
        let mut f = app(&lists);
        f.refresh_teams();
        f.last_poll = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        assert!(!f.poll_due());
        f.chat_with = crate::remote_view::key("win", "Workers", "Dev");
        f.show_team(1);
        assert_eq!((f.selected, f.chat_with.as_str()), (1, ""));
        assert!(f.poll_due());
        f.refresh_teams();
        assert!(!f.poll_due());
        // An agent of the app's own teams is left to the chat, which knows whether the new team has it.
        f.chat_with = "Dev".into();
        f.show_team(0);
        assert_eq!(f.chat_with, "Dev");
    }

    #[test]
    fn finds_the_slash_word_being_typed() {
        assert_eq!(slash_query("/"), Some((0, String::new())));
        assert_eq!(slash_query("/Sim"), Some((0, "sim".into())));
        assert_eq!(slash_query("please /rev"), Some((7, "rev".into())));
        assert_eq!(slash_query("line\n/x"), Some((5, "x".into())));
    }

    #[test]
    fn question_answers_join_ticked_labels_and_other_text() {
        let qs: Vec<serde_json::Value> = serde_json::from_str(r#"[
            {"question":"Color?","options":[{"label":"Red"},{"label":"Blue"}]},
            {"question":"Sizes?","multiSelect":true,"options":[{"label":"S"},{"label":"M"},{"label":"L"}]}]"#).unwrap();
        let picks = [(vec![false, true], String::new()), (vec![true, false, true], " XL ".into())];
        let a = question_answers(&qs, &picks);
        assert_eq!(a["Color?"], "Blue");
        assert_eq!(a["Sizes?"], "S, L, XL");
        assert_eq!(slash_query("a/b"), None);
        assert_eq!(slash_query("/simplify "), None);
        assert_eq!(slash_query(""), None);
    }

    /// A chat log drawn without a window, to check what a mouse does to its text selection.
    pub(crate) struct Log {
        ctx: egui::Context,
        pub view: crate::chat_log::View,
        pub size: egui::Vec2,
        time: f64,
        /// How many entries were laid out for the last frame.
        pub laid_out: usize,
        /// Every row of text painted last frame, with the position of its first letter's left edge.
        pub text: Vec<(egui::Rect, String)>,
        pub copied: Option<String>,
    }

    impl Log {
        const MESSAGE: &str = "Task #35 (QA of the master lead) is now marked completed. I haven't seen a QA result for it, \
            so I'm treating this as your decision to close it, not as a test pass.\n\nClosing it unblocks #36, which commits \
            the work to master and launches the Build action.\n\nAsk https://a.io when done.";

        fn new() -> Self {
            Self::of(&[Self::MESSAGE, Self::MESSAGE])
        }

        fn of(messages: &[&str]) -> Self {
            let entries = messages.iter().map(|m| super::Entry::Assistant(m.to_string()));
            let view = crate::chat_log::View::past(&entries.collect());
            Self::showing(view)
        }

        pub fn showing(view: crate::chat_log::View) -> Self {
            let size = egui::vec2(420.0, 600.0);
            let mut log = Log { ctx: egui::Context::default(), view, size, time: 0.0, laid_out: 0, text: vec![], copied: None };
            // Lay out twice: the scroll area knows its content size from the second frame.
            log.frame(vec![]);
            log.frame(vec![]);
            log
        }

        /// Draws a frame and returns the selection rectangles painted in it.
        pub fn frame(&mut self, events: Vec<egui::Event>) -> Vec<egui::Rect> {
            self.time += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            self.laid_out = 0;
            let output = self.ctx.run_ui(input, |ui| {
                ui.label("A label outside the log");
                let entry = |ui: &mut egui::Ui, entry: &super::Entry, sends: &super::Sends| {
                    self.laid_out += 1;
                    super::chat_entry(ui, "Dev", entry, "", sends);
                };
                self.view.show(ui, true, entry, |_| {});
            });
            self.text.clear();
            let fill = self.ctx.global_style().visuals.selection.bg_fill;
            let mut selected = vec![];
            for shape in &output.shapes {
                let egui::Shape::Text(t) = &shape.shape else { continue };
                for row in &t.galley.rows {
                    let at = t.pos.to_vec2() + row.pos.to_vec2();
                    if !row.glyphs.is_empty() {
                        self.text.push((row.rect_without_leading_space().translate(t.pos.to_vec2()), row.text()));
                    }
                    let corners: Vec<_> = row.visuals.mesh.vertices.iter().filter(|v| v.color == fill).map(|v| v.pos + at).collect();
                    selected.extend(corners.chunks(4).map(egui::Rect::from_points).filter(|r| r.width() > 0.0));
                }
            }
            self.copied = output.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            });
            output.drop_without_applying_deltas();
            selected
        }

        /// The middle of the first painted row containing `text`.
        pub fn row(&self, text: &str) -> egui::Pos2 {
            self.text.iter().find(|(_, t)| t.contains(text)).unwrap_or_else(|| panic!("no {text:?} in {:?}", self.text)).0.center()
        }

        pub fn button(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
            egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() }
        }

        pub fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
            egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
        }

        /// Turns the mouse wheel by `delta` points over `at`, until the smooth scrolling is over.
        pub fn scroll(&mut self, at: egui::Pos2, delta: egui::Vec2) {
            let (unit, phase) = (egui::MouseWheelUnit::Point, egui::TouchPhase::Move);
            self.frame(vec![egui::Event::PointerMoved(at)]);
            self.frame(vec![egui::Event::MouseWheel { unit, delta, phase, modifiers: Default::default() }]);
            for _ in 0..5 {
                self.frame(vec![]);
            }
        }

        pub fn copy(&mut self) -> String {
            self.frame(vec![egui::Event::Copy]);
            self.copied.clone().expect("something to copy")
        }

        /// Selects from `from` to `to` with the left button; returns the selection painted once it is released.
        pub fn drag(&mut self, from: egui::Pos2, to: egui::Pos2) -> Vec<egui::Rect> {
            use egui::{Event::PointerMoved, PointerButton::Primary};
            self.frame(vec![PointerMoved(from)]);
            self.frame(vec![Self::button(from, Primary, true)]);
            self.frame(vec![PointerMoved(from.lerp(to, 0.5))]);
            self.frame(vec![PointerMoved(to)]);
            self.frame(vec![Self::button(to, Primary, false)]);
            self.frame(vec![])
        }
    }

    #[test]
    fn a_right_click_never_repaints_the_selection() {
        use egui::{Event::PointerMoved, Key, PointerButton::Secondary, vec2};
        let mut log = Log::new();
        let (from, to) = (log.row("Task #35"), log.row("Closing it"));
        let selected = log.drag(from, to);
        assert!(selected.len() > 3, "{selected:?}");
        // Inside the selection, outside it, on a label outside the log, and on no label at all.
        for at in [log.row("seen"), log.row("Ask"), log.row("outside the log"), egui::pos2(200.0, 590.0)] {
            assert_eq!(log.frame(vec![PointerMoved(at)]), selected, "hover at {at}");
            assert_eq!(log.frame(vec![Log::button(at, Secondary, true)]), selected, "press at {at}");
            let shaken = at + vec2(3.0, 2.0);
            assert_eq!(log.frame(vec![PointerMoved(shaken)]), selected, "held at {at}");
            assert_eq!(log.frame(vec![Log::button(shaken, Secondary, false)]), selected, "release at {at}");
            for _ in 0..3 {
                assert_eq!(log.frame(vec![]), selected, "menu open at {at}");
            }
            let esc = |pressed| egui::Event::Key { key: Key::Escape, physical_key: None, pressed, repeat: false, modifiers: Default::default() };
            if egui::Popup::is_any_open(&log.ctx) {
                assert_eq!(log.frame(vec![esc(true)]), selected, "menu closing at {at}");
                assert_eq!(log.frame(vec![esc(false)]), selected, "menu closed at {at}");
            }
            assert_eq!(log.frame(vec![]), selected, "after {at}");
        }
    }

    #[test]
    fn the_selection_can_be_copied_and_dropped() {
        use egui::{Event, Key, PointerButton::{Primary, Secondary}};
        let key = |key, modifiers| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
        let mut log = Log::new();
        let (from, to, seen, below) = (log.row("Task #35"), log.row("Closing it"), log.row("seen"), egui::pos2(200.0, 590.0));
        log.drag(from, to);
        log.frame(vec![Event::Copy]);
        let copied = log.copied.clone().expect("Ctrl+C copies");
        assert!(copied.contains("decision to close it, not as a test pass.") && !copied.contains("Task #35 (QA"), "{copied:?}");

        // The menu's Copy selection copies the same text, on the frame after the click.
        log.frame(vec![Event::PointerMoved(seen)]);
        log.frame(vec![Log::button(seen, Secondary, true)]);
        log.frame(vec![Log::button(seen, Secondary, false)]);
        log.frame(vec![]);
        log.frame(vec![Event::Copy]);
        assert_eq!(log.copied.as_ref(), Some(&copied), "Ctrl+C with the menu open");
        let item = log.row("Copy selection");
        log.frame(vec![Event::PointerMoved(item)]);
        log.frame(vec![Log::button(item, Primary, true)]);
        log.frame(vec![Log::button(item, Primary, false)]);
        let after = log.frame(vec![]);
        assert_eq!(log.copied, Some(copied));
        assert!(!after.is_empty(), "the selection outlives the menu");

        // Esc and a click drop it.
        log.frame(vec![key(Key::Escape, Default::default())]);
        assert!(log.frame(vec![]).is_empty(), "Esc");
        assert!(!log.drag(from, to).is_empty());
        log.frame(vec![Event::PointerMoved(below)]);
        log.frame(vec![Log::button(below, Primary, true)]);
        log.frame(vec![Log::button(below, Primary, false)]);
        assert!(log.frame(vec![]).is_empty(), "click");

        // Ctrl+A takes both messages, and a right-click leaves that alone too.
        let all = log.frame(vec![key(Key::A, egui::Modifiers::COMMAND)]);
        log.frame(vec![Event::PointerMoved(seen)]);
        assert_eq!(log.frame(vec![Log::button(seen, Secondary, true)]), all);
        assert_eq!(log.frame(vec![Log::button(seen, Secondary, false)]), all);
        log.frame(vec![Event::Copy]);
        assert_eq!(log.copied.as_ref().map(|t| t.matches("Closing it unblocks").count()), Some(2));
    }

    #[test]
    fn the_selection_never_covers_text_outside_it() {
        let mut log = Log::new();
        let (from, to) = (log.row("Task #35"), log.row("Closing it"));
        let selected = log.drag(from, to);
        // Rows of one message do not overlap, so neither may the highlights: one painted by a later label hides text.
        for (i, a) in selected.iter().enumerate() {
            for b in &selected[i + 1..] {
                let overlap = a.intersect(*b);
                assert!(overlap.width() < 0.5 || overlap.height() < 0.5, "{a:?} and {b:?} overlap");
            }
        }
    }

    #[test]
    fn links_out_of_view_are_copied_too() {
        use egui::{Key, Modifiers, vec2};
        let long = "A line that fills the log.\n\n".repeat(60);
        let mut log = Log::of(&["Before https://a.io/bare and [the docs](https://b.io/docs) after.", &long]);
        let at = egui::pos2(200.0, 300.0);
        let mut check = |select: &dyn Fn(&mut Log)| {
            select(&mut log);
            let in_view = log.copy();
            assert!(in_view.contains("https://a.io/bare") && in_view.contains("the docs"), "{in_view:?}");
            log.scroll(at, vec2(0.0, -600.0));
            assert_eq!(log.copy(), in_view);
            log.frame(vec![Log::key(Key::Escape, Modifiers::NONE)]);
            log.frame(vec![]);
            assert!(!log.text.iter().any(|(_, t)| t.contains("a.io")), "the link is still in view");
            log.scroll(at, vec2(0.0, 600.0));
        };
        check(&|log| {
            log.frame(vec![Log::key(Key::A, Modifiers::COMMAND)]);
        });
        check(&|log| {
            let from = log.row("Before") - vec2(20.0, 0.0);
            log.drag(from, at);
        });
        // From the link itself: the selection must outlive its first label leaving the view.
        check(&|log| {
            let link = log.text.iter().find(|(_, t)| t.contains("a.io")).unwrap().0;
            log.drag(link.left_center() + vec2(1.0, 0.0), at);
        });
    }

    #[test]
    fn a_drag_out_of_the_log_selects_nothing_outside_it() {
        let mut log = Log::new();
        let (inside, outside) = (log.row("Closing it"), log.row("outside the log"));
        for to in [outside, egui::pos2(outside.x, 1.0), egui::pos2(1.0, outside.y)] {
            let selected = log.drag(inside, to);
            let copied = log.copy();
            assert!(!copied.contains("outside"), "drag to {to}: {copied:?}");
            assert!(copied.contains("Task #35"), "drag to {to}: {copied:?}");
            assert!(selected.iter().all(|r| r.top() > outside.y), "drag to {to}: {selected:?}");
        }
        // And the other way: a selection begun outside stays outside.
        log.drag(outside, inside);
        assert!(!log.copy().contains("Task #35"));
    }

    #[test]
    fn wide_tables_of_different_messages_scroll_apart() {
        let table = |name: &str| format!("| Head |\n|---|\n| {name} {} |\n", "wide ".repeat(60));
        // The short message fits, which used to hold every other one at its own offset, zero.
        for last in [table("three"), "A short message.".into()] {
            let mut log = Log::of(&[&table("one"), &table("two"), &last]);
            let left = |log: &Log, name| log.text.iter().find(|(_, t)| t.starts_with(name)).unwrap().0;
            let (one, two) = (left(&log, "one"), left(&log, "two"));
            log.scroll(egui::pos2(100.0, one.center().y), egui::vec2(-80.0, 0.0));
            assert_eq!(left(&log, "one").left(), one.left() - 80.0, "the table under the pointer scrolls");
            assert_eq!(left(&log, "two"), two, "the other message's table stays");
            // egui paints a warning over widgets that share an ID, in debug builds.
            let clash = log.text.iter().find(|(_, t)| t.contains(" ID "));
            assert!(clash.is_none(), "{clash:?}");
        }
    }

    #[test]
    fn a_selection_starts_where_the_drag_did() {
        // Every label of these lines after the first is laid out from the left edge of the log, its first row indented
        // past the labels before it.
        let message = "Before https://a.io and `code` after, which goes on for long enough to need a second row.\n\nOne line.\n\nThe end.";
        let mut log = Log::of(&[message, "Next message."]);
        let to = log.row("Next message");
        for start in ["Before", "https://a.io", "code", "after", "One line", "The end"] {
            // On the left half of the first letter.
            let from = log.text.iter().find(|(_, t)| t.trim_start().starts_with(start)).unwrap().0.left_center() + egui::vec2(1.0, 0.0);
            log.drag(from, to);
            let copied = log.copy();
            assert!(copied.trim_start().starts_with(start), "from {start:?}: {copied:?}");
            log.drag(to, from);
            assert_eq!(log.copy(), copied, "back to {start:?}");
        }
    }

    #[test]
    fn list_numbers_are_whole_and_copied() {
        for (first, numbers) in [(1, ["1.", "2.", "3."]), (8, ["8.", "9.", "10."]), (99, ["99.", "100.", "101."])] {
            let mut log = Log::of(&[&format!("Steps:\n\n{first}. Red\n{first}. Green\n{first}. Blue")]);
            let left = log.text.iter().find(|(_, t)| t.contains("Steps")).unwrap().0.left();
            for number in numbers {
                let (rect, _) = log.text.iter().find(|(_, t)| t.trim() == number).unwrap_or_else(|| panic!("no {number} in {:?}", log.text));
                assert!(rect.left() >= left, "{number} is cut off: {rect} starts before {left}");
            }
            log.frame(vec![Log::key(egui::Key::A, egui::Modifiers::COMMAND)]);
            let copied = log.copy();
            for (number, word) in numbers.iter().zip(["Red", "Green", "Blue"]) {
                assert!(copied.lines().any(|l| l.trim() == format!("{number} {word}")), "no {number} {word} in {copied:?}");
            }
        }
    }

    #[test]
    fn a_press_on_a_resize_handle_or_a_window_is_not_on_the_scene() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let mut edge = 0.0;
        // Laid out as `ui_system` does it: the scene is what the details panel leaves free.
        let mut frame = |events| {
            let mut on_ui = None;
            let mut click_on_ui = false;
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
                click_on_ui = super::click_on_ui(ui.ctx());
                let panel = egui::Panel::right("details").resizable(true).default_size(470.0).size_range(340.0..=760.0).show(ui, |ui| {
                    ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
                });
                edge = panel.response.rect.left();
                super::legend(ui.ctx(), screen.with_max_x(edge), false);
                egui::Window::new("Setup").fixed_pos(egui::pos2(200.0, 200.0)).show(ui.ctx(), |ui| ui.label("Some text"));
                if ui.input(|i| i.pointer.primary_pressed()) {
                    on_ui = Some(super::press_on_ui(ui.ctx()));
                }
                ui.interact(screen.with_max_x(edge), super::scene_id(), egui::Sense::click());
            });
            output.drop_without_applying_deltas();
            (on_ui, click_on_ui, edge)
        };
        // Areas need a frame to learn their size before they are drawn in place.
        frame(vec![]);
        let (.., edge) = frame(vec![]);
        let mut press = |x, y| {
            let at = egui::pos2(x, y);
            frame(vec![egui::Event::PointerMoved(at)]);
            let button = |pressed| Log::button(at, egui::PointerButton::Primary, pressed);
            let (on_ui, ..) = frame(vec![button(true)]);
            frame(vec![button(false)]);
            // A quick click, both in one frame.
            let (_, click_on_ui, _) = frame(vec![button(true), button(false)]);
            assert_eq!(Some(click_on_ui), on_ui, "a click at {at}");
            on_ui.expect("a press")
        };
        for (x, y, on_ui, what) in [
            (edge - 3.0, 400.0, true, "the handle, on its scene side"),
            (edge + 3.0, 400.0, true, "the handle, on its panel side"),
            (220.0, 212.0, true, "a window"),
            (edge - 20.0, 400.0, false, "the scene next to the handle"),
            (100.0, 300.0, false, "the scene"),
            (60.0, 18.0, false, "the hint over the scene"),
            (50.0, 490.0, false, "the legend over the scene"),
        ] {
            assert_eq!(press(x, y), on_ui, "{what}");
        }
    }

    #[test]
    fn role_and_agent_cards_fit_a_narrow_panel() {
        let mut team = Team::new("T");
        for (role, model, effort) in [("Developer", "", ""), ("Documentation writer", "sonnet", "high")] {
            team.roles.push(crate::team::TeamRole { model: model.into(), effort: effort.into(), ..crate::team::TeamRole::new(role, "Prompt.") });
        }
        team.members.push(Member::new("Dev", Role::Developer));
        team.members.push(Member { team_role: "Documentation writer".into(), ..Member::new("Writer", Role::Custom) });
        let summary = "Tests every change on Windows and Linux, reports what it saw and never edits any code itself.";
        team.roles[1].summary = summary.into();
        team.members.push(Member { override_prompt: true, summary: summary.into(), ..Member::new("Tester", Role::Qa) });
        (team.sessions, team.escalate_to) = (crate::team::SessionPolicy::Adaptive, "opus".into());
        let design = |ui: &mut egui::Ui, team: &mut Team| super::team_editor(ui, team, &[], &mut false, &mut false);
        // The details panel at its default and its minimum width, less its margins.
        for width in [470.0, 340.0].map(|w| w - 16.0) {
            for (tab, editor) in [("Design", design as fn(&mut egui::Ui, &mut Team)), ("Roles", super::roles_editor), ("Agents", super::members_editor)] {
                let ctx = egui::Context::default();
                for _ in 0..3 {
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 1000.0));
                    let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 1000.0));
                        editor(&mut ui.new_child(egui::UiBuilder::new().max_rect(rect)), &mut team);
                    });
                    output.drop_without_applying_deltas();
                }
                let controls: Vec<egui::Rect> = ctx.viewport(|v| {
                    let widgets = v.prev_pass.widgets.layers().flat_map(|(_, w)| w).filter(|w| w.sense.senses_click());
                    widgets.map(|w| w.rect).collect()
                });
                assert!(controls.len() > 10, "{tab}: {} controls", controls.len());
                let widest = controls.iter().map(|r| r.right()).fold(0.0, f32::max);
                assert!(widest <= width + 0.5, "{tab} at {width}: a control ends at {widest}");
            }
        }
    }

    /// Draws the chat of Dev in app `f`, clicks `click` if given, and returns every text.
    fn chat(f: &mut super::Factory, click: Option<&str>) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut hv = super::HistoryView::default();
        let mut frame = |events| {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(700.0, 900.0));
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
                let chat = super::Chat {
                    views: &mut f.chats,
                    running: &mut f.running,
                    tags: &mut f.tags,
                    handoffs: &mut f.handoffs,
                    planner: &mut f.planner,
                    ledger: &mut f.ledger,
                    board: &f.board,
                    workspaces: &mut f.workspaces,
                    chat_with: &mut f.chat_with,
                    draft: &mut f.draft,
                    attachments: &mut f.attachments,
                    stop: &mut false,
                };
                super::chat_view(ui, &mut f.store.teams[0], chat, &mut hv, &[], &mut vec![]);
            });
            let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some((t.galley.text().to_string(), t.visual_bounding_rect())) } else { None });
            let texts: Vec<_> = texts.collect();
            output.drop_without_applying_deltas();
            texts
        };
        frame(vec![]);
        let mut texts = frame(vec![]);
        if let Some(label) = click {
            let at = texts.iter().find(|(t, _)| t == label).unwrap_or_else(|| panic!("no {label:?} in {texts:?}")).1.center();
            frame(vec![egui::Event::PointerMoved(at)]);
            frame(vec![Log::button(at, egui::PointerButton::Primary, true)]);
            frame(vec![Log::button(at, egui::PointerButton::Primary, false)]);
            texts = frame(vec![]);
        }
        texts.into_iter().map(|(t, _)| t).collect()
    }

    #[test]
    fn the_verdicts_in_an_agents_stream_move_a_task_to_the_stronger_model() {
        use crate::runner::{Agent, Entry};
        let (lists, records) = (crate::tasks::tests::Lists::new("app-escalate"), crate::ledger::tests::Records::new("app-escalate"));
        let mut f = app_with(&lists, &records);
        let team = &mut f.store.teams[0];
        team.members.extend([Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa)]);
        (team.lead_model, team.escalate_to) = ("sonnet".into(), "opus".into());
        // Dev keeps its process until the one restart, which fails: nothing starts in a folder that is not there.
        (team.sessions, team.directory) = (crate::team::SessionPolicy::Persistent, lists.dir(team).join("missing").display().to_string());
        let team = team.clone();
        let key = |name: &str| ("A".to_string(), name.to_string());
        for (pid, name, session) in [(81, "Dev", "d1"), (82, "QA", "q1")] {
            let agent = Agent::fake(pid, name);
            agent.replay(Some(&serde_json::json!({ "type": "assistant", "session_id": session, "message": { "model": "claude-sonnet-5-6", "usage": { "input_tokens": 5 }, "content": [] } }).to_string()));
            f.running.insert(key(name), agent);
        }
        for round in 1..=2 {
            for status in ["in_progress", "completed"] {
                lists.put(&team, 1, "login", status, Some("Dev"));
                f.refresh_teams();
            }
            let id = format!("t{round}");
            for event in [
                serde_json::json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "id": id, "name": "TaskUpdate", "input": { "taskId": "1", "metadata": { "qa": "fail" } } }] } }),
                serde_json::json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": id, "content": "Updated task #1 metadata" }] } }),
            ] {
                f.running[&key("QA")].replay(Some(&event.to_string()));
            }
            f.refresh_teams();
            assert!(f.running[&key("Dev")].pid() == 81, "the task is not open again");
            lists.put(&team, 1, "login", "pending", Some("Dev"));
            f.refresh_teams();
            assert_eq!(f.running[&key("Dev")].raised, round == 2);
        }
        let dev = &f.running[&key("Dev")];
        let why = "Persistent: task #1 goes on in this session, on opus instead of sonnet after 2 QA failures in a row";
        assert!(dev.log(|log| log.iter().any(|e| *e == Entry::Tool(why.into()))) && dev.conversation().as_deref() == Some("d1"));
        let moved = &f.ledger.book(&team).unwrap().runs[0].escalations;
        assert!(moved.len() == 1 && moved[0].task.id == "1" && moved[0].agent == "Dev" && moved[0].failures == 2, "{moved:?}");
        assert!(f.store.checked[0].escalated);
    }

    #[test]
    fn the_chat_shows_the_policy_and_the_ways_on() {
        use crate::team::SessionPolicy::{Adaptive, Persistent};
        let lists = crate::tasks::tests::Lists::new("app-chat");
        let mut f = app(&lists);
        let team = &mut f.store.teams[0];
        team.members.push(Member::new("Dev", Role::Developer));
        // Nothing starts in a folder that is not there.
        (team.sessions, team.directory) = (Adaptive, lists.dir(team).join("missing").display().to_string());
        let (team, key) = (team.clone(), ("A".to_string(), "Dev".to_string()));
        f.chat_with = "Dev".into();
        let dev = crate::runner::Agent::fake(80, "Dev-ab12");
        dev.replay(Some(r#"{"type":"assistant","session_id":"d2","message":{"model":"claude-sonnet-5-6","usage":{"input_tokens":5},"content":[{"type":"text","text":"Ready"}]}}"#));
        f.running.insert(key.clone(), dev);
        let has = |texts: &[String], text: &str| texts.iter().any(|t| t.contains(text));
        let texts = chat(&mut f, None);
        assert!(has(&texts, "Sessions: Adaptive") && has(&texts, "New session") && !has(&texts, "Start again") && !has(&texts, "Resume the session"), "{texts:?}");

        // In a turn, a click on the button changes nothing.
        f.running[&key].replay(Some(r#"{"type":"command_lifecycle","state":"started"}"#));
        chat(&mut f, Some("New session"));
        assert_eq!(f.running[&key].pid(), 80);
        f.running[&key].replay(Some(r#"{"type":"result","subtype":"success","session_id":"d2"}"#));

        // A reopened task that session d1 completed. Its offer is taken, and the start fails.
        f.store.teams[0].sessions = Persistent;
        let past = |id: &str, completed| PastSession { team: "A".into(), agent: "Dev".into(), id: id.into(), started_at: 0, preview: String::new(), completed };
        f.store.history.extend([past("d1", vec![("17".into(), "login".into())]), past("d2", vec![])]);
        lists.put(&team, 17, "login", "pending", Some("Dev"));
        f.refresh_teams();
        let texts = chat(&mut f, Some("Resume the session of task #17"));
        assert_eq!(f.running[&key].conversation().as_deref(), Some("d1"));
        for shown in ["Ready", "Task #17 reopened: back on the session that completed it, as you asked", "Dev could not be started: ", "Dev is stopped.", "Start again", "New session"] {
            assert!(has(&texts, shown), "no {shown:?} in {texts:?}");
        }
        // Again on the same session, with what it did not get to read; then without it.
        chat(&mut f, Some("Start again"));
        let dev = &f.running[&key];
        assert!(dev.conversation().as_deref() == Some("d1") && dev.given.as_ref().unwrap().1.contains("Task #17, which you completed in this session"));
        chat(&mut f, Some("New session"));
        let dev = &f.running[&key];
        assert!(dev.conversation().is_none() && dev.given.as_ref().unwrap().1.contains("Your next task is #17. This is a new session"));
    }

    #[test]
    fn a_right_click_in_the_input_keeps_its_selection() {
        use egui::{Event::PointerMoved, PointerButton::{Primary, Secondary}};
        let ctx = egui::Context::default();
        let id = egui::Id::new("input");
        let mut draft = String::from("some words to copy");
        let mut frame = |events| {
            let mut copied = None;
            let output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                let response = ui.add(egui::TextEdit::multiline(&mut draft).id(id));
                super::input_menu(&response, &draft);
            });
            let mut items = vec![];
            for s in &output.shapes {
                if let egui::Shape::Text(t) = &s.shape {
                    items.push((t.galley.text().to_string(), t.visual_bounding_rect().center()));
                }
            }
            for c in &output.platform_output.commands {
                if let egui::OutputCommand::CopyText(t) = c {
                    copied = Some(t.clone());
                }
            }
            output.drop_without_applying_deltas();
            (items, copied)
        };
        let range = || egui::TextEdit::load_state(&ctx, id).and_then(|s| s.cursor.char_range()).unwrap().as_sorted_char_range();
        let at = |x| egui::pos2(x, 20.0);
        frame(vec![]);
        frame(vec![PointerMoved(at(15.0))]);
        frame(vec![Log::button(at(15.0), Primary, true)]);
        frame(vec![PointerMoved(at(80.0))]);
        frame(vec![Log::button(at(80.0), Primary, false)]);
        let selected = range();
        assert!(selected.start < selected.end);
        // On the selected text, moving a little while the button is down.
        frame(vec![PointerMoved(at(40.0))]);
        frame(vec![Log::button(at(40.0), Secondary, true)]);
        frame(vec![PointerMoved(at(44.0))]);
        frame(vec![Log::button(at(44.0), Secondary, false)]);
        frame(vec![]);
        assert_eq!(range(), selected);
        let (items, _) = frame(vec![]);
        let copy = items.iter().find(|(t, _)| t == "Copy").expect("the menu is open").1;
        frame(vec![PointerMoved(copy)]);
        frame(vec![Log::button(copy, Primary, true)]);
        let (_, copied) = frame(vec![Log::button(copy, Primary, false)]);
        let want: String = "some words to copy".chars().skip(selected.start.0).take(selected.end.0 - selected.start.0).collect();
        assert_eq!(copied, Some(want));
        // With nothing selected it still moves the caret, which is where Paste puts the text.
        frame(vec![Log::button(at(15.0), Primary, true)]);
        frame(vec![Log::button(at(15.0), Primary, false)]);
        let caret = range();
        frame(vec![PointerMoved(at(80.0))]);
        frame(vec![Log::button(at(80.0), Secondary, true)]);
        assert!(range().start > caret.start);
    }
}

/// "Your usage limits" at the bottom of the teams panel. Drawn bottom-up, so rows go in reverse.
fn usage_panel(ui: &mut egui::Ui) {
    let Some(usage) = usage::latest() else { return };
    let Some(usage) = usage else {
        ui.weak("Usage unavailable");
        ui.separator();
        return;
    };
    let mut rows: Vec<(&str, String, f32)> = Vec::new();
    for (name, w) in [("5-hour limit", &usage.five_hour), ("Weekly \u{b7} all models", &usage.seven_day)] {
        let Some(w) = w else { continue };
        let pct = w.utilization.unwrap_or(0.0);
        let reset = w.resets_at.as_deref().and_then(usage::reset_label);
        let detail = match reset {
            Some(r) => format!("Resets {r} \u{b7} {pct:.0}%"),
            None => format!("{pct:.0}%"),
        };
        rows.push((name, detail, (pct / 100.0) as f32));
    }
    if let Some(e) = usage.extra_usage.as_ref().filter(|e| e.is_enabled)
        && let Some(limit) = e.monthly_limit.filter(|l| *l > 0.0)
    {
        let used = e.used_credits.unwrap_or(0.0);
        rows.push(("Usage credits", format!("{} of {}", dollars(used / 100.0), dollars(limit / 100.0)), (used / limit) as f32));
    }
    let blue = ui.visuals().hyperlink_color;
    ui.add_space(4.0);
    for (name, detail, frac) in rows.iter().rev() {
        ui.add_space(4.0);
        ui.add(egui::ProgressBar::new(frac.clamp(0.0, 1.0)).desired_height(3.0).fill(blue).corner_radius(1.5));
        ui.weak(detail);
        ui.label(*name);
    }
    ui.strong("Your usage limits");
    ui.separator();
}

/// `$1,000.00`.
fn dollars(v: f64) -> String {
    let cents = (v * 100.0).round() as i64;
    let whole = (cents / 100).to_string();
    let mut grouped = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("${grouped}.{:02}", cents % 100)
}
