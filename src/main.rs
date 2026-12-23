// No console window behind the app on Windows. `crewdinator session-start` still prints to the hook's pipe.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod agents;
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
mod secrets;
mod sessions;
mod setup;
mod tasks;
mod team;
mod theme;
mod update;
mod usage;
mod usage_view;
mod wizard;
mod worktree;

use bevy::prelude::*;
use bevy::window::{PrimaryWindow, RequestRedraw, WindowResized, WindowResolution};
use bevy::winit::{UpdateMode, WinitSettings};
use bevy_egui::egui::{self, AtomExt, Color32, Key, KeyboardShortcut, LayerId, Modifiers, UiBuilder};
use bevy_egui::{EguiContext, EguiContexts, EguiInput, EguiPlugin, EguiPostUpdateSet, EguiPreUpdateSet, EguiPrimaryContextPass};
use chat_log::Log;
use handoff::Sends;
use runner::{Agent, Entry, Status};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use team::{Member, PastSession, Role, Store, Team};
use theme::{NodeState, state_color};

/// Agents the app is running, keyed by (team name, member name).
type Running = HashMap<(String, String), Agent>;

/// Whether an agent of `team` is still paused by the user. The app then starts nothing in the team by itself.
fn on_hold(running: &Running, team: &str) -> bool {
    running.iter().any(|((t, _), a)| t == team && a.paused())
}

#[derive(Clone, Copy, PartialEq)]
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
    // An update is asked for it before it is installed: later versions must keep it.
    if let Some("version" | "--version" | "-V") = std::env::args().nth(1).as_deref() {
        println!("crewdinator {}", update::VERSION);
        return;
    }
    update::apply();
    wizard::extend_path();
    let migrated = match setup::migrate_from_legacy() {
        Ok(migrated) => migrated,
        Err(e) => {
            // Without its teams the app would only look as if they were lost.
            eprintln!("{e}");
            os::notify("Crewdinator did not start", &e, true);
            std::thread::sleep(Duration::from_secs(3));
            std::process::exit(1);
        }
    };
    // Under a new name, the program and its menu entry are to be installed again: the mod's hook runs it by its name.
    let open_setup = std::env::args().nth(1).as_deref() == Some("setup") || wizard::first_run() || migrated.is_some() && !wizard::is_installed();
    let factory = Factory::new(open_setup, migrated);
    usage::start();
    update::start();
    let tick = UpdateMode::reactive_low_power(std::time::Duration::from_millis(100));
    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "Crewdinator".into(),
                // Wayland app_id / X11 WM_CLASS; matches StartupWMClass in crewdinator.desktop.
                name: Some("crewdinator".into()),
                resolution: WindowResolution::new(1440, 900),
                // Below this the chat has no room between the side panels.
                resize_constraints: bevy::window::WindowResizeConstraints { min_width: 960.0, min_height: 600.0, ..default() },
                ..default()
            }),
            ..default()
        }))
        .add_plugins(EguiPlugin::default())
        // Idle, the window is drawn only for what the agents did meanwhile. Input and animations wake it at once.
        .insert_resource(WinitSettings { focused_mode: tick, unfocused_mode: tick })
        .insert_resource(factory.links.remotes.clone())
        .insert_resource(factory)
        .add_systems(Startup, setup_camera)
        .add_systems(PreUpdate, drop_unchanged_modifiers.after(EguiPreUpdateSet::ProcessInput).before(EguiPreUpdateSet::BeginPass))
        // A new texture, such as one with letters not used before, is drawn in the frame it is made, not in the next one.
        .configure_sets(PostUpdate, EguiPostUpdateSet::PostProcessOutput.before(bevy::asset::AssetEventSystems))
        .add_systems(EguiPrimaryContextPass, ui_system)
        .add_systems(Update, (set_window_icon, close_to_restart))
        .add_systems(Last, redraw_resized)
        .add_systems(Last, (stop_agents_on_exit, save_on_exit).chain().after(bevy::window::ExitSystems))
        .run();
    update::finish();
}

/// Closes the app as its window does when it is to start again as a new version.
fn close_to_restart(mut exit: MessageWriter<AppExit>) {
    if update::restarting() {
        exit.write(AppExit::Success);
    }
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
/// takes the icon from crewdinator.desktop instead.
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

/// The frame that a new window size brings about is still laid out for the old one.
fn redraw_resized(mut resized: MessageReader<WindowResized>, mut redraw: MessageWriter<RequestRedraw>) {
    if resized.read().count() > 0 {
        redraw.write(RequestRedraw);
    }
}

/// bevy_egui tells egui the modifier keys in every frame, and egui asks for another frame after any event: without this the
/// window would never rest.
fn drop_unchanged_modifiers(mut contexts: Query<(&mut EguiInput, &mut EguiContext)>) {
    for (mut input, mut ctx) in &mut contexts {
        let now = ctx.get_mut().input(|i| i.modifiers);
        input.events.retain(|e| !matches!(e, egui::Event::ModifiersChanged(m) if *m == now));
    }
}

/// What egui draws on; it smooths its edges itself.
fn setup_camera(mut commands: Commands) {
    commands.spawn((Camera2d, Msaa::Off));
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
    /// The agent copied from the agent list's context menu, for Paste.
    copied: Option<Member>,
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
    /// The action being created or edited in the Actions page's dialog.
    action_edit: Option<ActionEdit>,
    /// The action whose fields are being filled in before it is sent.
    action_run: Option<ActionRun>,
    /// The message to all agents being written, with the name of their team.
    message_all: Option<(String, String)>,
    /// The Roles page's recommended models, while they are previewed.
    preset: Option<presets::Preview>,
    /// The setup wizard, while it is open.
    wizard: Option<wizard::Wizard>,
    /// Each team's link to Crewdinator on another machine.
    links: remote::Links,
    remote_form: remote::Form,
}

/// The Actions page's edit dialog: a copy of the action, saved back on Save.
struct ActionEdit {
    /// The team's id, so the dialog never writes into another team.
    team: String,
    /// Which action it replaces; None = a new one.
    index: Option<usize>,
    action: team::Action,
    error: Option<String>,
}

/// The Actions page's run dialog: one value per field, a checkbox's as "true"/"false".
struct ActionRun {
    team: String,
    index: usize,
    values: Vec<String>,
}

/// What the user is typing on the Secrets page. Values go to the keychain on Save and are cleared here.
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
        mcp::clear_leftovers(&mcp::config_dir());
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
            message_all: None,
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
        // The field says so again in each frame that it is displayed in.
        self.store.teams.iter_mut().for_each(|t| t.typing = false);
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
        self.workspaces.follow_default(&mut self.store.teams, &self.running);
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

    /// Sends every agent of the running team `text`, as from its chat, and says which ones it did not reach.
    fn send_to_all(&mut self, team: &str, text: &str) {
        let Some(t) = self.store.teams.iter().find(|t| t.name == team) else { return };
        let lead = t.lead_name();
        let mut missed = Vec::new();
        for name in std::iter::once(&lead).chain(t.members.iter().map(|m| &m.name)) {
            let agent = self.running.get_mut(&(team.to_string(), name.clone()));
            if !agent.is_some_and(|a| a.status() != Status::Exited && a.send(text, &[])) {
                missed.push(if *name == lead { "Team lead" } else { name });
            }
        }
        if !missed.is_empty() {
            self.notifications.push((team.into(), format!("Your message did not reach: {}. Not running.", missed.join(", ")), false));
        }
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

    /// Sends each due routine's prompt to its team's lead. A run that finds the lead stopped or the team paused is
    /// skipped, not queued, and runs missed while the app was closed are not caught up.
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
                if !on_hold(&self.running, &team.name)
                    && let Some(agent) = self.running.get_mut(&lead)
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

fn ui_system(mut contexts: EguiContexts, mut factory: ResMut<Factory>, mut clear: ResMut<ClearColor>, mut styled: Local<Option<theme::Theme>>, remotes: Option<Res<remote::Remotes>>) -> Result {
    let ctx = contexts.ctx_mut()?.clone();
    let remotes = remotes.map(|r| r.clone());
    let f = &mut *factory;
    if *styled != Some(f.store.theme) {
        let first = styled.replace(f.store.theme).is_none();
        if first {
            theme::set_up(&ctx);
        }
        f.store.theme.apply(&ctx);
        let [r, g, b, _] = f.store.theme.canvas().to_array();
        clear.0 = Color::srgb_u8(r, g, b);
        // The fonts set in this frame are there from the next one on, and egui panics on a family it does not have.
        if first {
            ctx.request_repaint();
            return Ok(());
        }
    }
    f.poll_live();
    f.handoffs.route_messages(&f.running, &f.tags, Instant::now(), Agent::registered);
    let mut news: Vec<_> = f.planner.alerts.drain(..).map(|(team, text)| (team, text, true)).collect();
    for ((team, _), agent) in &f.running {
        news.extend(agent.take_notifications().into_iter().map(|text| (team.clone(), text, false)));
    }
    for (team, text, pause) in news {
        os::notify(&format!("Crewdinator: {team}"), &text, false);
        f.links.forward_notification(&f.store.teams, &team, &text);
        f.notifications.push((team, text, pause));
    }

    let mut root = egui::Ui::new(ctx.clone(), "root".into(), UiBuilder::new().layer_id(LayerId::background()).max_rect(ctx.viewport_rect()));
    shell(&mut root, f, remotes.as_ref());
    if let Some(w) = &mut f.wizard
        && !w.show(&ctx, &mut f.store.auto_update)
    {
        f.wizard = None;
        f.installed = setup::is_installed();
    }
    f.autosave();
    Ok(())
}

/// The whole window: the top bar, the teams and pages on the left, the selected team's header, its tasks on the right, and
/// the page in what is left.
fn shell(root: &mut egui::Ui, f: &mut Factory, remotes: Option<&remote::Remotes>) {
    let snows = f.store.theme == theme::Theme::Snowfall;
    if snows {
        theme::snow(root);
    }
    let (panel, canvas) = (root.visuals().panel_fill, if snows { Color32::TRANSPARENT } else { root.visuals().extreme_bg_color });
    let frame = |fill, x, y| egui::Frame::new().fill(fill).inner_margin(egui::Margin::symmetric(x, y));
    egui::Panel::top("top").frame(frame(panel, 16, 8)).show(root, |ui| top_bar(ui, f));

    // Dragging a side panel's edge to the window's collapses it, which leaves a strip with the button that opens it
    // again. Widths come back from the store on startup; after that egui keeps them, and the store copies egui's settled
    // width (it skips it mid-drag).
    let mut layout = f.store.layout.clone();
    side_panel(root, egui::Panel::left, "teams", frame(panel, 12, 16), 180.0..=400.0, (&mut layout.teams_open, &mut layout.teams_width), |ui| sidebar(ui, f));
    if !f.store.teams.is_empty() {
        egui::Panel::top("team").frame(frame(canvas, 24, 12)).show(root, |ui| team_header(ui, f));
        side_panel(root, egui::Panel::right, "tasks", frame(canvas, 24, 16), 240.0..=520.0, (&mut layout.tasks_open, &mut layout.tasks_width), |ui| task_panel(ui, f, remotes));
    }
    f.store.layout = layout;

    let page = egui::CentralPanel::default().frame(frame(canvas, 24, 24)).show(root, |ui| page(ui, f, remotes)).response.rect;
    notifications(root.ctx(), page, f);
}

/// A panel at the window's side that can be collapsed. `at` makes it, of what is called `name`.
fn side_panel(
    root: &mut egui::Ui,
    at: fn(egui::Id) -> egui::Panel,
    name: &'static str,
    frame: egui::Frame,
    widths: std::ops::RangeInclusive<f32>,
    (open, width): (&mut bool, &mut f32),
    add: impl FnOnce(&mut egui::Ui),
) {
    let panel = at(name.into()).resizable(true).drag_to_open(false).default_size(*width).size_range(widths).frame(frame);
    let shown = panel.show_collapsible(root, open, |ui| {
        // Laid out in a child that the panel does not size itself from: a row wider than the panel would otherwise grow it.
        let rect = ui.available_rect_before_wrap();
        let mut inner = ui.new_child(UiBuilder::new().max_rect(rect));
        inner.set_clip_rect(rect.expand(4.0).intersect(ui.clip_rect()));
        add(&mut inner);
        ui.allocate_rect(rect, egui::Sense::hover());
    });
    if shown.is_none() {
        at(egui::Id::new(name).with("strip")).resizable(false).exact_size(40.0).frame(frame.inner_margin(4)).show(root, |ui| {
            let icon = if name == "teams" { theme::icon::CLOSED } else { theme::icon::LEFT };
            *open = theme::icon_button(ui, icon, &format!("Show the {name}")).clicked();
            ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
        });
    } else if *open && let Some(state) = egui::PanelState::load(root.ctx(), name.into()) {
        *width = state.size().x.round();
    }
}

fn top_bar(ui: &mut egui::Ui, f: &mut Factory) {
    ui.horizontal(|ui| {
        ui.label(theme::bold(ui, "Crewdinator").size(16.0));
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Setup…").on_hover_text("Install Claude Code, the app, its menu entry and the programs it uses").clicked() {
                f.wizard = Some(wizard::Wizard::new());
            }
            if let Some(update) = update::latest() {
                update_notice(ui, f, &update);
            }
            // Once it is set up there is nothing left to do here.
            if !f.installed
                && ui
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
            // Nested desktops are X11 (Xephyr): there are none to preview on Windows.
            if cfg!(unix) {
                ui.add_space(8.0);
                theme::checkbox(ui, &mut f.store.desktop_preview, "Desktop previews")
                    .on_hover_text("Live thumbnails of the agents' nested desktops. Off: no screenshots are taken.");
                runner::DESKTOP_PREVIEW.store(f.store.desktop_preview && f.view == View::Chat, std::sync::atomic::Ordering::Relaxed);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if f.status == "Saved" {
                    ui.label(theme::small(ui, theme::icon::CHECK));
                }
                ui.add(egui::Label::new(theme::small(ui, &f.status)).truncate());
            });
        });
    });
}

/// Tells of a newer version of the app, with what there is to do about it.
fn update_notice(ui: &mut egui::Ui, f: &Factory, update::Update { version, step, .. }: &update::Update) {
    match step {
        update::Step::Found if f.store.auto_update => update::download(),
        update::Step::Found => {
            let text = format!("You have {}. Downloads the new version, which is installed at the next start.", update::VERSION);
            if ui.add(theme::primary(ui, &format!("Update to {version}"))).on_hover_text(text).clicked() {
                update::download();
            }
        }
        update::Step::Downloading => _ = ui.label(theme::small(ui, format!("Downloading {version}…"))),
        update::Step::Ready => {
            let button = ui.add_enabled(f.running.is_empty(), theme::primary(ui, &format!("Restart to update to {version}")));
            let button = button.on_hover_text(format!("You have {}. The new version is downloaded, and also installed when you next start the app.", update::VERSION));
            if button.on_disabled_hover_text("Restarting would stop the team that is running. The new version is also installed when you next start the app.").clicked() {
                update::restart();
            }
        }
        update::Step::Failed(why) | update::Step::Manual(why) => {
            if ui.button(format!("Get {version}")).on_hover_text(format!("You have {}. The app could not install the new version itself: {why}\nOpens its download page.", update::VERSION)).clicked() {
                os::open_url(&update::page(version));
            }
        }
    }
    if ui.link("What's new").clicked() {
        os::open_url(&update::page(version));
    }
}

/// The teams, the pages of the selected one, and the user's plan limits.
fn sidebar(ui: &mut egui::Ui, f: &mut Factory) {
    egui::Panel::bottom("limits").resizable(false).frame(egui::Frame::new()).show(ui, usage_panel);
    egui::ScrollArea::vertical().id_salt("teams").auto_shrink(false).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        let mut selected = f.selected;
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(theme::bold(ui, "Teams"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if theme::icon_button(ui, theme::icon::ADD, "New team").clicked() {
                    let teams = &mut f.store.teams;
                    let name = (teams.len() + 1..).map(|n| format!("Team {n}")).find(|n| teams.iter().all(|t| t.name != *n)).unwrap();
                    teams.push(Team::new(&name));
                    selected = f.store.teams.len() - 1;
                }
                if theme::icon_button(ui, theme::icon::IMPORT, "Import team…").clicked()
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
            });
        });
        let raised = ui.visuals().faint_bg_color;
        for (i, t) in f.store.teams.iter().enumerate() {
            let here = f.running.iter().filter(|((team, _), a)| *team == t.name && a.status() != Status::Exited).count();
            let live = f.sessions.iter().filter(|s| uses_team(&f.store, s, &t.name)).count();
            let (word, color) = if here + live > 0 { ("On", state_color(ui, NodeState::Working)) } else { ("Off", ui.visuals().weak_text_color()) };
            let mut hover = match (here, live) {
                (0, 0) => "Not running.".to_string(),
                (0, live) => format!("Terminal sessions: {live}."),
                (here, 0) => format!("Agents running: {here}."),
                (here, live) => format!("Agents running: {here}. Terminal sessions: {live}."),
            };
            if !t.enabled {
                hover += " Not sent at session start.";
            }
            if theme::nav(ui, "", &t.name, egui::RichText::new(word).size(12.0).color(color), (selected == i).then_some(raised)).on_hover_text(hover).clicked() {
                selected = i;
            }
        }
        if selected != f.selected {
            f.show_team(selected);
        }
        if f.store.teams.is_empty() {
            return;
        }
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.spacing_mut().interact_size.y = 20.0;
        let page = ui.visuals().selection.bg_fill;
        let run = [(View::Chat, theme::icon::CHAT, "Chat"), (View::Usage, theme::icon::USAGE, "Usage")];
        let configure = [
            (View::Design, theme::icon::DESIGN, "Design"),
            (View::Roles, theme::icon::ROLES, "Roles"),
            (View::Actions, theme::icon::ACTIONS, "Actions"),
            (View::Routines, theme::icon::ROUTINES, "Routines"),
            (View::Secrets, theme::icon::SECRETS, "Secrets"),
            (View::Remote, theme::icon::REMOTE, "Remote link"),
        ];
        for (title, views) in [("Run", &run[..]), ("Configure", &configure[..])] {
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                theme::caption(ui, title);
            });
            ui.add_space(3.0);
            for &(view, icon, name) in views {
                if theme::nav(ui, icon, name, "".into(), (f.view == view).then_some(page)).clicked() {
                    f.view = view;
                }
            }
            ui.add_space(8.0);
        }
    });
}

/// The selected team: what it used, and its start and stop.
fn team_header(ui: &mut egui::Ui, f: &mut Factory) {
    f.selected = f.selected.min(f.store.teams.len() - 1);
    let mut stop = false;
    let team = &mut f.store.teams[f.selected];
    let running = f.running.keys().any(|(t, _)| *t == team.name);
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 46.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().interact_size.y = 36.0;
        // With their texts the controls take 700 points, and the team's name needs some too.
        let wide = ui.available_width() > 900.0;
        if running {
            stop = ui.add(theme::danger(ui, theme::icon::STOP, "Stop team")).clicked();
            let agents = || f.running.iter().filter(|((t, _), _)| *t == team.name).map(|(_, a)| a);
            let outline = ui.visuals().widgets.inactive.bg_stroke;
            let look = |b: egui::Button<'static>| b.frame_when_inactive(true).stroke(outline).min_size(egui::vec2(36.0, 36.0));
            let pause = ui.add_enabled_ui(agents().any(Agent::can_pause), |ui| {
                theme::tool(ui, theme::icon::PAUSE, "Pause all", "Interrupt every agent that is working and stop its subagents. Each one waits until you send it a message.", wide, look)
            });
            if pause.inner.on_disabled_hover_text("Pause all\nNo agent is working.").clicked() {
                agents().for_each(Agent::pause);
            }
            let message = ui.add_enabled_ui(agents().any(|a| a.status() != Status::Exited), |ui| {
                theme::tool(ui, theme::icon::MESSAGE_ALL, "Message all", "Send every agent of the team the same message.", wide, look)
            });
            if message.inner.on_disabled_hover_text("Message all\nNo agent is running.").clicked() {
                f.message_all = Some((team.name.clone(), String::new()));
            }
        } else if ui.add_enabled(!team.members.is_empty(), theme::primary(ui, "Start team")).on_disabled_hover_text("Add an agent in Design first.").clicked() {
            start_team(team, &mut f.running, &mut f.tags, &f.planner);
        }
        ui.add_space(8.0);
        ui.add_enabled_ui(!running, |ui| {
            let hint = "What the agents may do without asking you. auto: Claude Code judges each call. acceptEdits: file edits in the team folder. manual: little more than reading. The rest comes to you as a card with Allow and Deny, and the agent waits. dontAsk denies it instead, and bypassPermissions allows everything.";
            let combo = theme::combo("perm", &team.permission_mode).width(0.0).show_ui(ui, |ui| {
                for mode in team::PERMISSION_MODES {
                    ui.selectable_value(&mut team.permission_mode, mode.to_string(), mode);
                }
            });
            combo.response.on_hover_text(hint).on_disabled_hover_text(hint);
        });
        // The team's name comes before these.
        if ui.available_width() > 400.0 {
            ui.label("Permissions");
        }
        ui.add_space(8.0);
        if running && ui.available_width() > 300.0 {
            usage_view::run(ui, f.ledger.book(team));
        }
        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(egui::Label::new(theme::bold(ui, &team.name).size(20.0)).truncate());
            let mut paused: Vec<&str> = f.running.iter().filter(|((t, _), a)| *t == team.name && a.paused()).map(|((_, name), _)| if *name == team.lead_name() { "Team lead" } else { name.as_str() }).collect();
            paused.sort_unstable();
            // In the place of the folder, so that it takes no room from the controls.
            if paused.is_empty() {
                let dir = egui::RichText::new(team.working_dir()).monospace().color(ui.visuals().weak_text_color());
                ui.add(egui::Label::new(dir).truncate());
            } else {
                let text = if let [_] = paused[..] { "1 agent paused".to_string() } else { format!("{} agents paused", paused.len()) };
                let why = "Each one waits for a message from you, and does not react to its teammates before that. Until then the app starts nothing in this team by itself. Message all sets all of them going again.";
                ui.add(egui::Label::new(egui::RichText::new(text).color(state_color(ui, NodeState::Paused))).truncate()).on_hover_text(format!("Paused: {}\n{why}", paused.join(", ")));
            }
        });
    });
    if stop {
        let name = team.name.clone();
        f.stop(Some(&name));
    }
}

/// What the agents wait for the user to answer, as (team, agent, its session, question). Oldest first, so that a new one
/// does not move the buttons of those on screen.
fn questions(running: &Running) -> Vec<(&String, &String, &Agent, runner::Question)> {
    let mut all: Vec<_> = running.iter().flat_map(|((team, agent), a)| a.questions().into_iter().map(move |q| (team, agent, a, q))).collect();
    all.sort_by_key(|(.., q)| q.at);
    all
}

/// The agents' pending questions and permission requests, then their notifications newest first, in the page's top-right corner.
fn notifications(ctx: &egui::Context, rect: egui::Rect, f: &mut Factory) {
    let questions = questions(&f.running);
    if f.notifications.is_empty() && questions.is_empty() {
        return;
    }
    let list = &mut f.notifications;
    let mut dismiss = None;
    egui::Area::new("notifications".into())
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(rect.right() - ctx.content_rect().right() - 10.0, rect.top() + 10.0))
        .show(ctx, |ui| {
            ui.set_max_width(320.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            for (team, agent, a, q) in &questions {
                if let Some(tool) = &q.tool {
                    if q.new {
                        let call = runner::tool_summary(&serde_json::json!({ "name": tool, "input": q.input }));
                        os::notify(&format!("{agent} ({team}) needs your permission"), &call, true);
                        f.links.forward_notification(&f.store.teams, team, &format!("{agent} needs permission on that machine: {call}"));
                    }
                    if let Some(allow) = ui.push_id(&q.request_id, |ui| permission_card(ui, agent, tool, &q.input)).inner {
                        a.permit(&q.request_id, allow);
                    }
                    continue;
                }
                if q.new {
                    let first = q.input["questions"][0]["question"].as_str().unwrap_or("");
                    os::notify(&format!("{agent} ({team}) asks"), first, true);
                    f.links.forward_notification(&f.store.teams, team, &format!("{agent} asks: {first}"));
                }
                let picks = f.answers.entry(q.request_id.clone()).or_default();
                if let Some(answers) = ui.push_id(&q.request_id, |ui| question_card(ui, agent, &q.input, picks)).inner {
                    a.answer(&q.request_id, answers);
                    f.answers.remove(&q.request_id);
                }
            }
            for (i, (team, text, _)) in list.iter().enumerate().rev() {
                notice(ui).show(ui, |ui| {
                    let title = theme::bold(ui, team);
                    theme::split(ui, |ui| _ = ui.add(egui::Label::new(title).truncate()), |ui| {
                        if theme::icon_button(ui, theme::icon::CLOSE, "Dismiss").clicked() {
                            dismiss = Some(i);
                        }
                    });
                    links::label(ui, text, None);
                });
            }
            if list.len() > 1 && ui.add(egui::Button::new("Dismiss all").fill(ui.visuals().window_fill)).clicked() {
                dismiss = Some(usize::MAX);
            }
        });
    match dismiss {
        Some(usize::MAX) => list.clear(),
        Some(i) => _ = list.remove(i),
        None => {}
    }
}

/// The box of a notification or a question, which is over the page.
fn notice(ui: &egui::Ui) -> egui::Frame {
    theme::card(ui).fill(ui.visuals().window_fill).shadow(ui.visuals().popup_shadow)
}

/// One permission request, with all of the call's input; returns whether the user allows it once they decided.
fn permission_card(ui: &mut egui::Ui, agent: &str, tool: &str, input: &serde_json::Value) -> Option<bool> {
    let mut decision = None;
    notice(ui).stroke(egui::Stroke::new(1.5, ui.visuals().hyperlink_color)).show(ui, |ui| {
        ui.label(theme::bold(ui, format!("{agent} wants to use {tool}")));
        // Always with its bar when there is more to read than fits.
        ui.spacing_mut().scroll = egui::style::ScrollStyle { foreground_color: true, ..egui::style::ScrollStyle::solid() };
        egui::ScrollArea::vertical().max_height(200.0).auto_shrink([false, true]).show(ui, |ui| {
            for (name, value) in input_fields(input) {
                if !name.is_empty() {
                    ui.label(theme::small(ui, name));
                }
                ui.add(egui::Label::new(egui::RichText::new(value).monospace()).wrap());
            }
        });
        ui.horizontal(|ui| {
            // The next card moves up to where this one was: the second click of a double click is not for it.
            let clicked = |r: egui::Response| r.clicked() && !r.double_clicked();
            if clicked(ui.add(theme::primary(ui, "Allow"))) {
                decision = Some(true);
            }
            if clicked(ui.button("Deny")) {
                decision = Some(false);
            }
        });
    });
    decision
}

/// Every field of a tool's input as (name, text): first what the call is about, without a name.
fn input_fields(input: &serde_json::Value) -> Vec<(&str, String)> {
    let text = |v: &serde_json::Value| v.as_str().map_or_else(|| serde_json::to_string_pretty(v).unwrap_or_default(), String::from);
    let Some(fields) = input.as_object() else { return vec![("", text(input))] };
    let main = ["command", "file_path", "notebook_path", "url"].into_iter().find(|k| fields.contains_key(*k));
    let rest = fields.iter().filter(|(k, _)| Some(k.as_str()) != main);
    main.map(|k| ("", text(&fields[k]))).into_iter().chain(rest.map(|(k, v)| (k.as_str(), text(v)))).collect()
}

/// One AskUserQuestion: every question with its options and an "Other" field; returns the answers once submitted.
fn question_card(ui: &mut egui::Ui, agent: &str, input: &serde_json::Value, picks: &mut Vec<(Vec<bool>, String)>) -> Option<serde_json::Map<String, serde_json::Value>> {
    let questions = input["questions"].as_array().map(Vec::as_slice).unwrap_or_default();
    picks.resize_with(questions.len(), Default::default);
    let mut submit = false;
    notice(ui).stroke(egui::Stroke::new(1.5, ui.visuals().hyperlink_color)).show(ui, |ui| {
        ui.label(theme::bold(ui, format!("{agent} asks")));
        // The button under them stays in the window.
        let height = (ui.ctx().content_rect().bottom() - ui.cursor().top() - 72.0).max(120.0);
        egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, true]).show(ui, |ui| {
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
                if ui.add(theme::field(other).hint_text("Other…").desired_width(f32::INFINITY)).changed() && !multi && !other.is_empty() {
                    ticked.iter_mut().for_each(|t| *t = false);
                }
            }
        });
        let ready = picks.iter().all(|(t, o)| t.contains(&true) || !o.trim().is_empty());
        submit = ui.add_enabled(ready, theme::primary(ui, "Answer")).clicked();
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

/// What is shown of the selected team: the page picked on the left.
fn page(ui: &mut egui::Ui, f: &mut Factory, remotes: Option<&remote::Remotes>) {
    let frame = egui::Frame::new().fill(ui.visuals().panel_fill).stroke(ui.visuals().widgets.noninteractive.bg_stroke).corner_radius(16.0);
    if f.store.teams.is_empty() {
        ui.centered_and_justified(|ui| ui.label("Create a team with + at the top left, or import one."));
        return;
    }
    let chat = f.view == View::Chat;
    frame.inner_margin(if chat { 0 } else { 24 }).show(ui, |ui| {
        // As the side panels: what is too wide is cut, and does not grow the page.
        let rect = ui.available_rect_before_wrap();
        let mut inner = ui.new_child(UiBuilder::new().id_salt("page").max_rect(rect));
        inner.set_clip_rect(rect.intersect(ui.clip_rect()));
        if chat { chat_page(&mut inner, f, remotes) } else { settings_page(&mut inner, f) }
        ui.allocate_rect(rect, egui::Sense::hover());
    });
    action_dialogs(ui.ctx(), f);
    message_all_dialog(ui.ctx(), f);
    presets::dialog(ui.ctx(), &mut f.preset, &mut f.store.teams);
}

/// The agents, and the chat of the picked one.
fn chat_page(ui: &mut egui::Ui, f: &mut Factory, remotes: Option<&remote::Remotes>) {
    let team = &f.store.teams[f.selected];
    let lead = team.lead_name();
    if remote_view::parse(&f.chat_with).is_none() && f.chat_with != lead && team.members.iter().all(|m| m.name != f.chat_with) {
        f.chat_with = lead;
    }
    let sessions: Vec<&live::Session> = f.sessions.iter().filter(|s| uses_team(&f.store, s, &team.name)).collect();
    let rows = agent_rows(team, &f.running, &sessions, f.board.list(team).map_or(&[], |l| &l.tasks));
    let groups = remote_view::groups(&remote_view::shown(team, remotes));
    let team = &mut f.store.teams[f.selected];
    let width = (ui.available_width() * 0.27).clamp(140.0, 208.0);
    let list = egui::Panel::left("agents").resizable(false).exact_size(width).frame(egui::Frame::new().inner_margin(12));
    let clicked = list.show(ui, |ui| {
        let clicked = agents::list(ui, &rows, &groups, &f.chat_with, |ui, on| agent_menu(ui, team, on, &mut f.copied, &mut f.store.theme));
        ui.allocate_rect(ui.available_rect_before_wrap(), egui::Sense::hover());
        clicked
    });
    if let Some(key) = clicked.inner {
        f.chat_with = key;
    }
    if remote_view::parse(&f.chat_with).is_some() {
        if let Some(status) = remote_view::panel(ui, remotes, &mut f.chats, &mut f.chat_with, &mut f.draft) {
            f.status = status;
        }
        return;
    }
    let chat = Chat {
        views: &mut f.chats,
        running: &mut f.running,
        tags: &mut f.tags,
        handoffs: &mut f.handoffs,
        planner: &mut f.planner,
        ledger: &mut f.ledger,
        board: &f.board,
        workspaces: &mut f.workspaces,
        chat_with: &f.chat_with,
        draft: &mut f.draft,
        attachments: &mut f.attachments,
    };
    chat_view(ui, team, chat, &mut f.history, &f.store.history);
}

/// The Usage page, and those that set the team up.
fn settings_page(ui: &mut egui::Ui, f: &mut Factory) {
    let mut delete = false;
    let mut export = false;
    let others: Vec<String> = f.store.teams.iter().enumerate().filter(|(i, _)| *i != f.selected).map(|(_, t)| t.name.clone()).collect();
    let team = &mut f.store.teams[f.selected];
    let running: Vec<String> = f.running.keys().filter(|(t, _)| *t == team.name).map(|(_, agent)| agent.clone()).collect();
    let none = |_: &mut egui::Ui| {};
    egui::ScrollArea::vertical().id_salt(f.view as u8).auto_shrink(false).show(ui, |ui| {
        ui.set_max_width(ui.available_width().min(760.0));
        ui.spacing_mut().item_spacing.y = 8.0;
        match f.view {
            View::Design => {
                page_title(ui, "Design", "", |ui| {
                    delete = ui.add(theme::danger(ui, theme::icon::DELETE, "Delete team")).clicked();
                    export = ui.button("Export…").on_hover_text("Save this team to a JSON file").clicked();
                });
                team_editor(ui, team, &others, !running.is_empty(), &models::offered(&team.name, &f.running));
                section(ui, "Git worktrees", |ui| f.workspaces.settings(ui, team, &f.running, &f.sessions));
                section(ui, "Agents", |ui| members_editor(ui, team, &running));
                section(ui, "Prompt sent at session start", |ui| prompt_preview(ui, team));
            }
            View::Roles => {
                let about = "Default prompts for this team's agents. An agent uses its role's prompt, model and effort here, and follows edits to them, unless \"Override role prompt\" is ticked on it in Design. A role named Developer, QA or Reviewer replaces that built-in role's prompt.";
                page_title(ui, "Roles", about, |ui| {
                    if ui.button("Recommended models…").on_hover_text("See a model and effort for each role, and apply them if you like them").clicked() {
                        f.preset = Some(presets::Preview::open(team, &f.running));
                    }
                });
                roles_editor(ui, team);
            }
            View::Actions => {
                page_title(ui, "Actions", "Prompts you send to the team lead with ▶, after filling in their fields. Write {{key}} in a prompt where a field's value goes.", none);
                actions_page(ui, team, &mut f.action_edit, &mut f.action_run);
            }
            View::Routines => {
                page_title(ui, "Routines", "Prompts sent to the lead on a schedule, while the app and the lead are running. Missed runs are skipped.", none);
                routines_editor(ui, team);
            }
            View::Secrets => {
                page_title(ui, "Secrets", "Passwords and tokens the team's agents fetch when they need one. Values stay in the OS keychain and are never shown again.", none);
                if let Some(status) = secrets_editor(ui, team, &mut f.secret_form, &secrets::Keychain) {
                    f.status = status;
                }
            }
            View::Remote => {
                let about = "Share overflow tasks with this team's Crewdinator on another machine. The master keeps the queue; a worker connects to it, takes a task whenever its team is idle and streams its progress back.";
                page_title(ui, "Remote link", about, none);
                if let Some(status) = remote::settings_ui(ui, team, &mut f.remote_form, &mut f.links) {
                    f.status = status;
                }
            }
            View::Usage => {
                page_title(ui, "Usage", "What the team's agents used. A run goes from Start team to Stop team, or until the app exits.", none);
                usage_view::page(ui, f.ledger.book(team), f.board.list(team).map(|l| &**l));
            }
            View::Chat => {}
        }
    });
    if export && let Some(path) = pick_file(true, &format!("{}.json", f.store.teams[f.selected].name)) {
        f.status = match Store::export(&f.store.teams[f.selected], &path) {
            Ok(()) => format!("Exported to {}", path.display()),
            Err(e) => format!("Export failed: {e}"),
        };
    }
    if delete {
        let name = f.store.teams[f.selected].name.clone();
        f.stop(Some(&name));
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

/// A page's name, its actions at the right end of that row, and what the page is for.
fn page_title(ui: &mut egui::Ui, name: &str, about: &str, actions: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        theme::split(ui, |ui| _ = ui.label(theme::bold(ui, name).size(20.0)), actions);
        if !about.is_empty() {
            ui.label(theme::small(ui, about));
        }
    });
    ui.add_space(8.0);
}

fn state_of_agent(agent: &Agent) -> NodeState {
    match agent.status() {
        // Also while its turn is still being interrupted.
        _ if agent.paused() => NodeState::Paused,
        Status::Starting => NodeState::Starting,
        Status::Working => NodeState::Working,
        Status::Idle => NodeState::Idle,
        Status::Exited => NodeState::Failed,
    }
}

/// How an agent is by a terminal session's subagent status (reported by the mod).
fn state_of_live(status: &str) -> NodeState {
    match status {
        "running" | "pending" => NodeState::Working,
        "idle" | "waiting" => NodeState::Idle,
        "completed" => NodeState::Done,
        _ => NodeState::Failed,
    }
}

/// The team's agents, lead first: what the app runs, else what the mod reports from a terminal session.
fn agent_rows(team: &Team, running: &Running, sessions: &[&live::Session], tasks: &[tasks::Task]) -> Vec<agents::Row> {
    let row = |name: String, title: &str, role: &str, live: Option<NodeState>| {
        let agent = running.get(&(team.name.clone(), name.clone()));
        let task = tasks.iter().find(|t| t.in_progress() && t.owner.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(&name)));
        agents::Row {
            title: title.into(),
            role: role.into(),
            state: agent.map(state_of_agent).or(live).unwrap_or(NodeState::Off),
            task: task.map(|t| (t.id.clone(), t.subject.clone())),
            activity: String::new(),
            thumbnail: agent.and_then(|a| a.thumbnail()),
            key: name,
        }
    };
    let lead = row(team.lead_name(), "Team lead", "", (!sessions.is_empty()).then_some(NodeState::Working));
    let members = team.members.iter().map(|m| {
        let live = sessions.iter().find_map(|s| s.agent(&m.name)).map(|a| state_of_live(&a.status));
        row(m.name.clone(), &m.name, m.role_label(), live)
    });
    std::iter::once(lead).chain(members).collect()
}

fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.into() } else { format!("{}…", text.chars().take(max - 1).collect::<String>()) }
}

fn task_panel(ui: &mut egui::Ui, f: &mut Factory, remotes: Option<&remote::Remotes>) {
    let Some(team) = f.store.teams.get(f.selected) else { return };
    // What is wider than the panel is cut: wrap everything, rows and long paths included.
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    ui.spacing_mut().item_spacing.y = 8.0;
    // A remote agent that is picked shows its own team's list, read-only.
    if f.view == View::Chat
        && let Some((machine, remote_team, _)) = remote_view::parse(&f.chat_with)
    {
        let (list, stale, runs) = remotes
            .and_then(|r| r.snapshots().into_iter().find(|s| s.machine == machine && s.team == remote_team))
            .map(|s| (s.tasks, s.stale, s.members.into_iter().filter(|m| s.connected && s.running && m.activity != "stopped").map(|m| (m.name, if m.busy { NodeState::Working } else { NodeState::Idle })).collect::<Vec<_>>()))
            .unwrap_or_default();
        tasks_title(ui, &list, |_| {});
        ui.label(theme::small(ui, format!("{remote_team} on {machine}, read-only")));
        stale_note(ui, stale.as_deref());
        if !list.is_empty() {
            task_list(ui, &list, &runs, &|_| Trace::default(), &mut |_, _| {});
        } else if stale.is_none() {
            ui.weak("No tasks on that team's list.");
        }
        return;
    }
    let list = f.board.list(team).cloned();
    let can_clear = f.board.can_clear(team);
    let mut clear = false;
    let tasks = list.as_ref().map_or(&[][..], |l| &l.tasks);
    tasks_title(ui, tasks, |ui| {
        // Also for an unreadable list: clearing it is a way out.
        if !tasks.is_empty() || list.as_ref().is_some_and(|l| l.stale.is_some()) {
            clear = ui
                .add_enabled(can_clear, egui::Button::new("Clear").frame_when_inactive(false))
                .on_hover_text("Delete every task of this team's list")
                .on_disabled_hover_text("The last Clear failed. Available again once the whole list can be read.")
                .clicked();
        }
    });
    let path = egui::RichText::new(format!("~/.claude/tasks/{}", team.task_list_id())).monospace().color(ui.visuals().weak_text_color());
    ui.label(path).on_hover_text("The team's shared task list");
    if clear {
        f.clear_tasks();
    }
    let team = &f.store.teams[f.selected];
    let runs = f.running.iter().filter(|((t, _), a)| *t == team.name && a.status() != Status::Exited).map(|((_, name), a)| (name.clone(), state_of_agent(a))).collect::<Vec<_>>();
    let trace = |task: &tasks::Task| {
        let cost = f.ledger.book(team).map_or(0.0, |b| b.cost_of(task));
        let (sent, failed) = f.handoffs.about(&team.name, &task.id);
        let said = (sent > 0).then(|| format!("{sent} message{}", if sent == 1 { "" } else { "s" }));
        Trace {
            cost: if cost > 0.0 { dollars(cost) } else { String::new() },
            said: said.into_iter().chain((failed > 0).then(|| format!("{failed} not sent"))).collect::<Vec<_>>().join(" · "),
            who: task.owner.clone().filter(|o| team.members.iter().any(|m| m.name == *o)).unwrap_or_else(|| team.lead_name()),
        }
    };
    let asked = team_list(ui, list.as_deref(), &runs, &trace, &mut |ui, task| {
        // One with a worktree has its results on record, with the commit.
        if let Some(failures @ 1..) = f.store.check(&team.name, task).map(|c| c.failures)
            && !sessions::Places::has(&mut f.workspaces, team, task)
        {
            let times = if failures == 1 { String::new() } else { format!(" {failures} times in a row") };
            ui.colored_label(state_color(ui, NodeState::Failed), format!("QA: failed{times}"));
        }
        f.workspaces.card(ui, team, task, list.as_deref().unwrap_or(&tasks::List::default()), &mut f.running);
    });
    if let Some(who) = asked {
        (f.chat_with, f.view) = (who, View::Chat);
    }
}

/// The panel's title, how much of `tasks` is done, and `end` at the right end.
fn tasks_title(ui: &mut egui::Ui, tasks: &[tasks::Task], end: impl FnOnce(&mut egui::Ui)) {
    let done = tasks.iter().filter(|t| t.done()).count();
    let start = |ui: &mut egui::Ui| {
        ui.label(theme::bold(ui, "Tasks").size(16.0));
        if !tasks.is_empty() {
            ui.add(egui::Label::new(theme::small(ui, format!("{done} of {} done", tasks.len()))).truncate());
        }
    };
    theme::split(ui, start, end);
    if !tasks.is_empty() {
        theme::bar(ui, done as f32 / tasks.len() as f32, state_color(ui, NodeState::Done));
    }
}

/// What agents used on a task and said about it, each empty for nothing, and whose chat has more.
#[derive(Default)]
struct Trace {
    cost: String,
    said: String,
    who: String,
}

/// The displayed team's own list, or that it is not read yet. `runs`: the agents that run, and how they are; `more` adds to what is shown of
/// a task. Returns the agent whose chat was asked for.
fn team_list(ui: &mut egui::Ui, list: Option<&tasks::List>, runs: &[(String, NodeState)], trace: &dyn Fn(&tasks::Task) -> Trace, more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) -> Option<String> {
    stale_note(ui, list.and_then(|l| l.stale.as_deref()));
    match list {
        Some(l) if !l.tasks.is_empty() => return task_list(ui, &l.tasks, runs, trace, more),
        Some(l) if l.version > 0 => _ = ui.weak("No tasks yet. The lead plans the work here once you give it something to do."),
        _ => _ = ui.weak("Loading…"),
    }
    None
}

/// Says that a task list may be out of date, and why.
fn stale_note(ui: &mut egui::Ui, stale: Option<&str>) {
    if let Some(why) = stale {
        let text = format!("Not up to date, part of the list cannot be read: {why}");
        ui.label(egui::RichText::new(text).small().color(ui.visuals().error_fg_color));
    }
}

/// The tasks: what is being worked on, then what is waiting, then what is done.
fn task_list(ui: &mut egui::Ui, list: &[tasks::Task], runs: &[(String, NodeState)], trace: &dyn Fn(&tasks::Task) -> Trace, more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) -> Option<String> {
    let mut asked = None;
    egui::ScrollArea::vertical().id_salt("tasks").auto_shrink(false).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for title in ["In progress", "Waiting", "Done"] {
            let group = |t: &&tasks::Task| title == if t.in_progress() { "In progress" } else if t.done() { "Done" } else { "Waiting" };
            let mut tasks = list.iter().filter(group).peekable();
            if tasks.peek().is_none() {
                continue;
            }
            ui.add_space(8.0);
            theme::caption(ui, title);
            ui.add_space(if title == "Done" { 4.0 } else { 8.0 });
            for task in tasks {
                in_view(ui, ui.id().with((&task.id, &task.subject, &task.status)), |ui| {
                    let trace = trace(task);
                    let clicked = if task.done() { done_task(ui, task, &trace, more) } else { open_task(ui, task, task.waits(list), runs, &trace, more) };
                    if clicked {
                        asked = Some(trace.who);
                    }
                });
            }
        }
    });
    asked
}

/// Draws `add`, or only leaves the room it took last time while that is out of view: a list of hundreds is drawn every frame.
fn in_view(ui: &mut egui::Ui, id: egui::Id, add: impl FnOnce(&mut egui::Ui)) {
    let width = ui.available_width();
    if let Some((_, height)) = ui.data(|d| d.get_temp::<(f32, f32)>(id)).filter(|(w, _)| *w == width)
        && !ui.is_rect_visible(egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height)))
    {
        ui.allocate_space(egui::vec2(width, height));
        return;
    }
    let height = ui.scope_builder(UiBuilder::new().id(id), add).response.rect.height();
    ui.data_mut(|d| d.insert_temp(id, (width, height)));
}

/// The card of a task that is not done. True if its trace is clicked.
fn open_task(ui: &mut egui::Ui, task: &tasks::Task, waits: bool, runs: &[(String, NodeState)], trace: &Trace, more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) -> bool {
    let doing = task.in_progress();
    let fill = if doing { ui.visuals().panel_fill } else { Color32::TRANSPARENT };
    let clicked = theme::card(ui).fill(fill).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::compact(ui);
        ui.label(task_title(ui, task));
        let description = task.description.trim();
        if doing && !description.is_empty() && description != task.subject.trim() {
            ui.label(ellipsize(description, 160));
        }
        let owner = task.owner.as_ref();
        let state = owner.and_then(|o| runs.iter().find(|(name, _)| name == o)).map(|(_, state)| *state);
        let who = owner.map(|o| if doing && state.is_some() { format!("{o} is on it") } else { o.clone() });
        let meta = who.into_iter().chain(waits.then(|| format!("waits on #{}", task.blocked_by.join(", #")))).collect::<Vec<_>>().join(" · ");
        let end = [&trace.cost, &trace.said].map(String::as_str).into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · ");
        let mut clicked = false;
        if !meta.is_empty() || !end.is_empty() {
            ui.add_space(4.0);
            let dot = doing && owner.is_some();
            if dot {
                let line = ui.text_style_height(&egui::TextStyle::Small);
                theme::dot(ui, ui.cursor().min + egui::vec2(4.0, line / 2.0), state.unwrap_or(NodeState::Off));
            }
            let meta = if doing { egui::RichText::new(meta) } else { theme::small(ui, meta) };
            clicked = inset(ui, if dot { 16.0 } else { 0.0 }, |ui| traced(ui, meta.into(), &end, &trace.who));
        }
        more(ui, task);
        clicked
    });
    ui.add_space(8.0);
    clicked.inner
}

/// The row of a task that is done. True if its trace is clicked.
fn done_task(ui: &mut egui::Ui, task: &tasks::Task, trace: &Trace, more: &mut dyn FnMut(&mut egui::Ui, &tasks::Task)) -> bool {
    ui.add_space(10.0);
    let line = ui.text_style_height(&egui::TextStyle::Body);
    ui.painter().text(ui.cursor().min + egui::vec2(8.0, line / 2.0), egui::Align2::CENTER_CENTER, theme::icon::CHECK, egui::FontId::proportional(16.0), state_color(ui, NodeState::Done));
    let clicked = inset(ui, 28.0, |ui| {
        theme::compact(ui);
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut clicked = traced(ui, task_title(ui, task).into(), &trace.cost, &trace.who);
        let owner = task.owner.as_deref().unwrap_or_default();
        if !owner.is_empty() || !trace.said.is_empty() {
            clicked |= traced(ui, theme::small(ui, owner).into(), &trace.said, &trace.who);
        }
        ui.spacing_mut().item_spacing.y = 4.0;
        more(ui, task);
        clicked
    });
    ui.add_space(10.0);
    ui.add(egui::Separator::default().spacing(1.0));
    clicked
}

/// "#8 Fix login", the number weak, and bold while somebody is on it.
fn task_title(ui: &egui::Ui, task: &tasks::Task) -> egui::text::LayoutJob {
    let text = |text: String| if task.in_progress() { theme::bold(ui, text) } else { egui::RichText::new(text).color(ui.visuals().text_color()) }.size(14.0);
    joined(ui, [text(format!("#{} ", task.id)).color(ui.visuals().weak_text_color()), text(task.subject.clone())])
}

/// Texts of different looks as one, so that they wrap or are cut together.
fn joined(ui: &egui::Ui, parts: impl IntoIterator<Item = egui::RichText>) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    parts.into_iter().for_each(|part| part.append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center));
    job
}

/// `add`, with `left` free before it.
fn inset<R>(ui: &mut egui::Ui, left: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let rect = egui::Rect::from_min_max(ui.cursor().min + egui::vec2(left, 0.0), ui.max_rect().max);
    ui.scope_builder(UiBuilder::new().max_rect(rect), add).inner
}

/// `start`, with a part of a task's trace at the right end of its first line, or under it where there is no room.
/// `who`: whose chat a click on the trace asks for. True if it is clicked.
fn traced(ui: &mut egui::Ui, start: egui::WidgetText, trace: &str, who: &str) -> bool {
    if trace.is_empty() {
        ui.label(start);
        return false;
    }
    let show = |ui: &mut egui::Ui| {
        let hover = format!("What agents used on this task alone, and their messages that name it since the app was started. Click for the chat of {who}.");
        ui.add(egui::Label::new(theme::small(ui, trace)).sense(egui::Sense::click())).on_hover_text(hover).clicked()
    };
    let size = |text: egui::WidgetText| {
        let galley = text.into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Body);
        galley.size()
    };
    let (all, line, end) = (ui.available_width(), size(start.clone()), size(theme::small(ui, trace).into()).x);
    let room = all - end - 12.0;
    // A short one stays beside a text that wraps.
    if line.x > room && end > all / 3.0 {
        ui.label(start);
        return show(ui);
    }
    let at = egui::Rect::from_min_size(ui.cursor().min + egui::vec2(room, 0.0), egui::vec2(end + 12.0, line.y));
    let clicked = show(&mut ui.new_child(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center))));
    ui.scope(|ui| {
        ui.set_max_width(room);
        ui.label(start);
    });
    clicked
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

/// Files picked by `pick_attachments`, waiting for the chat to take them.
static PICKED_FILES: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Opens a file chooser on a thread so the UI keeps running.
fn pick_attachments(ctx: egui::Context) {
    std::thread::spawn(move || {
        // Not while it is locked: the chat takes it every frame.
        let files = os::pick_files();
        PICKED_FILES.lock().unwrap().extend(files);
        ctx.request_repaint();
    });
}

/// A form: `rows` has a `form_row` for each value.
fn form(ui: &mut egui::Ui, id: impl egui::AsIdSalt, rows: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 12.0]).show(ui, rows);
}

/// What a value is called, its fields, and what there is to say about them below. Returns the name's response.
fn form_row(ui: &mut egui::Ui, name: &str, about: &str, add: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    // Each in a scope of its own, or the grid would centre the name on fields that take several lines and overlap these.
    let name = ui.vertical(|ui| ui.horizontal(|ui| ui.label(name)).inner).inner;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        add(ui);
        if !about.is_empty() {
            ui.label(theme::small(ui, about));
        }
    });
    ui.end_row();
    name
}

/// A section of the Design page under a title that collapses it, open by default. The id comes from the title alone, so
/// a section stays open or closed when switching teams. Returns what `add` returned, or None while collapsed.
fn section<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> Option<R> {
    ui.add_space(8.0);
    theme::fold(theme::bold(ui, title)).id_salt(("design_section", title)).default_open(true).show_unindented(ui, add).body_returned
}

/// `others`: the names of the other teams. `offered`: the models Claude Code is known to offer the team; empty when that is
/// not known.
fn team_editor(ui: &mut egui::Ui, team: &mut Team, others: &[String], running: bool, offered: &[models::Model]) {
    form(ui, "team", |ui| {
        form_row(ui, "Name", "", |ui| {
            ui.horizontal_wrapped(|ui| {
                // The lead's name is made from it, and is not to be that of an agent either.
                let agents = &team.members;
                let taken = |name: &str| others.iter().any(|o| o.trim() == name) || agents.iter().any(|m| m.name.trim() == Team::new(name).lead_name());
                let taken = name_field(ui, egui::Id::new((&team.id, "name")), &mut team.name, running, taken);
                theme::checkbox(ui, &mut team.enabled, "Send at session start");
                if taken {
                    name_taken(ui);
                }
            });
        });
        form_row(ui, "Directory", "Only sessions started in this folder get the team. Empty: every session.", |ui| {
            if let Some(dir) = take_picked_dir(&team.name) {
                team.directory = dir;
            }
            let mut browse = false;
            let (directory, typing) = (&mut team.directory, &mut team.typing);
            theme::split(ui, |ui| *typing = ui.add(theme::field(directory).desired_width(f32::INFINITY)).has_focus(), |ui| browse = ui.button("Browse…").on_hover_text("Choose the folder").clicked());
            if browse {
                pick_dir(ui.ctx().clone(), team.name.clone(), &team.directory);
            }
        });
        form_row(ui, "Lead model", "Also used by agents and roles left on \"lead's\".", |ui| {
            ui.horizontal_wrapped(|ui| {
                pick(ui, "lead_model", &mut team.lead_model, &MODELS, "default");
                wrap_before_combo(ui, "Effort", if team.lead_effort.is_empty() { "default" } else { &team.lead_effort });
                ui.label("Effort");
                pick(ui, "lead_effort", &mut team.lead_effort, &EFFORTS, "default");
            });
        });
        form_row(ui, "Sessions", team.sessions.explained(), |ui| {
            ui.horizontal_wrapped(|ui| {
                use team::SessionPolicy::Adaptive;
                let label = |p: team::SessionPolicy| if p == Adaptive { "Adaptive (pilot)" } else { p.label() };
                theme::combo("sessions", label(team.sessions)).show_ui(ui, |ui| {
                    for p in team::SessionPolicy::ALL {
                        ui.selectable_value(&mut team.sessions, p, label(p)).on_hover_text(p.explained());
                    }
                });
                if team.sessions == Adaptive {
                    ui.label("Context limit");
                    ui.add(egui::DragValue::new(&mut team.context_limit).speed(1000).range(10_000..=1_000_000).suffix(" tokens"))
                        .on_hover_text("A session that holds this much gets no other task: the agent starts a new one. At least 10,000.");
                }
            });
        });
        let about = "The stronger model an agent goes on with once a task of it failed QA twice in a row, for that task only. An agent with a model of its own keeps it.";
        form_row(ui, "Escalate to", about, |ui| {
            // Nothing is weaker than Haiku.
            let mut names: Vec<&str> = MODELS.into_iter().filter(|m| *m != "haiku" && (m.is_empty() || offered.is_empty() || models::efforts(offered, m).is_some())).collect();
            let picked = team.escalate_to.clone();
            if !names.contains(&picked.as_str()) {
                names.push(&picked);
            }
            pick(ui, "escalate_to", &mut team.escalate_to, &names, "off");
        });
        form_row(ui, "Team rules", "", |ui| {
            ui.add(theme::area(&mut team.rules, 4).hint_text("e.g. This team works on MyApp. All developer work is tested by QA. Never create PRs."));
        });
    });
}

/// Right-click menu of the agent list: copy or remove the agent under the pointer, paste or add one.
fn agent_menu(ui: &mut egui::Ui, team: &mut Team, on: Option<&str>, copied: &mut Option<Member>, shown: &mut theme::Theme) {
    // None for the lead and below the agents: neither can be copied or removed.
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
            for t in theme::Theme::ALL {
                ui.radio_value(shown, t, t.label());
            }
        });
    }
}

/// Appends `m`, numbering its name ("Developer 2") if another agent already has it.
fn add_member(team: &mut Team, mut m: Member) {
    let taken = |team: &Team, name: &str| team.members.iter().any(|o| o.name.trim() == name.trim()) || name.trim() == team.lead_name();
    if taken(team, &m.name) {
        let base = m.name.clone();
        m.name = (2..).map(|n| format!("{base} {n}")).find(|n| !taken(team, n)).unwrap();
    }
    team.members.push(m);
}

/// The one line teammates get about an agent in place of its full prompt.
fn summary_row(ui: &mut egui::Ui, summary: &mut String, enabled: bool) {
    form_row(ui, "Summary", "", |ui| {
        ui.add_enabled(enabled, theme::field(summary).hint_text("Empty: they only see the role's name").desired_width(f32::INFINITY));
    })
    .on_hover_text("What teammates are told this agent does. The lead and the agent itself get the full prompt.");
}

/// The name of a team or an agent, which the app and what it started go by: it stays as it is while they run (`running`), and
/// never becomes one that is `taken`. True while such a one is typed.
fn name_field(ui: &mut egui::Ui, id: egui::Id, name: &mut String, running: bool, taken: impl Fn(&str) -> bool) -> bool {
    // What is typed, and the name before: that is the name again while what is typed cannot be, like the "Team 1" there is on
    // the way to "Team 10".
    let (mut text, before) = ui.data(|d| d.get_temp::<(String, String)>(id)).unwrap_or_else(|| (name.clone(), name.clone()));
    let field = ui.add_enabled(!running, theme::field(&mut text).id(id).desired_width(240.0)).on_disabled_hover_text("Stop the team to change this name.");
    let taken = taken(text.trim());
    // In the frame that disables it, the field still takes a key.
    if field.changed() && !running {
        name.clone_from(if taken || text.trim().is_empty() { &before } else { &text });
    }
    if field.has_focus() && !running {
        ui.data_mut(|d| d.insert_temp(id, (text, before)));
    } else {
        ui.data_mut(|d| d.remove::<(String, String)>(id));
    }
    taken
}

fn name_taken(ui: &mut egui::Ui) {
    ui.colored_label(ui.visuals().error_fg_color, "This name is taken.");
}

/// The row of a card's name, with `buttons` at its right end. `field` says whether the name is taken.
fn name_row(ui: &mut egui::Ui, field: impl FnOnce(&mut egui::Ui) -> bool, buttons: impl FnOnce(&mut egui::Ui)) {
    form_row(ui, "Name", "", |ui| {
        let mut taken = false;
        theme::split(ui, |ui| taken = field(ui), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            buttons(ui);
        });
        if taken {
            name_taken(ui);
        }
    });
}

/// `running`: the names of the team's agents that run.
fn members_editor(ui: &mut egui::Ui, team: &mut Team, running: &[String]) {
    let mut remove = None;
    let mut swap = None;
    let last = team.members.len().saturating_sub(1);
    let team_roles = team.roles.clone();
    // Team roles named like a built-in one already apply through it.
    let own_roles = || team_roles.iter().map(|r| r.name.trim()).filter(|name| !name.is_empty() && !Role::ALL.iter().any(|b| b.label() == *name));
    // Also those of agents that were removed while they run.
    let names: Vec<String> = team.members.iter().map(|m| m.name.clone()).chain([team.lead_name()]).collect();
    let removed: Vec<&String> = running.iter().filter(|r| !names.contains(r)).collect();
    for (i, m) in team.members.iter_mut().enumerate() {
        let taken = |name: &str| names.iter().enumerate().any(|(j, n)| j != i && n.trim() == name) || removed.iter().any(|r| *r == name);
        let running = running.contains(&m.name);
        theme::card(ui).show(ui, |ui| form(ui, ("agent", i), |ui| {
            name_row(ui, |ui| name_field(ui, egui::Id::new((&team.id, "agent", i)), &mut m.name, running, taken), |ui| {
                if theme::icon_button(ui, theme::icon::DELETE, "Remove this agent").clicked() {
                    remove = Some(i);
                }
                // The agents are listed in this order.
                if ui.add_enabled_ui(i < last, |ui| theme::icon_button(ui, theme::icon::OPEN, "Move down in the list").clicked()).inner {
                    swap = Some(i);
                }
                if ui.add_enabled_ui(i > 0, |ui| theme::icon_button(ui, theme::icon::UP, "Move up in the list").clicked()).inner {
                    swap = Some(i - 1);
                }
            });
            form_row(ui, "Role", "", |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::combo(("role", i), m.role_label().to_string()).show_ui(ui, |ui| {
                        for r in Role::ALL {
                            if ui.selectable_label(m.team_role.is_empty() && m.role == r, r.label()).clicked() {
                                m.role = r;
                                m.team_role.clear();
                            }
                        }
                        for name in own_roles() {
                            if ui.selectable_label(m.team_role == name, name).clicked() {
                                m.role = Role::Custom;
                                m.team_role = name.to_string();
                            }
                        }
                    });
                    let was = m.override_prompt;
                    theme::checkbox(ui, &mut m.override_prompt, "Override role prompt")
                        .on_hover_text("On: this agent uses its own prompt below. Off: it uses its role's prompt from the Roles page, and follows its edits.");
                    if m.override_prompt && !was {
                        m.start_override(&team_roles);
                    }
                });
            });
            model_row(ui, i, (&mut m.model, &mut m.effort), "role's / lead's");
            if m.override_prompt {
                summary_row(ui, &mut m.summary, true);
                form_row(ui, "Prompt", "", |ui| _ = ui.add(theme::area(&mut m.instructions, 2).hint_text("What this agent does and must not do")));
            } else {
                summary_row(ui, &mut m.role_summary(&team_roles).to_string(), false);
                let mut shown = m.prompt(&team_roles).to_string();
                form_row(ui, "Prompt", "", |ui| _ = ui.add_enabled(false, theme::area(&mut shown, 2).hint_text("This role has no prompt")));
            }
        }));
    }
    if let Some(i) = swap {
        team.members.swap(i, i + 1);
    }
    if let Some(i) = remove {
        team.members.remove(i);
    }
    ui.horizontal_wrapped(|ui| {
        for role in Role::ALL {
            if ui.add(add_button(role.label())).clicked() {
                add_member(team, Member::new(&format!("{} {}", role.label(), team.members.len() + 1), role));
            }
        }
        for name in own_roles() {
            if ui.add(add_button(name)).clicked() {
                let mut m = Member::new(&format!("{name} {}", team.members.len() + 1), Role::Custom);
                m.team_role = name.to_string();
                add_member(team, m);
            }
        }
    });
}

/// The button that adds a `what`.
fn add_button(what: &str) -> egui::Button<'_> {
    theme::quiet(theme::icon::ADD, what).frame_when_inactive(true)
}

/// The model and the effort of the agent or role at `i`, where "" is shown as `unset`.
fn model_row(ui: &mut egui::Ui, i: usize, (model, effort): (&mut String, &mut String), unset: &str) {
    form_row(ui, "Model", "", |ui| {
        ui.horizontal_wrapped(|ui| {
            pick(ui, ("model", i), model, &MODELS, unset);
            wrap_before_combo(ui, "Effort", if effort.is_empty() { unset } else { effort });
            ui.label("Effort");
            pick(ui, ("effort", i), effort, &EFFORTS, unset);
        });
    });
}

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
        // For the label to be at the height of the ComboBox.
        ui.set_row_height(ui.spacing().interact_size.y);
    }
}

/// A dropdown over `options`, where "" is shown as `unset`.
fn pick(ui: &mut egui::Ui, id: impl egui::AsIdSalt, value: &mut String, options: &[&str], unset: &str) {
    let shown = if value.is_empty() { unset } else { value.as_str() }.to_string();
    theme::combo(id, shown).show_ui(ui, |ui| {
        for o in options {
            ui.selectable_value(value, o.to_string(), if o.is_empty() { unset } else { o });
        }
    });
}

fn roles_editor(ui: &mut egui::Ui, team: &mut Team) {
    let servers = mcp::available_cached(&team.working_dir());
    let mut remove = None;
    let mut renamed = None;
    for (i, r) in team.roles.iter_mut().enumerate() {
        let before = r.name.trim().to_string();
        theme::card(ui).show(ui, |ui| form(ui, ("role", i), |ui| {
            name_row(ui, |ui| { ui.add(theme::field(&mut r.name).desired_width(240.0)); false }, |ui| {
                if theme::icon_button(ui, theme::icon::DELETE, "Delete this role").clicked() {
                    remove = Some(i);
                }
            });
            if r.name.trim() != before {
                renamed = Some((before.clone(), r.name.trim().to_string()));
            }
            model_row(ui, i, (&mut r.model, &mut r.effort), "lead's");
            summary_row(ui, &mut r.summary, true);
            form_row(ui, "Prompt", "", |ui| {
                ui.add(theme::area(&mut r.prompt, 4).hint_text("The default prompt: what an agent in this role does and must not do"));
            });
            form_row(ui, "MCP servers", "", |ui| mcp_picker(ui, i, r, &servers));
        }));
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
        if ui.add(add_button("Role")).clicked() {
            team.roles.push(team::TeamRole::new(&format!("Role {}", team.roles.len() + 1), ""));
        }
        // Starting points: copies of the built-in roles, skipped once a role of that name exists.
        for builtin in Role::ALL.into_iter().filter(|r| *r != Role::Custom) {
            if !team.roles.iter().any(|r| r.name == builtin.label())
                && ui.add(add_button(builtin.label())).on_hover_text("Copy the built-in role").clicked()
            {
                team.roles.push(team::TeamRole::builtin(builtin));
            }
        }
    });
}

/// "All" or a checklist of the servers the role's agents load. Takes effect when an agent next starts.
fn mcp_picker(ui: &mut egui::Ui, i: usize, role: &mut team::TeamRole, servers: &[mcp::Server]) {
    let mut all = role.mcp_servers.is_none();
    if theme::checkbox(ui, &mut all, "All").on_hover_text("Load every MCP server Claude Code would, as a normal session does").changed() {
        // Unticking starts from the full list, so the user only unticks what the role doesn't need.
        role.mcp_servers = if all { None } else { Some(servers.iter().map(|s| s.name.clone()).collect()) };
    }
    let Some(selected) = role.mcp_servers.as_mut() else { return };
    let n = selected.iter().filter(|n| servers.iter().any(|s| s.name == **n)).count();
    theme::fold(format!("{n} of {} servers selected", servers.len())).id_salt(("role_mcp", i)).show(ui, |ui| {
        ui.label(theme::small(ui, "Applies when an agent next starts. Picking a claude.ai connector starts every server and hides the tools of the unpicked ones; otherwise unpicked servers don't start at all."));
        ui.horizontal_wrapped(|ui| {
            for s in servers {
                let mut on = selected.contains(&s.name);
                if theme::checkbox(ui, &mut on, &s.name).on_hover_text(format!("{} server", s.source)).changed() {
                    if on { selected.push(s.name.clone()) } else { selected.retain(|n| *n != s.name) }
                }
            }
        });
    });
}

fn routines_editor(ui: &mut egui::Ui, team: &mut Team) {
    use team::{Routine, Schedule};
    let mut remove = None;
    for (i, r) in team.routines.iter_mut().enumerate() {
        theme::card(ui).show(ui, |ui| form(ui, ("routine", i), |ui| {
            name_row(ui, |ui| { ui.add(theme::field(&mut r.name).desired_width(240.0)); false }, |ui| {
                if theme::icon_button(ui, theme::icon::DELETE, "Remove this routine").clicked() {
                    remove = Some(i);
                }
            });
            form_row(ui, "Runs", "", |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::checkbox(ui, &mut r.enabled, "Enabled");
                    ui.label(theme::small(ui, if r.last_run == 0 { "never run".to_string() } else { format!("last run {}", history::format_time(r.last_run)) }));
                });
            });
            form_row(ui, "When", "", |ui| {
                ui.horizontal_wrapped(|ui| {
                    let every = matches!(r.schedule, Schedule::Every { .. });
                    theme::combo(("schedule", i), if every { "Every" } else { "Daily at" }).show_ui(ui, |ui| {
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
                            theme::combo(("unit", i), if *hours { "hours" } else { "minutes" }).show_ui(ui, |ui| {
                                ui.selectable_value(hours, false, "minutes");
                                ui.selectable_value(hours, true, "hours");
                            });
                        }
                        Schedule::Daily { hour, minute, days } => {
                            ui.add(egui::DragValue::new(hour).range(0..=23).custom_formatter(|v, _| format!("{v:02}")));
                            ui.label(":");
                            ui.add(egui::DragValue::new(minute).range(0..=59).custom_formatter(|v, _| format!("{v:02}")));
                            for (day, on) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].iter().zip(days.iter_mut()) {
                                theme::checkbox(ui, on, day);
                            }
                        }
                    }
                });
            });
            form_row(ui, "Prompt", "", |ui| {
                ui.add(theme::area(&mut r.prompt, 2).hint_text("What the lead should do each time, e.g. Check the open PRs and report their CI status."));
            });
        }));
    }
    if let Some(i) = remove {
        team.routines.remove(i);
    }
    if ui.add(add_button("Routine")).clicked() {
        team.routines.push(Routine::new(&format!("Routine {}", team.routines.len() + 1)));
    }
}

/// The team's actions, each with buttons to run, edit and delete it, and a button to create one.
fn actions_page(ui: &mut egui::Ui, team: &mut Team, edit: &mut Option<ActionEdit>, run: &mut Option<ActionRun>) {
    let confirm_id = ui.make_persistent_id(("delete_action", &team.id));
    let mut confirm: Option<usize> = ui.data(|d| d.get_temp(confirm_id)).flatten();
    let mut remove = None;
    for (i, action) in team.actions.iter().enumerate() {
        theme::card(ui).show(ui, |ui| {
            let start = |ui: &mut egui::Ui| {
                if theme::icon_button(ui, theme::icon::START, "Run this action").clicked() {
                    *run = Some(ActionRun { team: team.id.clone(), index: i, values: action.fields.iter().map(|f| f.kind.initial_value()).collect() });
                }
                let keys: Vec<&str> = action.fields.iter().map(|f| f.key.as_str()).collect();
                let keys = if keys.is_empty() { String::new() } else { format!("  ({})", keys.join(", ")) };
                ui.add(egui::Label::new(joined(ui, [theme::bold(ui, &action.name), theme::small(ui, keys)])).truncate());
            };
            theme::split(ui, start, |ui| {
                if confirm == Some(i) {
                    if ui.button("No").clicked() {
                        confirm = None;
                    }
                    if ui.button("Yes").clicked() {
                        remove = Some(i);
                        confirm = None;
                    }
                    ui.label("Delete?");
                } else {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if theme::icon_button(ui, theme::icon::DELETE, "Delete this action").clicked() {
                        confirm = Some(i);
                    }
                    if theme::icon_button(ui, theme::icon::DESIGN, "Edit this action").clicked() {
                        *edit = Some(ActionEdit { team: team.id.clone(), index: Some(i), action: action.clone(), error: None });
                    }
                }
            });
            let first = action.prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            ui.add(egui::Label::new(theme::small(ui, first)).truncate());
        });
    }
    if let Some(i) = remove {
        team.actions.remove(i);
    }
    ui.data_mut(|d| d.insert_temp(confirm_id, confirm));
    if team.actions.is_empty() {
        ui.weak("No actions yet.");
    }
    if ui.add(add_button("New action")).clicked() {
        *edit = Some(ActionEdit { team: team.id.clone(), index: None, action: team::Action::default(), error: None });
    }
}

/// Where the user writes a message to every agent of a team.
fn message_all_dialog(ctx: &egui::Context, f: &mut Factory) {
    let Some((team, text)) = &mut f.message_all else { return };
    let running = f.running.iter().any(|((t, _), a)| t == team && a.status() != Status::Exited);
    let (mut send, mut cancel) = (false, false);
    // Not closed by a click outside, so a stray click does not lose the text.
    theme::dialog(ctx, "message_all", 480.0, |ui| {
        ui.add(egui::Label::new(theme::bold(ui, format!("Message all agents of {team}")).size(16.0)).wrap());
        let field = egui::ScrollArea::vertical().id_salt("message_all_text").max_height(240.0).show(ui, |ui| {
            let keys = KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter);
            ui.add(theme::area(text, 4).hint_text("Message the lead and every other agent").return_key(keys))
        });
        let field = field.inner;
        if ui.memory(|m| m.focused().is_none()) {
            field.request_focus();
        }
        let ready = running && !text.trim().is_empty();
        send = ready && field.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
        ui.add(egui::Label::new(theme::small(ui, "One that is busy gets it as from its chat. One that is paused goes on.")).wrap());
        theme::split(ui, |_| {}, |ui| {
            let button = ui.add_enabled(ready, theme::primary(ui, "Send to all"));
            send |= button.on_disabled_hover_text(if running { "Write a message first." } else { "The team is not running." }).clicked();
            cancel = ui.button("Cancel").clicked();
        });
    });
    if send && let Some((team, text)) = f.message_all.take() {
        f.send_to_all(&team, text.trim());
    } else if cancel || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        f.message_all = None;
    }
}

/// The Actions page's dialogs: creating or editing an action, and filling in one's fields to send it to the lead.
fn action_dialogs(ctx: &egui::Context, f: &mut Factory) {
    use team::{ActionField, FieldKind};
    let escape = || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if let Some(form) = &mut f.action_edit {
        let Some(team) = f.store.teams.iter_mut().find(|t| t.id == form.team) else {
            f.action_edit = None;
            return;
        };
        let (mut save, mut cancel) = (false, false);
        // What the prompt and the fields can each take while the title and the buttons stay in the window.
        let most = 0.5 * (ctx.content_rect().height() - 340.0);
        // Not closed by a click outside, so a stray click does not lose the edits.
        theme::dialog(ctx, "action_edit", 520.0, |ui| {
            ui.label(theme::bold(ui, if form.index.is_some() { "Edit action" } else { "New action" }).size(16.0));
            ui.add_space(8.0);
            let a = &mut form.action;
            self::form(ui, "action_form", |ui| {
                form_row(ui, "Name", "", |ui| _ = ui.add(theme::field(&mut a.name).hint_text("e.g. Fix an issue").desired_width(f32::INFINITY)));
                form_row(ui, "Prompt", "", |ui| {
                    egui::ScrollArea::vertical().id_salt("action_prompt").max_height(most.clamp(100.0, 200.0)).min_scrolled_height(most.clamp(100.0, 200.0)).show(ui, |ui| {
                        ui.add(theme::area(&mut a.prompt, 5).hint_text("e.g. Fix issue {{issue}} and open a PR."));
                    });
                });
            });
            ui.add_space(8.0);
            ui.label(theme::bold(ui, "Fields"));
            if a.fields.is_empty() {
                ui.label(theme::small(ui, "None: the prompt is sent as it is."));
            }
            let mut remove = None;
            egui::ScrollArea::vertical().id_salt("action_fields").max_height(most.clamp(100.0, 240.0)).min_scrolled_height(most.clamp(100.0, 240.0)).show(ui, |ui| {
                for (i, field) in a.fields.iter_mut().enumerate() {
                    let start = |ui: &mut egui::Ui| {
                        let key = 0.4 * ui.available_width();
                        ui.add(theme::field(&mut field.label).hint_text("Label").desired_width(ui.available_width() - key - ui.spacing().item_spacing.x));
                        ui.add(theme::field(&mut field.key).hint_text("key").desired_width(key)).on_hover_text("Write {{key}} in the prompt where the value goes.");
                    };
                    theme::split(ui, start, |ui| {
                        if theme::icon_button(ui, theme::icon::CLOSE, "Remove this field").clicked() {
                            remove = Some(i);
                        }
                        theme::combo(("field_kind", i), field.kind.label()).width(132.0).show_ui(ui, |ui| {
                            for kind in FieldKind::ALL {
                                ui.selectable_value(&mut field.kind, kind, kind.label());
                            }
                        });
                    });
                }
            });
            if let Some(i) = remove {
                a.fields.remove(i);
            }
            if ui.add(add_button("Field")).clicked() {
                let n = (1..).find(|n| a.fields.iter().all(|f| f.key.trim() != format!("field{n}"))).unwrap();
                a.fields.push(ActionField { label: format!("Field {n}"), key: format!("field{n}"), kind: FieldKind::Text });
            }
            if let Some(e) = &form.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            theme::split(ui, |_| {}, |ui| {
                save = ui.add(theme::primary(ui, "Save")).clicked();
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
    let response = theme::dialog(ctx, "action_run", 480.0, |ui| {
        ui.label(theme::bold(ui, &action.name).size(16.0));
        ui.add_space(8.0);
        if !action.fields.is_empty() {
            form(ui, "action_values", |ui| {
                for (field, value) in action.fields.iter().zip(run.values.iter_mut()) {
                    let label = if field.label.trim().is_empty() { field.key.as_str() } else { field.label.as_str() };
                    let name = if field.kind == FieldKind::Checkbox { "" } else { label };
                    form_row(ui, name, "", |ui| match field.kind {
                        FieldKind::Checkbox => {
                            let mut on = value == "true";
                            if theme::checkbox(ui, &mut on, label).changed() {
                                *value = on.to_string();
                            }
                        }
                        FieldKind::Text => _ = ui.add(theme::field(value).desired_width(f32::INFINITY)),
                        FieldKind::Multiline => _ = ui.add(theme::area(value, 3)),
                    });
                }
            });
        }
        theme::fold("Message to the lead").default_open(action.fields.is_empty()).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("action_preview").max_height(160.0).min_scrolled_height(160.0).show(ui, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(action.render(&run.values)).weak()).wrap());
            });
        });
        ui.add_space(8.0);
        let start = |ui: &mut egui::Ui| {
            if !lead_running {
                ui.add(egui::Label::new(theme::small(ui, "Start the team to run actions.")).wrap());
            }
        };
        theme::split(ui, start, |ui| {
            execute = ui.add_enabled(lead_running, theme::primary(ui, "Execute")).clicked();
            cancel = ui.button("Cancel").clicked();
        });
    });
    if execute && let Some(agent) = f.running.get_mut(&lead) {
        agent.send(&action.render(&run.values), &[]);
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
    let mut status = None;
    let mut done = |r: Result<(), String>, ok: String| status = Some(r.map_or_else(|e| format!("Secret not saved: {e}"), |()| ok));
    let mut delete = None;
    let enter = |ui: &egui::Ui, field: Option<egui::Response>| field.is_some_and(|f| f.lost_focus()) && ui.input(|i| i.key_pressed(Key::Enter));
    for name in &team.secrets {
        theme::card(ui).show(ui, |ui| match &mut form.editing {
            Some((editing, value)) if editing == name => {
                ui.add(egui::Label::new(egui::RichText::new(name).monospace()).truncate());
                let (mut save, mut cancel, mut field) = (false, false, None);
                let ready = !value.is_empty();
                theme::split(ui, |ui| field = Some(ui.add(theme::field(value).password(true).hint_text("New value").desired_width(240.0))), |ui| {
                    cancel = ui.button("Cancel").clicked();
                    save = ui.add_enabled(ready, theme::primary(ui, "Save")).clicked();
                });
                if save || ready && enter(ui, field) {
                    done(store.set(&team.id, name, value), format!("Secret {name} updated"));
                    form.editing = None;
                } else if cancel {
                    form.editing = None;
                }
            }
            _ => {
                let start = |ui: &mut egui::Ui| {
                    let text = [egui::RichText::new(name).monospace(), theme::small(ui, "   ••••••••")];
                    ui.add(egui::Label::new(joined(ui, text)).truncate());
                };
                theme::split(ui, start, |ui| {
                    if theme::icon_button(ui, theme::icon::DELETE, "Delete this secret").clicked() {
                        delete = Some(name.clone());
                    }
                    if ui.button("Change value").clicked() {
                        form.editing = Some((name.clone(), String::new()));
                    }
                });
            }
        });
    }
    if let Some(name) = delete {
        let r = secrets::remove(store, team, &name);
        done(r, format!("Secret {name} deleted"));
    }
    ui.add_space(8.0);
    ui.label(theme::bold(ui, "New secret"));
    self::form(ui, "new_secret", |ui| {
        form_row(ui, "Name", "", |ui| _ = ui.add(theme::field(&mut form.name).hint_text("e.g. GITHUB_TOKEN").desired_width(240.0)));
        let mut field = None;
        form_row(ui, "Value", "", |ui| field = Some(ui.add(theme::field(&mut form.value).password(true).desired_width(240.0))));
        let name = form.name.trim().to_string();
        let taken = team.secrets.contains(&name);
        let ready = secrets::valid_name(&name) && !taken && !form.value.is_empty();
        let hint = if taken {
            "A secret with this name exists: use its Change value."
        } else if !name.is_empty() && !secrets::valid_name(&name) {
            "Names use letters, digits, _ - and . only."
        } else {
            ""
        };
        form_row(ui, "", hint, |ui| {
            if ui.add_enabled(ready, theme::primary(ui, "Add secret")).clicked() || ready && enter(ui, field) {
                let r = secrets::put(store, team, &name, &form.value);
                if r.is_ok() {
                    *form = SecretForm::default();
                }
                done(r, format!("Secret {name} saved to the OS keychain"));
            }
        });
    });
    status
}

fn prompt_preview(ui: &mut egui::Ui, team: &Team) {
    let mut text = prompt::render(team);
    if ui.button("Copy").on_hover_text("Copy the prompt to the clipboard").clicked() {
        ui.ctx().copy_text(text.clone());
    }
    // As wide as the page, so that long lines wrap.
    ui.add(theme::area(&mut text, 4).code_editor().interactive(false).desired_width(ui.available_width()));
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
    chat_with: &'a str,
    draft: &'a mut String,
    attachments: &'a mut Vec<std::path::PathBuf>,
}

/// Tallest the chat input grows before it scrolls inside.
const CHAT_INPUT_MAX_HEIGHT: f32 = 160.0;

/// The top of a chat: whose it is, then `about` it, and at the right end `buttons`, last one first, which are told whether there is
/// room for their texts.
pub fn chat_header(ui: &mut egui::Ui, name: &str, about: impl FnOnce(&mut egui::Ui), buttons: impl FnOnce(&mut egui::Ui, bool)) {
    let margin = egui::Margin { left: 24, right: 12, top: 12, bottom: 12 };
    egui::Panel::top("chat_header").frame(egui::Frame::new().inner_margin(margin)).show(ui, |ui| {
        let size = egui::vec2(ui.available_width(), 32.0);
        ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let name = egui::WidgetText::from(theme::bold(ui, name).size(16.0)).into_galley(ui, Some(egui::TextWrapMode::Truncate), size.x / 2.0, egui::TextStyle::Body);
            // Both buttons with their texts take 230 points, and what it is about needs some too.
            buttons(ui, size.x - name.size().x > 320.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.label(name);
                ui.add_space(4.0);
                about(ui);
            });
        });
    });
}

/// What a chat without anything to show says in the middle.
pub fn chat_notice(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new().inner_margin(24).show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() / 2.0 - 16.0);
            ui.weak(text);
        });
    });
}

/// The box in which a message is typed, disabled when there is a reason, `off`. `above` is drawn over the text field, and `tools`
/// under it, which are told whether there is room for their texts. Returns the field, the box, and whether to send the draft.
pub fn chat_input(
    ui: &mut egui::Ui,
    id: egui::Id,
    name: &str,
    off: Option<&str>,
    draft: &mut String,
    above: impl FnOnce(&mut egui::Ui, &mut String),
    tools: impl FnOnce(&mut egui::Ui, &mut String, bool),
) -> (egui::Response, egui::Rect, bool) {
    let outside = egui::Frame::new().inner_margin(egui::Margin { left: 16, right: 16, top: 0, bottom: 16 });
    let field = |ui: &mut egui::Ui| {
        above(ui, draft);
        let edit = egui::TextEdit::multiline(draft)
            .id(id)
            .hint_text(format!("Message {name}"))
            .frame(egui::Frame::new().inner_margin(egui::Margin { left: 4, right: 4, top: 8, bottom: 4 }))
            .desired_rows(2)
            .desired_width(f32::INFINITY)
            .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter));
        // The scroll area keeps the caret in view once the text is taller than the limit.
        let scroll = egui::ScrollArea::vertical().id_salt("chat_input_scroll").max_height(CHAT_INPUT_MAX_HEIGHT).auto_shrink([false, true]);
        let response = scroll.show(ui, |ui| ui.add(edit)).inner;
        let mut send = response.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
        ui.add_space(5.0);
        let size = egui::vec2(ui.available_width(), 36.0);
        ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let button = theme::primary(ui, "Send").min_size(egui::vec2(72.0, 36.0));
            send |= ui.add(button).on_hover_text("Enter sends the message, Shift+Enter starts a new line").clicked();
            if size.x > 440.0 {
                ui.label(theme::small(ui, "Shift+Enter for a new line"));
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| tools(ui, draft, size.x > 280.0));
        });
        (response, send)
    };
    // Declared before the log so the log takes what is left; the input grows with its text up to a limit, then scrolls.
    egui::Panel::bottom(id.with("panel")).show_separator_line(false).frame(outside).show(ui, |ui| {
        let look = egui::Frame::new().fill(ui.visuals().extreme_bg_color).stroke(ui.visuals().widgets.inactive.bg_stroke);
        let drawn = ui.add_enabled_ui(off.is_none(), |ui| look.corner_radius(12.0).inner_margin(12).show(ui, field));
        drawn.response.on_disabled_hover_text(off.unwrap_or_default());
        let (response, send) = drawn.inner.inner;
        (response, drawn.inner.response.rect, send)
    })
    .inner
}

fn chat_view(ui: &mut egui::Ui, team: &mut Team, chat: Chat, hv: &mut HistoryView, past: &[PastSession]) {
    let Chat { views, running, tags, handoffs, planner, ledger, board, workspaces, chat_with, draft, attachments } = chat;
    let team_running = running.keys().any(|(t, _)| *t == team.name);
    let key = (team.name.clone(), chat_with.to_string());
    let title = if chat_with == team.lead_name() { "Team lead" } else { chat_with };
    let agent = running.get(&key);
    let mut restart = None;
    let about = |ui: &mut egui::Ui| {
        if let Some(agent) = agent {
            session_line(ui, team, chat_with, agent, ledger.book(team));
        }
    };
    chat_header(ui, title, about, |ui, wide| {
        if let Some(agent) = agent {
            restart = new_session_button(ui, team, chat_with, agent, planner.raised(&key), wide);
        }
        let picked = |b: egui::Button<'static>| b.selected(hv.open).frame_when_inactive(hv.open);
        if theme::tool(ui, theme::icon::HISTORY, "History", "This agent's past conversations", wide, picked).clicked() {
            hv.open = !hv.open;
            hv.for_key = None;
        }
    });
    if restart.is_some() {
        hv.open = false;
    }
    if hv.open {
        if let Some((summary, entries)) = history_view(ui, team, chat_with, past, hv, agent.and_then(|a| a.session_id()), agent.and_then(unrest)) {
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
        chat_notice(ui, if team_running { "This agent is not running. Stop and start the team to add it." } else { "Start the team to talk to its agents." });
        return;
    };

    attachments.append(&mut PICKED_FILES.lock().unwrap());
    let edit_id = egui::Id::new("chat_input");
    let commands = agent.commands();
    let mut picked = None;
    let above = |ui: &mut egui::Ui, draft: &mut String| {
        attachment_chips(ui, attachments);
        paste_attachments(ui, edit_id, attachments, &std::env::temp_dir());
        picked = skill_popup_keys(ui, edit_id, draft, &commands);
    };
    let tools = |ui: &mut egui::Ui, draft: &mut String, wide| {
        if theme::tool(ui, theme::icon::ATTACH, "Attach", "Attach files. Ctrl+V also attaches.", wide, |b| b).clicked() {
            pick_attachments(ui.ctx().clone());
        }
        if theme::tool(ui, "/", "Skills", "The agent's skills and commands. Typing / also lists them.", wide, |b| b).clicked() {
            list_skills(ui, edit_id, draft, &commands);
        }
    };
    let (response, area, send) = chat_input(ui, edit_id, title, None, draft, above, tools);
    input_menu(&response, draft);
    skill_popup(ui, &response, area, draft, picked);
    if send && !(draft.trim().is_empty() && attachments.is_empty()) {
        agent.send(draft.trim(), attachments);
        draft.clear();
        attachments.clear();
        response.request_focus();
    }

    let paused = agent.paused();
    let (working, exited, at_rest) = (agent.status() == Status::Working && !paused, agent.status() == Status::Exited, agent.busy().is_none());
    let again = exited.then(|| start_again(team, &key.1, agent, planner.raised(&key)));
    let tag = tags.get(&team.name).map_or("", |t| t.as_str());
    let view = views.entry(key.clone()).or_insert_with(chat_log::View::live);
    agent.log(|log| view.follow(log));
    if view.log().len() == 0 && !working && !exited && planner.offers(&key).is_empty() {
        chat_notice(ui, "No messages in this session. Send one to get started.");
    } else {
        let who = chat_log::Who { name: title, tag, lead: &team.lead_name(), live: true, working };
        let entry = |ui: &mut egui::Ui, entry: &Entry, sends: &Sends| {
            chat_entry(ui, entry, tag, sends);
            if let Entry::Send(attempt) = entry {
                handoffs.retry_button(ui, agent, title, attempt, sends);
            }
        };
        view.show(ui, &who, entry, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            if working {
                ui.weak(format!("{title} is working…"));
            }
            if paused {
                ui.weak(format!("{title} is paused. Send it a message to go on."));
            }
            if let Some(again) = again {
                ui.colored_label(ui.visuals().error_fg_color, format!("{title} is stopped."));
                ui.horizontal_wrapped(|ui| {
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
    }
    if let Some(r) = restart {
        sessions::restart_by_hand(team, r, None, running, tags, planner, ledger, board, workspaces);
    }
}

/// The files that go with the draft; a click on one takes it off again.
fn attachment_chips(ui: &mut egui::Ui, attachments: &mut Vec<std::path::PathBuf>) {
    if attachments.is_empty() {
        return;
    }
    let mut removed = None;
    let spacing = ui.spacing().clone();
    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
    ui.spacing_mut().interact_size.y = 24.0;
    ui.spacing_mut().item_spacing.y = 6.0;
    // Three rows, so that many files leave room for the chat.
    egui::ScrollArea::vertical().id_salt("attachments").max_height(84.0).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (i, path) in attachments.iter().enumerate() {
                let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                let chip = egui::Button::new((theme::small(ui, name).color(ui.visuals().text_color()), theme::small(ui, theme::icon::CLOSE)));
                let chip = ui.add(chip.fill(ui.visuals().faint_bg_color).truncate());
                if chip.on_hover_text(format!("{}\nClick to remove this attachment", path.display())).clicked() {
                    removed = Some(i);
                }
            }
        });
    });
    *ui.spacing_mut() = spacing;
    if let Some(i) = removed {
        attach::remove(attachments, i, &std::env::temp_dir());
    }
}

/// Why the user is not to restart the agent now. Nothing is lost by restarting one that is stopped.
fn unrest(agent: &Agent) -> Option<String> {
    let busy = agent.busy().filter(|_| agent.status() != Status::Exited)?;
    Some(format!("Once the agent is at rest. {busy}"))
}

/// What the agent's session used, and when it goes on to another one.
fn session_line(ui: &mut egui::Ui, team: &Team, name: &str, agent: &Agent, book: Option<&ledger::Book>) {
    ui.spacing_mut().item_spacing.x = 4.0;
    let policy = (name != team.lead_name()).then(|| (format!("· {}", team.sessions.label()), format!("Sessions: {}. {}", team.sessions.label(), team.sessions.explained())));
    let raised = agent.raised.then(|| (format!("· on {}", team.escalate_to), "The team's stronger model, for a task that failed QA twice in a row.".into()));
    let (rest, hover): (Vec<String>, Vec<String>) = policy.into_iter().chain(raised).unzip();
    let text = egui::WidgetText::from(theme::small(ui, rest.join(" "))).into_galley(ui, None, ui.available_width(), egui::TextStyle::Body);
    // What is used gives way first.
    let left = ui.available_width() - text.size().x - 4.0;
    if left > 24.0 {
        ui.allocate_ui(egui::vec2(left, 32.0), |ui| usage_view::session(ui, book, agent.session_id().as_deref()));
    }
    if !rest.is_empty() {
        ui.label(text).on_hover_text(hover.join("\n\n"));
    }
}

/// The button that puts the agent on a new session now. Returns the restart when it is clicked.
fn new_session_button(ui: &mut egui::Ui, team: &Team, name: &str, agent: &Agent, raised: bool, wide: bool) -> Option<sessions::Restart> {
    let busy = unrest(agent);
    let hover = "Restart this agent without what it remembers. The chat stays here, and the old session in History.";
    let lead = if name == team.lead_name() { "\n\nThe lead keeps its own session: the team's session policy is for its other agents." } else { "" };
    let outline = ui.visuals().widgets.inactive.bg_stroke;
    let button = ui.add_enabled_ui(busy.is_none(), |ui| {
        theme::tool(ui, theme::icon::ADD, "New session", &format!("{hover}{lead}"), wide, |b| b.frame_when_inactive(true).stroke(outline))
    });
    let button = button.inner.on_disabled_hover_text(busy.unwrap_or_default() + lead);
    button.clicked().then(|| new_session(team, name, agent, raised))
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
    p.matches = matching(draft, commands);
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

/// The commands that fit the "/word" at the end of the draft, those that start with it first.
fn matching(draft: &str, commands: &[(String, String)]) -> Vec<(String, String)> {
    let Some((_, q)) = slash_query(draft) else { return Vec::new() };
    let mut m: Vec<_> = commands.iter().filter(|(name, _)| name.to_lowercase().contains(&q)).cloned().collect();
    m.sort_by_key(|(name, _)| !name.to_lowercase().starts_with(&q));
    m
}

/// Does what typing "/" in the chat input does.
fn list_skills(ui: &egui::Ui, edit_id: egui::Id, draft: &mut String, commands: &[(String, String)]) {
    // A path at the end of the draft is no command.
    if slash_query(draft).is_none_or(|(_, q)| !q.is_empty() && matching(draft, commands).is_empty()) {
        let space = if draft.is_empty() || draft.ends_with(char::is_whitespace) { "" } else { " " };
        draft.push_str(&format!("{space}/"));
    }
    // Closed with Esc, it opens again.
    ui.data_mut(|d| d.remove::<SkillPopup>(edit_id.with("skills")));
    type_on(ui.ctx(), edit_id, draft);
}

/// Puts the cursor of the chat input at the end of the draft, to keep typing there.
fn type_on(ctx: &egui::Context, edit_id: egui::Id, draft: &str) {
    let mut state = egui::TextEdit::load_state(ctx, edit_id).unwrap_or_default();
    let end = egui::text::CCursor::new(draft.chars().count());
    state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
    state.store(ctx, edit_id);
    ctx.memory_mut(|m| m.request_focus(edit_id));
}

/// Draws the skill list above the box of the chat input, `area`, and inserts the picked command ("/name ") in place of the query.
fn skill_popup(ui: &mut egui::Ui, input: &egui::Response, area: egui::Rect, draft: &mut String, mut picked: Option<String>) {
    let popup_id = input.id.with("skills");
    let p: SkillPopup = ui.data(|d| d.get_temp(popup_id)).unwrap_or_default();
    if p.open && picked.is_none() {
        egui::Area::new(popup_id)
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::LEFT_BOTTOM)
            .fixed_pos(area.left_top() - egui::vec2(0.0, 4.0))
            .show(ui.ctx(), |ui| {
                let popup = egui::Frame::popup(ui.style());
                popup.show(ui, |ui| {
                    ui.set_width(area.width() - popup.total_margin().sum().x);
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for (i, (name, description)) in p.matches.iter().enumerate() {
                            let text = format!("/{name}  {description}");
                            let item = ui.add(egui::Button::selectable(i == p.selected, text.lines().next().unwrap_or_default()).truncate()).on_hover_text(&text);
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
    type_on(ui.ctx(), input.id, draft);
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
        let mcp_args = team.role_of(m).and_then(|r| r.mcp_servers.as_ref()).map_or_else(mcp::Args::default, |sel| mcp::launch_args(&mcp::available(&dir), sel));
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
    // The window is drawn ten times a second anyway, so the reader threads need no wake-up call.
    Some(Agent::start(launch, || {}).inspect_err(|e| eprintln!("could not start {name}: {e}")))
}

/// The lead's extra MCP servers: the remote queue tools when the team's remote link is on (plus the worker-team
/// tools on a master).
fn lead_mcp_args(team: &Team) -> mcp::Args {
    let Some(url) = team.remote.queue_url() else { return mcp::Args::default() };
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
        egui::Panel::top("past_header").frame(egui::Frame::new().inner_margin(12)).show(ui, |ui| {
            ui.horizontal(|ui| {
                back = ui.add(theme::quiet(theme::icon::LEFT, "Back")).clicked();
                let button = ui
                    .add_enabled(!live && busy.is_none(), egui::Button::new("Reopen"))
                    .on_hover_text("Restart this agent on this conversation, so it continues where it left off")
                    .on_disabled_hover_text(busy.filter(|_| !live).unwrap_or_else(|| "This conversation is the one running now".into()));
                if button.clicked() {
                    reopen = Some((summary.clone(), view.log().fork()));
                }
                ui.add(egui::Label::new(theme::small(ui, history::format_time(summary.started_at))).truncate());
            });
        });
        if view.log().len() == 0 {
            chat_notice(ui, "Nothing to show: the transcript is empty or unreadable.");
        } else {
            let lead = team.lead_name();
            let who = chat_log::Who { name: if agent == lead { "Team lead" } else { agent }, lead: &lead, live, ..Default::default() };
            view.show(ui, &who, |ui, entry, sends| chat_entry(ui, entry, "", sends), |_| {});
        }
        if back {
            hv.viewing = None;
        }
        return reopen;
    }

    let mut open = None;
    egui::Frame::new().inner_margin(12).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            let count = if hv.list.len() == 1 { "1 past conversation".into() } else { format!("{} past conversations", hv.list.len()) };
            ui.label(theme::small(ui, count));
            if theme::icon_button(ui, theme::icon::REFRESH, "Refresh").clicked() {
                hv.for_key = None;
            }
        });
        if hv.list.is_empty() {
            return chat_notice(ui, "No past conversations yet.");
        }
        egui::ScrollArea::vertical().id_salt("past_list").auto_shrink(false).show(ui, |ui| {
            for s in &hv.list {
                let mark = if live_id.as_deref() == Some(s.id.as_str()) { "● " } else { "" };
                let preview = if s.preview.is_empty() { "(no messages)" } else { s.preview.as_str() };
                let date = theme::small(ui, format!("{mark}{}", history::format_time(s.started_at)));
                let row = egui::Button::selectable(false, (date, preview.atom_shrink(true), egui::Atom::grow())).gap(12.0).stroke(egui::Stroke::NONE).truncate();
                let row = ui.add_enabled(s.path.is_some(), row.min_size(egui::vec2(ui.available_width(), 0.0)));
                if row.on_hover_text(preview).on_disabled_hover_text("Claude no longer has this transcript").clicked() {
                    open = Some(s.clone());
                }
            }
        });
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

/// Removes a launch tag, if there is one, from a session name, or from text that mentions session names.
fn untag(text: &str, tag: &str) -> String {
    if tag.is_empty() { text.into() } else { text.replace(&format!("-{tag}"), "") }
}

/// Draws one entry of a chat, without the name of the agent it is of.
fn chat_entry(ui: &mut egui::Ui, entry: &Entry, tag: &str, sends: &Sends) {
    // Agents write each other's tagged session names; the user only knows the plain ones.
    let clean = |t: &str| untag(t, tag);
    match entry {
        Entry::User(text) => {
            let text = clean(text);
            // What the app itself tells an agent is on record as the user's.
            // Also under its earlier name, in older conversations.
            let (app, text) = match text.strip_prefix("[Crewdinator] ").or_else(|| text.strip_prefix("[Crewloom] ")) {
                Some(text) => (true, text),
                None => (text.starts_with("[Remote task "), text.as_str()),
            };
            let bubble = egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(12.0).inner_margin(egui::Margin::symmetric(16, 12));
            let width = bubble_width(ui, text, (ui.available_width() - 32.0).min(560.0)).max(if app { 64.0 } else { 0.0 });
            let mut rect = ui.available_rect_before_wrap();
            rect.min.x = rect.max.x - width - 32.0;
            ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
                bubble.show(ui, |ui| {
                    ui.set_width(width);
                    if app {
                        ui.label(theme::small(ui, "Crewdinator"));
                    }
                    message(ui, text.into());
                });
            });
        }
        Entry::Incoming { from, text } => {
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                theme::caption(ui, &format!("From {}", sends.title(&clean(from))));
                ui.add_space(4.0);
                message(ui, clean(text));
            });
        }
        Entry::Assistant(text) => message(ui, clean(text)),
        Entry::Tool(call) if chat_log::is_call(call) => {
            egui::Frame::new().inner_margin(egui::Margin { left: 24, ..Default::default() }).show(ui, |ui| {
                chat_line(ui, clean(call), egui::FontId::monospace(12.0), ui.visuals().weak_text_color());
            });
        }
        Entry::Tool(note) => chat_line(ui, clean(note), egui::FontId::proportional(12.0), ui.visuals().weak_text_color()),
        Entry::Send(attempt) => handoff::show(ui, attempt, sends, &clean),
        Entry::Outcome(o) if sends.draws(o) => {}
        Entry::Outcome(o) => chat_line(ui, clean(&o.summary()), egui::FontId::proportional(12.0), o.state.color(ui)),
        Entry::Error(text) => {
            let red = ui.visuals().error_fg_color;
            ui.label(theme::bold(ui, "Error").size(12.0).color(red));
            ui.add_space(4.0);
            message(ui, clean(text));
        }
    }
}

/// How wide the user's message is, up to `most`.
fn bubble_width(ui: &egui::Ui, text: &str, most: f32) -> f32 {
    // shortcut: measured as it was typed, so what is drawn wider (code, tables) takes all there is; measure the drawn text if short ones need it
    if text.contains("```") || text.contains('|') {
        return most;
    }
    let width = |style: egui::TextStyle| ui.painter().layout(text.into(), style.resolve(ui.style()), Color32::PLACEHOLDER, most).size().x;
    // `code` is in a wider font, and lists are indented.
    let width = width(egui::TextStyle::Body).max(if text.contains('`') { width(egui::TextStyle::Monospace) } else { 0.0 });
    let list = text.trim_start().starts_with(|c: char| "-*+>".contains(c) || c.is_ascii_digit());
    let more = if list || text.contains(['\n', '`', '#']) { 24.0 } else { 1.0 };
    (width.ceil() + more).min(most)
}

/// The text of a message, in the theme's strongest colour.
fn message(ui: &mut egui::Ui, text: String) {
    ui.scope(|ui| {
        ui.visuals_mut().widgets.noninteractive.fg_stroke.color = ui.visuals().strong_text_color();
        ui.spacing_mut().extra_text_line_spacing = 3.0;
        copy_menu(markdown::show(ui, &text), text);
    });
}

/// A line of the chat that is not a message.
fn chat_line(ui: &mut egui::Ui, text: String, font: egui::FontId, color: Color32) {
    ui.scope(|ui| {
        ui.style_mut().text_styles.insert(egui::TextStyle::Body, font);
        copy_menu(links::label(ui, &text, Some(color)), text);
    });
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
    use super::{owned_by, question_answers, seat_of, slash_query};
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
        let sources = [include_str!("main.rs"), include_str!("runner.rs"), include_str!("history.rs"), include_str!("markdown.rs"), include_str!("sessions.rs"), include_str!("tasks.rs"), include_str!("handoff.rs"), include_str!("models.rs"), include_str!("presets.rs"), include_str!("usage_view.rs"), include_str!("remote_view.rs"), include_str!("chat_log.rs"), include_str!("team.rs"), include_str!("worktree.rs"), include_str!("agents.rs"), include_str!("theme.rs")];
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
        assert!(['✔', '●', '·', '…'].iter().all(|c| symbols.contains(c)), "{symbols:?}");
        use skrifa::MetadataProvider;
        let defs = crate::theme::font_definitions();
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
            let output = egui::Context::default().run_ui(egui::RawInput::default(), |ui| _ = super::team_list(ui, list, &[], &|_| super::Trace::default(), &mut |_, _| {}));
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
        let texts = crate::worktree::tests::draw(&egui::Context::default(), 400.0, None, |ui| _ = super::team_list(ui, Some(&list), &[("Dev".into(), crate::theme::NodeState::Working)], &|_| super::Trace::default(), &mut |_, _| {}));
        assert!(texts.iter().any(|(_, t)| t == "Dev is on it"), "{texts:?}");
    }

    #[test]
    fn the_tasks_are_in_groups_fit_the_narrow_panel_and_are_only_drawn_in_view() {
        use crate::tasks::Task;
        let task = |id: u32, subject: &str, status: &str, after: &[&str]| -> Task {
            serde_json::from_value(serde_json::json!({ "id": id.to_string(), "subject": subject, "status": status, "owner": "Documentation writer", "blockedBy": after })).unwrap()
        };
        let mut list: Vec<Task> = (1..=500).map(|id| task(id, "Add neg(a) to src/calculator/operations/unary_operations.py", "completed", &[])).collect();
        list.push(task(501, "Test it", "pending", &["502"]));
        list.push(task(502, "Fix login", "in_progress", &[]));
        let ctx = egui::Context::default();
        crate::theme::set_up(&ctx);
        let trace = |_: &Task| super::Trace { cost: "$12.34".into(), said: "12 messages · 1 not sent".into(), who: "Dev".into() };
        // The tasks panel at its narrowest, less its margins.
        let texts = crate::worktree::tests::draw(&ctx, 192.0, None, |ui| _ = super::task_list(ui, &list, &[], &trace, &mut |_, _| {}));
        let at = |text: &str| texts.iter().position(|(_, t)| t == text).unwrap_or_else(|| panic!("no {text:?} in {texts:?}"));
        let order = ["In progress", "#502 Fix login", "Waiting", "#501 Test it", "Documentation writer · waits on #502", "Done"].map(at);
        assert!(order.is_sorted(), "{order:?}");
        assert!(texts.len() < 100, "{} texts are drawn", texts.len());
        for (i, (rect, text)) in texts.iter().enumerate() {
            assert!(rect.right() <= 192.5, "{text:?} is at {rect}");
            let over = texts[..i].iter().find(|(other, _)| other.shrink(1.0).intersects(rect.shrink(1.0)));
            assert!(over.is_none(), "{text:?} is over {over:?}");
        }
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
            if let Some(text) = said {
                agent.send(text, &[]);
            }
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

        let dev = f.running.get_mut(&("A".to_string(), "Dev".to_string())).unwrap();
        dev.send("[Crewdinator] Go on with task #1.", &[]);
        dev.send("Hello", &[]);
        dev.send("[Remote task q-3 from main] Fix login", &[]);
        let texts = chat(&mut f, None);
        assert_eq!(texts.iter().filter(|t| *t == "Crewdinator").count(), 2, "not on what the user said: {texts:?}");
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
        crate::worktree::tests::draw(&egui::Context::default(), 900.0, Some("Start team"), |ui| super::team_header(ui, &mut f));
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
                    super::chat_entry(ui, entry, "", sends);
                };
                self.view.show(ui, &crate::chat_log::tests::DEV, entry, |_| {});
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
        let mut daily = crate::team::Routine::new("Morning check");
        daily.schedule = crate::team::Schedule::Daily { hour: 9, minute: 5, days: [true; 7] };
        team.routines = vec![daily, crate::team::Routine::new("Every hour")];
        let field = |key: &str| crate::team::ActionField { label: key.into(), key: key.into(), kind: crate::team::FieldKind::Text };
        team.actions = vec![crate::team::Action { name: "Fix an issue and open a PR".into(), prompt: summary.into(), fields: ["issue", "platforms", "notes"].map(field).into() }];
        team.secrets = vec!["A_MUCH_LONGER_SECRET_NAME_FOR_THE_STAGING_DATABASE".into()];
        team.remote.mode = crate::remote::Mode::Worker;
        let lists = crate::tasks::tests::Lists::new("app-narrow");
        let mut f = app(&lists);
        f.store.teams[0] = team;
        use super::View::*;
        // The page at a usual and at its minimum width, less its margins.
        for width in [470.0, 324.0] {
            for (tab, view, at_least) in [("Design", Design, 30), ("Roles", Roles, 10), ("Actions", Actions, 3), ("Routines", Routines, 15), ("Secrets", Secrets, 5), ("Remote link", Remote, 8), ("Usage", Usage, 0)] {
                f.view = view;
                let ctx = egui::Context::default();
                crate::theme::set_up(&ctx);
                let mut texts = vec![];
                for _ in 0..3 {
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 4000.0));
                    let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 4000.0));
                        super::settings_page(&mut ui.new_child(egui::UiBuilder::new().max_rect(rect)), &mut f);
                    });
                    // Less what a field cuts of a long text. Glyphs are rounded out to whole pixels.
                    let shown = |s: &egui::epaint::ClippedShape| if let egui::Shape::Text(t) = &s.shape { Some((t.galley.text().to_string(), t.visual_bounding_rect().intersect(s.clip_rect))) } else { None };
                    texts = output.shapes.iter().filter_map(shown).collect::<Vec<_>>();
                    output.drop_without_applying_deltas();
                }
                assert!(texts.len() > 1, "{tab}: {texts:?}");
                for (text, rect) in texts.iter().filter(|(t, _)| !t.is_empty()) {
                    assert!(rect.right() <= width + 1.5, "{tab} at {width}: {text:?} ends at {}", rect.right());
                }
                let controls: Vec<egui::Rect> = ctx.viewport(|v| {
                    let widgets = v.prev_pass.widgets.layers().flat_map(|(_, w)| w).filter(|w| w.sense.senses_click());
                    widgets.map(|w| w.rect).collect()
                });
                assert!(controls.len() >= at_least, "{tab}: {} controls", controls.len());
                let widest = controls.iter().map(|r| r.right()).fold(0.0, f32::max);
                assert!(widest <= width + 0.5, "{tab} at {width}: a control ends at {widest}");
            }
        }
    }

    /// With the app's look.
    pub(crate) fn context() -> egui::Context {
        let ctx = egui::Context::default();
        crate::theme::set_up(&ctx);
        crate::theme::Theme::Dark.apply(&ctx);
        ctx
    }

    /// Draws the chat of app `f`, `width` wide, clicks `click` if given, and returns every text and where it is.
    fn chat_in(ctx: &egui::Context, f: &mut super::Factory, hv: &mut super::HistoryView, width: f32, click: Option<&str>) -> Vec<(egui::Rect, String)> {
        crate::worktree::tests::draw(ctx, width, click, |ui| {
            let chat = super::Chat {
                views: &mut f.chats,
                running: &mut f.running,
                tags: &mut f.tags,
                handoffs: &mut f.handoffs,
                planner: &mut f.planner,
                ledger: &mut f.ledger,
                board: &f.board,
                workspaces: &mut f.workspaces,
                chat_with: &f.chat_with,
                draft: &mut f.draft,
                attachments: &mut f.attachments,
            };
            super::chat_view(ui, &mut f.store.teams[0], chat, hv, &[]);
        })
    }

    /// The texts of the chat of app `f` after a click on `click`, if given.
    fn chat(f: &mut super::Factory, click: Option<&str>) -> Vec<String> {
        chat_in(&context(), f, &mut Default::default(), 700.0, click).into_iter().map(|(_, t)| t).collect()
    }

    #[test]
    fn a_team_gets_worktrees_soon_after_a_repository_is_picked() {
        let lists = crate::tasks::tests::Lists::new("app-worktrees");
        let mut f = app(&lists);
        let dir = lists.dir(&f.store.teams[0]).join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f"), "").unwrap();
        for args in [&["init"][..], &["add", "f"], &["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-m", "f"]] {
            assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success());
        }
        f.refresh_teams();
        assert!(!f.store.teams[0].worktrees);
        f.store.teams[0].directory = dir.display().to_string();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !f.store.teams[0].worktrees && std::time::Instant::now() < end {
            f.refresh_teams();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(f.store.teams[0].worktrees && !f.store.teams[1].worktrees);
    }

    /// Panics when one of `texts` is outside `width` or over another.
    pub(crate) fn assert_fit(texts: &[(egui::Rect, String)], width: f32) {
        let texts: Vec<_> = texts.iter().filter(|(_, t)| !t.trim().is_empty()).collect();
        for (i, (rect, text)) in texts.iter().enumerate() {
            assert!(rect.left() >= 0.0 && rect.right() <= width, "{text:?} is cut at {width}: {rect}");
            for (other, over) in &texts[i + 1..] {
                let both = rect.intersect(*other);
                assert!(both.width() < 1.0 || both.height() < 1.0, "{text:?} and {over:?} overlap at {width}");
            }
        }
    }

    #[test]
    fn the_chat_fits_at_any_width() {
        let lists = crate::tasks::tests::Lists::new("app-narrow");
        let (ctx, mut f) = (context(), app(&lists));
        let name = "A developer with a long name";
        let team = &mut f.store.teams[0];
        team.members.push(Member::new(name, Role::Developer));
        team.escalate_to = "opus".into();
        let mut dev = crate::runner::Agent::fake(90, name);
        dev.raised = true;
        dev.preload(
            [
                super::Entry::User(format!("Look at {}", "a-word-that-does-not-fit".repeat(9))),
                super::Entry::User("[Crewdinator] Go on.".into()),
                super::Entry::Tool("Fresh: new session for the task after this one, as the team wants it".into()),
                super::Entry::Assistant("It is at https://example.org/a/path/that/is/longer/than/the/chat/is/wide/at/its/narrowest".into()),
                super::Entry::Error("No connection.".into()),
                super::Entry::Tool(format!("Read: {}", "/a/long/path".repeat(5))),
                super::Entry::Tool("Bash: cargo test --release --all-features -- --nocapture a_test_with_a_long_name".into()),
            ]
            .into_iter()
            .collect(),
        );
        dev.replay(Some(r#"{"type":"command_lifecycle","state":"started"}"#));
        f.running.insert(("A".into(), name.into()), dev);
        f.chat_with = name.into();
        f.attachments = vec!["/tmp/a.png".into(), format!("/tmp/{}.png", "a-long-name".repeat(9)).into()];
        for width in [300.0, 420.0, 700.0, 1000.0] {
            f.chats.clear();
            let texts = chat_in(&ctx, &mut f, &mut Default::default(), width, None);
            assert_fit(&texts, width);
            let has = |text: &str| texts.iter().any(|(_, t)| t == text);
            assert_eq!((has("New session"), has("History"), has("Attach"), has("Shift+Enter for a new line")), (width > 600.0, width > 600.0, width > 400.0, width > 600.0), "{texts:?}");
            // The user's message is at the right end of the 680 points messages take at most.
            let (user, app) = (texts.iter().find(|(_, t)| t.starts_with("Look at")).unwrap().0, texts.iter().find(|(_, t)| t == "Go on.").unwrap().0);
            assert!(app.left() > user.left() && user.right() < 24.0 + 680.0, "{user} {app}");
            // While it works, the fold says what it does.
            assert!(texts.iter().any(|(_, t)| t.starts_with("2 tool calls · Bash: cargo")), "{texts:?}");
            assert_fit(&chat_in(&ctx, &mut f, &mut Default::default(), width, Some(&texts.iter().find(|(_, t)| t.starts_with("2 tool")).unwrap().1)), width);
        }

        let summary = |preview: &str| super::history::Summary { id: "s".into(), started_at: 0, preview: preview.into(), path: None };
        let mut hv = super::HistoryView { open: true, for_key: Some(("A".into(), name.into())), list: vec![summary(&"What it was asked first ".repeat(9)), summary("")], viewing: None };
        assert_fit(&chat_in(&ctx, &mut f, &mut hv, 300.0, None), 300.0);
        hv.viewing = Some((summary(""), super::chat_log::View::past(&(0..2).map(|i| super::Entry::Error(format!("No {i}"))).collect())));
        assert_fit(&chat_in(&ctx, &mut f, &mut hv, 300.0, None), 300.0);
    }

    #[test]
    fn the_row_under_the_input_lists_skills_and_attachments_go_with_a_click() {
        let lists = crate::tasks::tests::Lists::new("app-input");
        let mut f = app(&lists);
        let lead = crate::runner::Agent::fake(91, "A-lead");
        lead.replay(Some(r#"{"type":"control_response","response":{"response":{"commands":[{"name":"simplify","description":"Clean up code"}]}}}"#));
        f.chat_with = f.store.teams[0].lead_name();
        f.running.insert(("A".into(), f.chat_with.clone()), lead);
        assert!(chat(&mut f, None).iter().any(|t| t == "No messages in this session. Send one to get started."));
        f.draft = "Please".into();
        // A click on it again changes nothing: the list is open.
        let ctx = context();
        for _ in 0..2 {
            chat_in(&ctx, &mut f, &mut Default::default(), 700.0, Some("Skills"));
            assert_eq!(f.draft, "Please /");
            let texts = chat_in(&ctx, &mut f, &mut Default::default(), 700.0, None);
            assert!(texts.iter().any(|(_, t)| t == "/simplify  Clean up code"), "{texts:?}");
        }
        // A path at the end of the draft is no command: the list opens all the same.
        f.draft = "Look at /home/x".into();
        chat(&mut f, Some("Skills"));
        assert_eq!(f.draft, "Look at /home/x /");
        // However many files there are, the button stays in the window.
        f.attachments = (0..200).map(|i| format!("/tmp/picture-{i}.png").into()).collect();
        let texts = chat_in(&context(), &mut f, &mut Default::default(), 700.0, None);
        assert!(texts.iter().any(|(rect, t)| t == "Send" && rect.bottom() < 1000.0), "{texts:?}");
        f.attachments = vec!["/tmp/a.png".into(), "/tmp/b.png".into()];
        chat(&mut f, Some("a.png"));
        assert_eq!(f.attachments, [std::path::PathBuf::from("/tmp/b.png")]);
        f.running.clear();
        assert!(chat(&mut f, None).iter().any(|t| t == "Start the team to talk to its agents."));
    }

    /// Draws the header and the dialogs of app `f`, `width` wide, clicks `click` if given, and returns the texts.
    fn header(ctx: &egui::Context, f: &mut super::Factory, width: f32, click: Option<&str>) -> Vec<(egui::Rect, String)> {
        crate::worktree::tests::draw(ctx, width, click, |ui| {
            super::team_header(ui, f);
            super::message_all_dialog(ui.ctx(), f);
        })
    }

    /// Team "A" of a lead at rest, Dev in a turn, QA that stopped, and Late, who was added since.
    fn mixed_team(lists: &crate::tasks::tests::Lists) -> super::Factory {
        let mut f = app(lists);
        let team = &mut f.store.teams[0];
        team.members = vec![Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa), Member::new("Late", Role::Developer)];
        let lead = team.lead_name();
        for (pid, name) in [(97, lead.as_str()), (98, "Dev"), (99, "QA")] {
            f.running.insert(("A".into(), name.into()), crate::runner::Agent::fake(pid, name));
        }
        f.running[&("A".to_string(), "Dev".to_string())].replay(Some(r#"{"type":"system","subtype":"init"}"#));
        f.running[&("A".to_string(), "QA".to_string())].replay(None);
        f
    }

    #[test]
    fn the_header_fits_and_has_the_controls_of_all_agents_only_while_the_team_runs() {
        let lists = crate::tasks::tests::Lists::new("app-header");
        let (ctx, mut f) = (context(), mixed_team(&lists));
        f.store.teams[0].permission_mode = "bypassPermissions".into();
        f.refresh_teams();
        // The narrowest is that of the smallest window with the widest teams panel.
        for width in [512.0, 700.0, 890.0, 910.0, 1000.0] {
            let texts = header(&ctx, &mut f, width, None);
            assert_fit(&texts, width);
            let has = |text: &str| texts.iter().any(|(_, t)| t == text);
            assert!(has("Stop team") && has(super::theme::icon::PAUSE) && has(super::theme::icon::MESSAGE_ALL), "{texts:?}");
            assert_eq!((has("Pause all"), has("Message all")), (width > 900.0, width > 900.0), "{width}");
        }
        f.running.clear();
        let texts = header(&ctx, &mut f, 1000.0, None);
        assert!(texts.iter().all(|(_, t)| t != "Pause all" && t != "Message all"), "{texts:?}");
    }

    #[test]
    fn pause_all_leaves_agents_at_rest_alone_and_holds_what_the_app_sends_by_itself() {
        let lists = crate::tasks::tests::Lists::new("app-pause");
        let (ctx, mut f) = (context(), mixed_team(&lists));
        let paused = |f: &super::Factory| -> Vec<String> { f.running.iter().filter(|(_, a)| a.paused()).map(|((_, n), _)| n.clone()).collect() };
        header(&ctx, &mut f, 1000.0, Some("Pause all"));
        assert_eq!(paused(&f), ["Dev"]);
        assert!(super::on_hold(&f.running, "A") && !super::on_hold(&f.running, "B"));
        use super::NodeState;
        let states = |f: &super::Factory| super::agent_rows(&f.store.teams[0], &f.running, &[], &[]).iter().map(|r| r.state).collect::<Vec<_>>();
        let at_rest = states(&f)[0];
        assert_eq!(states(&f), [at_rest, NodeState::Paused, NodeState::Failed, NodeState::Off]);
        assert_ne!(at_rest, NodeState::Paused);
        for width in [512.0, 1000.0] {
            let texts = header(&ctx, &mut f, width, None);
            assert_fit(&texts, width);
            assert!(texts.iter().any(|(_, t)| t == "1 agent paused"), "{width}: {texts:?}");
        }
        // A message to the lead does not set Dev going, and that shows.
        let lead = f.store.teams[0].lead_name();
        f.running.get_mut(&("A".into(), lead)).unwrap().send("Go on", &[]);
        assert_eq!(states(&f)[..2], [NodeState::Working, NodeState::Paused]);
        f.chat_with = "Dev".into();
        assert!(chat(&mut f, None).iter().any(|t| t == "Dev is paused. Send it a message to go on."));

        let lead = ("A".to_string(), f.store.teams[0].lead_name());
        let routine = crate::team::Routine { prompt: "Look".into(), ..crate::team::Routine::new("R") };
        f.store.teams[0].routines.push(routine);
        let told = |f: &super::Factory| f.running[&lead].log(|log| log.iter().filter(|e| matches!(e, super::Entry::User(_))).count());
        let run = |f: &mut super::Factory| {
            f.run_routines();
            f.routine_next.values_mut().for_each(|next| *next = 0);
            f.run_routines();
        };
        run(&mut f);
        assert_eq!(told(&f), 1, "skipped");
        f.running.get_mut(&("A".into(), "Dev".into())).unwrap().send("Go on", &[]);
        assert!(paused(&f).is_empty());
        assert_eq!(states(&f)[1], NodeState::Working);
        assert!(header(&ctx, &mut f, 1000.0, None).iter().all(|(_, t)| !t.contains("paused")));
        run(&mut f);
        assert_eq!(told(&f), 2);
    }

    #[test]
    fn pause_all_takes_the_permission_cards_away_and_leaves_their_agents_paused() {
        let lists = crate::tasks::tests::Lists::new("app-pause-cards");
        let (ctx, mut f) = (context(), mixed_team(&lists));
        f.store.teams[0].worktrees = true;
        let seat = |name: &str| ("A".to_string(), name.to_string());
        let lead = f.store.teams[0].lead_name();
        let ask = |id: &str, subagent: serde_json::Value| {
            serde_json::json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "agent_id": subagent}}).to_string()
        };
        // Dev waits in its turn; the lead is at rest, but its subagent in the background waits.
        f.running[&seat("Dev")].replay(Some(&ask("p1", serde_json::Value::Null)));
        f.running[&seat(&lead)].replay(Some(r#"{"type":"system","subtype":"task_started","task_id":"a1","task_type":"local_agent"}"#));
        f.running[&seat(&lead)].replay(Some(&ask("p2", "a1".into())));
        assert_eq!(super::questions(&f.running).len(), 2);
        header(&ctx, &mut f, 1000.0, Some("Pause all"));
        assert!(super::questions(&f.running).is_empty());
        // The planner goes by the seats: it starts no task in a worktree while one is paused.
        let seats = crate::sessions::seats(&f.running);
        for name in [lead.as_str(), "Dev"] {
            assert!(seats[&seat(name)].paused && !seats[&seat(name)].at_rest, "{name}");
        }
        assert!(header(&ctx, &mut f, 1000.0, None).iter().any(|(_, t)| t == "2 agents paused"));
    }

    #[test]
    fn a_message_to_all_is_in_every_chat_and_says_whom_it_did_not_reach() {
        let lists = crate::tasks::tests::Lists::new("app-all");
        let (ctx, mut f) = (context(), mixed_team(&lists));
        f.running[&("A".to_string(), "Dev".to_string())].pause();
        header(&ctx, &mut f, 1000.0, Some("Message all"));
        assert!(f.message_all.is_some());
        // Nothing to send yet.
        header(&ctx, &mut f, 1000.0, Some("Send to all"));
        f.message_all.as_mut().unwrap().1 = " Wrap up \n".into();
        header(&ctx, &mut f, 1000.0, Some("Send to all"));
        assert!(f.message_all.is_none());
        for (name, got) in [(f.store.teams[0].lead_name(), true), ("Dev".into(), true), ("QA".into(), false)] {
            let agent = &f.running[&("A".to_string(), name.clone())];
            assert_eq!(agent.log(|log| log.iter().any(|e| *e == super::Entry::User("Wrap up".into()))), got, "{name}");
            assert!(!agent.paused());
        }
        assert_eq!(f.notifications, [("A".to_string(), "Your message did not reach: QA, Late. Not running.".to_string(), false)]);
    }

    #[test]
    fn a_short_message_stays_on_one_line() {
        for text in ["1. fix it now", "* star item here", "- [ ] a task to do", "`cargo test --release --all`", "fix it now"] {
            let mut width = 0.0;
            let height = |width: f32| {
                let texts = crate::worktree::tests::draw(&context(), width, None, |ui| super::message(ui, text.into()));
                texts.iter().fold(egui::Rect::NOTHING, |all, (rect, _)| all.union(*rect)).height()
            };
            crate::worktree::tests::draw(&context(), 800.0, None, |ui| width = super::bubble_width(ui, text, 680.0));
            assert!(width < 300.0 && height(width) == height(680.0), "{text:?} at {width}");
        }
    }

    #[test]
    fn a_name_stays_while_it_is_in_use_and_is_never_that_of_another() {
        use egui::{Event, Id, Key, Modifiers};
        let lists = crate::tasks::tests::Lists::new("app-names");
        let (ctx, mut f) = (context(), app(&lists));
        f.view = super::View::Design;
        for (team, name) in f.store.teams.iter_mut().zip(["Team 1", "Team 3"]) {
            team.name = name.into();
            team.members = vec![Member::new("Dev", Role::Developer), Member::new("Dev 3", Role::Developer)];
        }
        let lead = f.store.teams[0].lead_name();
        f.running.extend([&lead, "Dev"].map(|name| (("Team 1".to_string(), name.to_string()), crate::runner::Agent::fake(95, name))));
        // Types in the field `id` of team `i`: "<" is Backspace. Returns the texts there are then.
        let write = |f: &mut super::Factory, i: usize, id: Id, keys: &str| {
            f.selected = i;
            let mut frame = |events| {
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 1400.0));
                let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| super::shell(ui, f, None));
                let texts: Vec<_> = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t.galley.text().to_string()) } else { None }).collect();
                output.drop_without_applying_deltas();
                texts
            };
            frame(vec![]);
            ctx.memory_mut(|m| m.request_focus(id));
            frame(vec![]);
            for key in keys.chars() {
                frame(vec![match key {
                    '<' => Event::Key { key: Key::Backspace, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
                    key => Event::Text(key.into()),
                }]);
            }
            frame(vec![])
        };
        let ids: Vec<_> = f.store.teams.iter().map(|t| t.id.clone()).collect();
        let (team, agent) = (|i: usize| Id::new((&ids[i], "name")), |i: usize, j: usize| Id::new((&ids[i], "agent", j)));

        // The team runs, and so does its first agent. The second one was added since.
        let texts = write(&mut f, 0, team(0), "0");
        assert!(f.store.teams[0].name == "Team 1" && texts.iter().any(|t| t == "Stop team"), "{texts:?}");
        write(&mut f, 0, agent(0, 0), "0");
        write(&mut f, 0, agent(0, 1), "0");
        assert_eq!(f.store.teams[0].members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Dev", "Dev 30"]);

        // The other team is never "Team 1", and shows it only while it is typed.
        assert!(write(&mut f, 1, team(1), "<1").iter().any(|t| t == "This name is taken."));
        assert_eq!(f.store.teams[1].name, "Team 3", "nor half a name when it is left at that");
        write(&mut f, 1, team(1), "0");
        assert_eq!(f.store.teams[1].name, "Team 10");
        write(&mut f, 1, agent(1, 1), "<<");
        write(&mut f, 1, team(1), "<");
        assert_eq!((f.store.teams[1].name.as_str(), f.store.teams[1].members[1].name.as_str()), ("Team 10", "Dev 3"));
        // Nor is it nothing, or one that gives the lead the name of an agent.
        write(&mut f, 1, team(1), "0<<<<<<<<<");
        assert_eq!(f.store.teams[1].name, "Team 10");
        f.store.teams[1].members[0].name = "X-lead".into();
        assert!(write(&mut f, 1, team(1), "X").iter().any(|t| t == "This name is taken."));
        // A key pressed as the team starts comes too late.
        f.store.teams[1].members[0].name = "Dev".into();
        write(&mut f, 1, team(1), "Y");
        let name = f.store.teams[1].name.clone();
        f.running.insert((name.clone(), "Dev".into()), crate::runner::Agent::fake(96, "Dev"));
        write(&mut f, 1, team(1), "Z");
        assert_eq!(f.store.teams[1].name, name);
    }

    #[test]
    fn a_permission_card_shows_the_whole_call_and_takes_the_answer() {
        let draw = |input: &serde_json::Value, click| {
            let mut decision = None;
            let texts = crate::worktree::tests::draw(&context(), 320.0, click, |ui| decision = decision.or(super::permission_card(ui, "Dev", "Bash", input)));
            (texts, decision)
        };
        let input = serde_json::json!({"command": "cargo build", "dangerouslyDisableSandbox": true});
        let (texts, decision) = draw(&input, None);
        let texts: Vec<_> = texts.into_iter().map(|(_, t)| t).collect();
        assert_eq!((texts, decision), (["Dev wants to use Bash", "cargo build", "dangerouslyDisableSandbox", "true", "Allow", "Deny"].map(String::from).to_vec(), None));
        assert_eq!((draw(&input, Some("Allow")).1, draw(&input, Some("Deny")).1), (Some(true), Some(false)));
        // A long one is whole, and leaves the buttons in reach.
        let long = (0..500).map(|i| format!("echo {i}")).collect::<Vec<_>>().join("\n");
        let (texts, decision) = draw(&serde_json::json!({ "command": long }), Some("Allow"));
        assert!(decision == Some(true) && texts.iter().any(|(_, t)| *t == long));
        assert!(texts.iter().find(|(_, t)| t == "Allow").unwrap().0.bottom() < 320.0);
    }

    #[test]
    fn the_permissions_menu_explains_itself_while_the_team_runs_too() {
        let lists = crate::tasks::tests::Lists::new("app-permissions");
        let mut f = app(&lists);
        let mode = f.store.teams[0].permission_mode.clone();
        for running in [false, true] {
            if running {
                f.running.insert(("A".into(), "Dev".into()), crate::runner::Agent::fake(96, "Dev"));
            }
            let ctx = context();
            let mut time = 0.0;
            let mut frame = |events| {
                time += 1.0;
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
                let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() }, |ui| super::team_header(ui, &mut f));
                let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some((t.galley.text().to_string(), t.visual_bounding_rect().center())) } else { None });
                let texts: Vec<_> = texts.collect();
                output.drop_without_applying_deltas();
                texts
            };
            frame(vec![]);
            let at = frame(vec![]).iter().find(|(t, _)| *t == mode).expect("the menu").1;
            frame(vec![egui::Event::PointerMoved(at)]);
            frame(vec![]);
            let texts = frame(vec![]);
            assert!(texts.iter().any(|(t, _)| t.starts_with("What the agents may do without asking you.")), "running: {running}, {texts:?}");
        }
    }

    #[test]
    fn a_new_request_comes_under_those_on_screen() {
        let running = super::Running::from(["Zoe", "Dev"].map(|n| (("T".to_string(), n.to_string()), crate::runner::Agent::fake(95, n))));
        let ask = |agent: &str, id: &str| {
            let request = serde_json::json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {}}});
            running[&("T".to_string(), agent.to_string())].replay(Some(&request.to_string()));
        };
        for (agent, id) in [("Zoe", "1"), ("Dev", "2"), ("Zoe", "3")] {
            ask(agent, id);
        }
        assert_eq!(super::questions(&running).iter().map(|(.., q)| q.request_id.as_str()).collect::<Vec<_>>(), ["1", "2", "3"]);
    }

    #[test]
    fn the_second_click_of_a_double_click_does_not_answer_the_next_request() {
        let ctx = context();
        let mut waiting = vec!["first", "second"];
        let mut time = 0.0;
        let mut frame = |waiting: &mut Vec<&'static str>, events: Vec<egui::Event>| {
            time += 0.05;
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 800.0));
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() };
            let mut at = egui::Pos2::ZERO;
            let output = ctx.run_ui(input, |ui| {
                let mut answered = None;
                for id in waiting.iter() {
                    if ui.push_id(id, |ui| super::permission_card(ui, "Dev", "Bash", &serde_json::json!({ "command": "ls" }))).inner.is_some() {
                        answered = Some(*id);
                    }
                }
                waiting.retain(|id| Some(*id) != answered);
            });
            for s in output.shapes.iter().rev() {
                if let egui::Shape::Text(t) = &s.shape && t.galley.text() == "Allow" {
                    at = t.visual_bounding_rect().center();
                }
            }
            output.drop_without_applying_deltas();
            at
        };
        frame(&mut waiting, vec![]);
        let at = frame(&mut waiting, vec![]);
        frame(&mut waiting, vec![egui::Event::PointerMoved(at)]);
        let click = |frame: &mut dyn FnMut(&mut Vec<&'static str>, Vec<egui::Event>) -> egui::Pos2, waiting: &mut Vec<&'static str>| {
            for pressed in [true, false] {
                frame(waiting, vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }]);
            }
        };
        click(&mut frame, &mut waiting);
        assert_eq!(waiting, ["second"]);
        // The second card is drawn where the first one was before the button goes down again.
        frame(&mut waiting, vec![]);
        click(&mut frame, &mut waiting);
        assert_eq!(waiting, ["second"]);
    }

    #[test]
    fn a_question_can_be_answered_however_many_options_it_has() {
        let options: Vec<_> = (0..4).map(|i| serde_json::json!({"label": format!("Option {i}")})).collect();
        let questions: Vec<_> = (0..4).map(|i| serde_json::json!({"question": format!("Question {i}?"), "options": options})).collect();
        let input = serde_json::json!({ "questions": questions });
        // The first option of each and the button under them, in a window 1000 points high.
        let mut picks = vec![(vec![true, false, false, false], String::new()); 4];
        let mut answers = None;
        crate::worktree::tests::draw(&context(), 320.0, Some("Answer"), |ui| {
            ui.add_space(300.0);
            answers = answers.take().or(super::question_card(ui, "Dev", &input, &mut picks));
        });
        assert_eq!(answers.unwrap().len(), 4);
    }

    #[test]
    fn a_side_panel_is_collapsed_by_its_edge_and_comes_back_as_wide_as_it_was() {
        let lists = crate::tasks::tests::Lists::new("app-panels");
        let (ctx, mut f) = (context(), app(&lists));
        let mut time = 0.0;
        let mut frame = |f: &mut super::Factory, events: Vec<egui::Event>| {
            time += 0.1;
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 900.0));
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() };
            ctx.run_ui(input, |ui| super::shell(ui, f, None)).drop_without_applying_deltas();
        };
        let at = |x: f32| egui::pos2(x, 500.0);
        let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        let mut drag = |f: &mut super::Factory, from: f32, to: f32| {
            for events in [vec![egui::Event::PointerMoved(at(from))], vec![button(at(from), true)], vec![egui::Event::PointerMoved(at(to))], vec![button(at(to), false)]] {
                frame(f, events);
            }
            (0..10).for_each(|_| frame(f, vec![]));
        };
        drag(&mut f, 0.0, 0.0);
        let width = f.store.layout.teams_width;
        drag(&mut f, width, 300.0);
        assert_eq!((f.store.layout.teams_open, f.store.layout.teams_width), (true, 300.0));
        drag(&mut f, 300.0, 0.0);
        assert_eq!((f.store.layout.teams_open, f.store.layout.teams_width), (false, 300.0));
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
        assert!(has(&texts, "· Adaptive") && has(&texts, "New session") && !has(&texts, "Start again") && !has(&texts, "Resume the session"), "{texts:?}");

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

/// "Your usage limits" at the bottom of the sidebar.
fn usage_panel(ui: &mut egui::Ui) {
    let Some(usage) = usage::latest() else { return };
    // (name, value, part used, detail)
    let mut rows: Vec<(&str, String, f64, String)> = Vec::new();
    for (name, w) in usage.iter().flat_map(|u| [("5-hour", &u.five_hour), ("Weekly, all models", &u.seven_day)]) {
        let Some(w) = w else { continue };
        let pct = w.utilization.unwrap_or(0.0);
        let reset = w.resets_at.as_deref().and_then(usage::reset_label).map(|r| format!("Resets {r}"));
        rows.push((name, format!("{pct:.0}%"), pct / 100.0, reset.unwrap_or_default()));
    }
    if let Some(e) = usage.as_ref().and_then(|u| u.extra_usage.as_ref()).filter(|e| e.is_enabled)
        && let Some(limit) = e.monthly_limit.filter(|l| *l > 0.0)
    {
        let used = e.used_credits.unwrap_or(0.0);
        rows.push(("Usage credits", dollars(used / 100.0), used / limit, format!("of {}", dollars(limit / 100.0))));
    }
    egui::Frame::new().inner_margin(egui::Margin { left: 12, right: 12, top: 16, bottom: 0 }).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        theme::caption(ui, "Your usage limits");
        if usage.is_none() {
            ui.label(theme::small(ui, "Not available"));
        }
        for (name, value, part, detail) in rows {
            ui.add_space(6.0);
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = 16.0;
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(name).small());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(egui::RichText::new(value).small()));
                });
            });
            theme::bar(ui, part as f32, ui.visuals().hyperlink_color);
            if !detail.is_empty() {
                ui.label(theme::small(ui, detail));
            }
        }
    });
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
