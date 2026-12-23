use crate::tasks::Task;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{fs, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Developer,
    Qa,
    Reviewer,
    Custom,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Developer, Role::Qa, Role::Reviewer, Role::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Role::Developer => "Developer",
            Role::Qa => "QA",
            Role::Reviewer => "Reviewer",
            Role::Custom => "Custom",
        }
    }

    pub fn default_instructions(self) -> &'static str {
        match self {
            Role::Developer => "Implements the requested changes, builds them, and reports what changed and how to run it.",
            Role::Qa => "Tests every change a developer hands over by running the app, reports PASS/FAIL with evidence. Never edits code.",
            Role::Reviewer => "Reviews diffs for bugs and convention breaks before work is considered done. Never edits code.",
            Role::Custom => "",
        }
    }

    /// The summary of `default_instructions` that teammates get.
    pub fn default_summary(self) -> &'static str {
        match self {
            Role::Developer => "Implements the requested changes.",
            Role::Qa => "Tests changes by running the app and reports PASS/FAIL. Never edits code.",
            Role::Reviewer => "Reviews diffs for bugs and convention breaks. Never edits code.",
            Role::Custom => "",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    pub role: Role,
    /// Empty means its role's model, else the lead's (`Team::model_of`).
    pub model: String,
    /// `--effort`; empty means its role's, else the lead's (`Team::effort_of`).
    #[serde(default)]
    pub effort: String,
    /// The member's own prompt, used when `override_prompt` is on.
    pub instructions: String,
    /// What teammates are told `instructions` make this member do, used when `override_prompt` is on; empty = only its role label.
    #[serde(default)]
    pub summary: String,
    /// The name of one of the team's roles (Roles page); empty = the built-in `role`.
    #[serde(default)]
    pub team_role: String,
    /// Use `instructions` instead of the role's prompt. Members saved before roles existed load with it on, keeping their text.
    #[serde(default = "yes")]
    pub override_prompt: bool,
}

impl Member {
    pub fn new(name: &str, role: Role) -> Self {
        Self { name: name.into(), role, model: String::new(), effort: String::new(), instructions: String::new(), summary: String::new(), team_role: String::new(), override_prompt: false }
    }

    /// What the member is called in prompts and the agent list: its team role, else its built-in role.
    pub fn role_label(&self) -> &str {
        if self.team_role.trim().is_empty() { self.role.label() } else { self.team_role.trim() }
    }

    /// The prompt the member runs with: its own when overridden, else the team role of that name (a team role named
    /// like a built-in one replaces it), else the built-in role's default.
    pub fn prompt<'a>(&'a self, roles: &'a [TeamRole]) -> &'a str {
        if self.override_prompt {
            return &self.instructions;
        }
        let label = self.role_label();
        roles.iter().find(|r| r.name.trim() == label).map_or(self.role.default_instructions(), |r| &r.prompt)
    }

    /// The short summary teammates get in place of `prompt`, chosen the same way; empty = its role label says it all.
    pub fn role_summary<'a>(&'a self, roles: &'a [TeamRole]) -> &'a str {
        if self.override_prompt {
            return &self.summary;
        }
        let label = self.role_label();
        roles.iter().find(|r| r.name.trim() == label).map_or(self.role.default_summary(), |r| &r.summary)
    }

    /// Turns `override_prompt` on, starting from the role's prompt and summary unless the member already has a prompt of its own.
    pub fn start_override(&mut self, roles: &[TeamRole]) {
        if self.instructions.trim().is_empty() {
            self.override_prompt = false;
            self.instructions = self.prompt(roles).to_string();
            // An earlier override may have copied another role's summary, which does not describe this prompt; one the user typed stays.
            // shortcut: a copy whose role was edited or removed since passes for typed, store where it came from if that matters.
            let own = self.summary.trim();
            let copied = Role::ALL.iter().any(|r| r.default_summary() == own) || roles.iter().any(|r| r.summary.trim() == own);
            if own.is_empty() || copied {
                self.summary = self.role_summary(roles).to_string();
            }
        }
        self.override_prompt = true;
    }
}

/// When a member goes on to another session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionPolicy {
    /// After each task it completes, and back to the session of one that is reopened.
    #[default]
    Fresh,
    /// Only when the user says so.
    Persistent,
    /// When its next task has nothing to do with what the session holds.
    Adaptive,
}

impl SessionPolicy {
    pub const ALL: [SessionPolicy; 3] = [SessionPolicy::Fresh, SessionPolicy::Persistent, SessionPolicy::Adaptive];

    pub fn label(self) -> &'static str {
        match self {
            SessionPolicy::Fresh => "Fresh",
            SessionPolicy::Persistent => "Persistent",
            SessionPolicy::Adaptive => "Adaptive",
        }
    }

    pub fn explained(self) -> &'static str {
        match self {
            SessionPolicy::Fresh => "An agent starts a new session after each task it completes. A reopened task brings back the session that completed it.",
            SessionPolicy::Persistent => "An agent keeps its session until you reset it. When another session did the earlier work of a reopened task or a follow-up, its chat offers to go back to that one.",
            SessionPolicy::Adaptive => "An agent keeps its session for the same task and for linked follow-ups. It starts a new one for unrelated work, at the context limit, and after two QA failures of a task in a row.",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Team {
    /// Stable across renames; keys the team's secrets in the OS keychain. Teams saved before it existed get one on load.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Sessions started in this directory (or below) get the team. Empty = every session.
    pub directory: String,
    /// Each task gets a Git worktree of its own instead of the directory (see `worktree`).
    #[serde(default)]
    pub worktrees: bool,
    /// `worktrees` still is the app's choice, by the directory (`Workspaces::follow_default`). Off once the user set it, and
    /// for teams from before there was a default.
    #[serde(default)]
    pub worktrees_auto: bool,
    /// The user is in the field of the directory, so that may be half a path.
    #[serde(skip)]
    pub typing: bool,
    pub rules: String,
    /// `--model` of the lead the app runs, and of members whose own model is empty. Empty = Claude Code's default.
    #[serde(default)]
    pub lead_model: String,
    /// `--effort` of the lead, and of members whose own and role's effort are empty. Empty = no flag.
    #[serde(default)]
    pub lead_effort: String,
    pub members: Vec<Member>,
    /// `--permission-mode` of the sessions the app runs; the user answers its prompts in the app.
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    /// Prompts the app sends to the lead on a schedule, while the app and the lead are running.
    #[serde(default)]
    pub routines: Vec<Routine>,
    /// Named prompts the user keeps for this team; picking one fills in a teammate's instructions.
    #[serde(default)]
    pub roles: Vec<TeamRole>,
    /// Names of the team's secrets; their values are only in the OS keychain (see `secrets`).
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Prompts with fill-in fields the user runs from the Actions page; the result goes to the lead's chat.
    #[serde(default)]
    pub actions: Vec<Action>,
    /// The link to Crewdinator on another machine: master, worker or off.
    #[serde(default)]
    pub remote: crate::remote::Config,
    #[serde(default)]
    pub sessions: SessionPolicy,
    /// The tokens a session may hold and still get another task, with the Adaptive policy.
    #[serde(default = "default_context_limit")]
    pub context_limit: u64,
    /// The `--model` a member goes on with when a task of it failed QA twice in a row; empty = its own.
    #[serde(default)]
    pub escalate_to: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamRole {
    pub name: String,
    pub prompt: String,
    /// What the teammates of the role's agents are told they do; empty = only the role's name.
    #[serde(default)]
    pub summary: String,
    /// Default `--model` of the role's agents; empty = the lead's.
    #[serde(default)]
    pub model: String,
    /// Default `--effort` of the role's agents; empty = the lead's.
    #[serde(default)]
    pub effort: String,
    /// The MCP servers the role's agents load, by name; None = every server Claude Code would load.
    #[serde(default)]
    pub mcp_servers: Option<Vec<String>>,
}

impl TeamRole {
    pub fn new(name: &str, prompt: &str) -> Self {
        Self { name: name.into(), prompt: prompt.into(), summary: String::new(), model: String::new(), effort: String::new(), mcp_servers: None }
    }

    /// A copy of a built-in role: its agents run as before.
    pub fn builtin(role: Role) -> Self {
        Self { summary: role.default_summary().into(), ..Self::new(role.label(), role.default_instructions()) }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Routine {
    pub name: String,
    pub enabled: bool,
    pub prompt: String,
    pub schedule: Schedule,
    /// Unix seconds of the last time it was sent; 0 = never.
    pub last_run: i64,
}

impl Routine {
    pub fn new(name: &str) -> Self {
        Self { name: name.into(), enabled: true, prompt: String::new(), schedule: Schedule::Every { n: 1, hours: true }, last_run: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Schedule {
    /// Every `n` minutes, or hours when `hours`.
    Every { n: u32, hours: bool },
    /// At `hour:minute` local time on the ticked days, Monday first.
    Daily { hour: u32, minute: u32, days: [bool; 7] },
}

impl Schedule {
    /// The first time this schedule fires strictly after `t` (Unix seconds); i64::MAX if never.
    pub fn next_after(&self, t: i64) -> i64 {
        match *self {
            Schedule::Every { n, hours } => t + i64::from(n.max(1)) * if hours { 3600 } else { 60 },
            Schedule::Daily { hour, minute, days } => {
                let Some(today) = crate::os::local_time(t) else { return i64::MAX };
                for offset in 0..=7 {
                    let mut tm = today;
                    tm.tm_mday += offset;
                    tm.tm_hour = hour as i32;
                    tm.tm_min = minute as i32;
                    tm.tm_sec = 0;
                    tm.tm_isdst = -1;
                    let at = crate::os::make_local_time(&mut tm);
                    if at > t && days[((tm.tm_wday + 6) % 7) as usize] {
                        return at;
                    }
                }
                i64::MAX
            }
        }
    }
}

/// A prompt the user sends to the lead on demand, after filling in its fields.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub name: String,
    /// `{{key}}` is replaced by the value of the field with that key.
    pub prompt: String,
    #[serde(default)]
    pub fields: Vec<ActionField>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionField {
    pub label: String,
    pub key: String,
    pub kind: FieldKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldKind {
    #[default]
    Text,
    Multiline,
    Checkbox,
}

impl FieldKind {
    pub const ALL: [FieldKind; 3] = [FieldKind::Text, FieldKind::Multiline, FieldKind::Checkbox];

    pub fn label(self) -> &'static str {
        match self {
            FieldKind::Text => "Text",
            FieldKind::Multiline => "Multiline text",
            FieldKind::Checkbox => "Checkbox",
        }
    }

    /// The value a run dialog starts with; a checkbox's value is "true" or "false".
    pub fn initial_value(self) -> String {
        if self == FieldKind::Checkbox { "false".into() } else { String::new() }
    }
}

impl Action {
    /// Why the action cannot be saved, if it cannot.
    pub fn problem(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("The action needs a name.".into());
        }
        if self.prompt.trim().is_empty() {
            return Some("The action needs a prompt.".into());
        }
        for (i, f) in self.fields.iter().enumerate() {
            let key = f.key.trim();
            if key.is_empty() {
                return Some(format!("Field {} needs a key.", i + 1));
            }
            if key.contains(['{', '}']) {
                return Some(format!("The key \"{key}\" cannot contain braces."));
            }
            if self.fields[..i].iter().any(|g| g.key.trim() == key) {
                return Some(format!("Two fields use the key \"{key}\"."));
            }
        }
        None
    }

    /// The prompt with each `{{key}}` (spaces inside the braces allowed) replaced by its field's value, in the
    /// fields' order; fields the prompt does not mention are listed after it as "key: value" so nothing is lost.
    pub fn render(&self, values: &[String]) -> String {
        let value = |i: usize| values.get(i).map_or("", |v| v.trim());
        let mut used = vec![false; self.fields.len()];
        let mut out = String::new();
        let mut rest = self.prompt.trim();
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else { break };
            let key = after[..end].trim();
            out.push_str(&rest[..start]);
            match self.fields.iter().position(|f| f.key.trim() == key) {
                Some(i) => {
                    out.push_str(value(i));
                    used[i] = true;
                }
                None => out.push_str(&rest[start..start + 2 + end + 2]),
            }
            rest = &after[end + 2..];
        }
        out.push_str(rest);
        let extra: Vec<String> = (0..self.fields.len()).filter(|&i| !used[i]).map(|i| format!("{}: {}", self.fields[i].key.trim(), value(i))).collect();
        if !extra.is_empty() {
            out.push_str("\n\n");
            out.push_str(&extra.join("\n"));
        }
        out
    }
}

fn default_permission_mode() -> String {
    "auto".into()
}

fn default_context_limit() -> u64 {
    150_000
}

pub const PERMISSION_MODES: [&str; 5] = ["auto", "acceptEdits", "manual", "dontAsk", "bypassPermissions"];

impl Team {
    pub fn new(name: &str) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            enabled: true,
            directory: String::new(),
            worktrees: false,
            worktrees_auto: true,
            typing: false,
            rules: String::new(),
            lead_model: String::new(),
            lead_effort: String::new(),
            members: Vec::new(),
            permission_mode: default_permission_mode(),
            routines: Vec::new(),
            roles: Vec::new(),
            secrets: Vec::new(),
            actions: Vec::new(),
            remote: crate::remote::Config::default(),
            sessions: SessionPolicy::default(),
            context_limit: default_context_limit(),
            escalate_to: String::new(),
        }
    }

    /// The lead's session name; teammates address it with SendMessage, so it must be unique on the machine.
    pub fn lead_name(&self) -> String {
        format!("{}-lead", self.name.split_whitespace().collect::<Vec<_>>().join("-"))
    }

    /// The Claude Code shared task list every agent of this team works from (`CLAUDE_CODE_TASK_LIST_ID`).
    pub fn task_list_id(&self) -> String {
        let slug: String = self.name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
        format!("{TASK_LIST_PREFIX}-{slug}")
    }

    /// The team role `member` is in, matched by name like `Member::prompt`.
    pub fn role_of(&self, member: &Member) -> Option<&TeamRole> {
        let label = member.role_label();
        self.roles.iter().find(|r| r.name.trim() == label)
    }

    /// The member's own model, else its role's; empty when neither is set.
    pub fn own_model(&self, member: &Member) -> String {
        first_set([&member.model, self.role_of(member).map_or("", |r| &r.model)])
    }

    /// The member's own effort, else its role's; empty when neither is set.
    pub fn own_effort(&self, member: &Member) -> String {
        first_set([&member.effort, self.role_of(member).map_or("", |r| &r.effort)])
    }

    /// The `--model` the app starts `member` with: its own, else its role's, else the lead's; empty = no flag.
    pub fn model_of(&self, member: &Member) -> String {
        first_set([&self.own_model(member), &self.lead_model])
    }

    /// `model_of`, or the team's stronger model when `member` is `raised` to it.
    pub fn runs_on(&self, member: &Member, raised: bool) -> String {
        if raised { self.escalate_to.clone() } else { self.model_of(member) }
    }

    /// The `--effort` the app starts `member` with, in the same order as `model_of`; empty = no flag.
    pub fn effort_of(&self, member: &Member) -> String {
        first_set([&self.own_effort(member), &self.lead_effort])
    }

    /// Where the app starts this team's sessions.
    pub fn working_dir(&self) -> String {
        let dir = self.directory.trim();
        if dir.is_empty() { dirs::home_dir().map(|d| d.display().to_string()).unwrap_or_else(|| "/".into()) } else { dir.into() }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Store {
    pub teams: Vec<Team>,
    /// Live thumbnails of the agents' nested desktops in the agent list; off means no screenshots at all.
    #[serde(default = "yes")]
    pub desktop_preview: bool,
    /// Download new versions of the app without being asked; they are installed at the next start.
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// Sessions the app ran, so the History view can list them by team and agent.
    #[serde(default)]
    pub history: Vec<PastSession>,
    /// What QA found of the tasks on the teams' lists.
    #[serde(default)]
    pub checked: Vec<Checked>,
    /// The app's colours.
    #[serde(default)]
    pub theme: crate::theme::Theme,
    /// The side panels: open or collapsed, and their widths. Up to 0.2 they were others, saved as `layout`.
    #[serde(default, rename = "panels")]
    pub layout: Layout,
}

/// The Teams (left) and Tasks (right) panels, kept across restarts. Widths are egui points.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub teams_open: bool,
    pub teams_width: f32,
    pub tasks_open: bool,
    pub tasks_width: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Self { teams_open: true, teams_width: 232.0, tasks_open: true, tasks_width: 304.0 }
    }
}

/// One conversation an agent had; its transcript is Claude Code's `<id>.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PastSession {
    pub team: String,
    pub agent: String,
    pub id: String,
    /// Unix seconds.
    pub started_at: i64,
    /// The first message, on one line.
    pub preview: String,
    /// The tasks this session completed, as (id, subject), so reopening one resumes it. Versions up to 0.2.1 saved
    /// ids only, as `tasks`: those have no subject until the task list is read.
    #[serde(default, alias = "tasks", deserialize_with = "completed")]
    pub completed: Vec<(String, String)>,
}

fn completed<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<(String, String)>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Done {
        Task(String, String),
        Id(String),
    }
    let task = |done| match done {
        Done::Task(id, subject) => (id, subject),
        Done::Id(id) => (id, String::new()),
    };
    Ok(Vec::<Done>::deserialize(from)?.into_iter().map(task).collect())
}

/// A task that was completed, and what QA found of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checked {
    pub team: String,
    /// (id, subject), as in `PastSession::completed`.
    pub task: (String, String),
    /// QA failures in a row.
    pub failures: u32,
    /// Completed since the last failure that counted, so the next one counts too.
    pub completed: bool,
    /// The failures it already got a new session for.
    pub reset_at: u32,
    /// It was moved to the team's stronger model, which happens once.
    pub escalated: bool,
    /// Why it was not, as last said in the chat.
    pub skipped: String,
}

impl Default for Store {
    fn default() -> Self {
        Self { teams: Vec::new(), desktop_preview: true, auto_update: true, history: Vec::new(), checked: Vec::new(), theme: Default::default(), layout: Layout::default() }
    }
}

fn first_set<const N: usize>(values: [&str; N]) -> String {
    values.iter().map(|v| v.trim()).find(|v| !v.is_empty()).unwrap_or("").to_string()
}

/// A team id unique on this machine: time, pid and a counter.
pub fn new_id() -> String {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:x}-{:x}-{n:x}", std::process::id())
}

fn yes() -> bool {
    true
}

/// Starts every team's task list id.
pub const TASK_LIST_PREFIX: &str = "crewdinator";

pub fn data_dir() -> PathBuf {
    dirs::home_dir().expect("no home directory").join(".crewdinator")
}

/// Holds the Git worktrees of each team, in a folder with the team's id.
pub fn worktrees_dir() -> PathBuf {
    data_dir().join("worktrees")
}

impl Store {
    pub fn load() -> Self {
        Self::load_filling_ids().0
    }

    /// `load`, and whether any team got a new id, so the app saves it before an agent is started with it.
    pub fn load_filling_ids() -> (Self, bool) {
        let mut store: Self = fs::read_to_string(data_dir().join("teams.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let filled = store.fill_ids();
        (store, filled)
    }

    /// Gives teams saved before ids existed one; the app's autosave then keeps it.
    fn fill_ids(&mut self) -> bool {
        let mut filled = false;
        for t in self.teams.iter_mut().filter(|t| t.id.is_empty()) {
            t.id = new_id();
            filled = true;
        }
        filled
    }

    /// Notes that session `id` completed `task` of `team`; None when it is not known which one did. A task completed
    /// again belongs to its latest session.
    pub fn record_task(&mut self, team: &str, id: Option<&str>, task: &Task) {
        for h in self.history.iter_mut().filter(|h| h.team == team) {
            h.completed.retain(|c| !is_task(c, task));
        }
        if let Some(h) = self.history.iter_mut().find(|h| Some(h.id.as_str()) == id) {
            h.completed.push((task.id.clone(), task.subject.clone()));
        }
    }

    /// The session that completed `task` of `team`.
    pub fn task_session(&self, team: &str, task: &Task) -> Option<&PastSession> {
        self.history.iter().find(|h| h.team == team && h.completed.iter().any(|c| is_task(c, task)))
    }

    /// Forgets which tasks session `id` completed: it cannot be gone back to.
    pub fn forget(&mut self, id: &str) {
        self.history.iter_mut().filter(|h| h.id == id).for_each(|h| h.completed.clear());
    }

    /// Forgets which sessions completed `team`'s tasks and what QA found of them, except those still on its `list`:
    /// their ids may be reused.
    pub fn keep_tasks(&mut self, team: &str, list: &[Task]) {
        for h in self.history.iter_mut().filter(|h| h.team == team) {
            for (id, subject) in h.completed.iter_mut().filter(|c| c.1.is_empty()) {
                if let Some(t) = list.iter().find(|t| t.id == *id && t.done()) {
                    subject.clone_from(&t.subject);
                }
            }
            h.completed.retain(|c| list.iter().any(|t| is_task(c, t)));
        }
        self.checked.retain(|c| c.team != team || list.iter().any(|t| is_task(&c.task, t)));
    }

    /// What QA found of `task` of `team`; None when it was not seen completed.
    pub fn check(&self, team: &str, task: &Task) -> Option<&Checked> {
        self.checked.iter().find(|c| c.team == team && is_task(&c.task, task))
    }

    /// `check` to write to, added if needed.
    pub fn check_mut(&mut self, team: &str, task: &Task) -> &mut Checked {
        let i = self.checked.iter().position(|c| c.team == team && is_task(&c.task, task)).unwrap_or_else(|| {
            self.checked.push(Checked { team: team.into(), task: (task.id.clone(), task.subject.clone()), ..Checked::default() });
            self.checked.len() - 1
        });
        &mut self.checked[i]
    }

    pub fn save(&self) -> io::Result<()> {
        let dir = data_dir();
        fs::create_dir_all(&dir)?;
        write_atomic(&dir.join("teams.json"), &serde_json::to_string_pretty(self)?)
    }

    /// Writes one team as pretty JSON, the same shape it has in teams.json.
    pub fn export(team: &Team, path: &std::path::Path) -> io::Result<()> {
        fs::write(path, serde_json::to_string_pretty(team)?)
    }

    /// Adds the team in `path`, renamed "Name (2)", "Name (3)"… if the name is taken; returns its index.
    pub fn import(&mut self, path: &std::path::Path) -> Result<usize, String> {
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut team: Team = serde_json::from_str(&text).map_err(|e| format!("not a team file: {e}"))?;
        // A new team: its own id, and no secrets, since their values stay in the exporting team's keychain entries.
        team.id = new_id();
        team.secrets.clear();
        team.worktrees_auto = false;
        let taken = |n: &str| self.teams.iter().any(|t| t.name == n);
        if taken(&team.name) {
            let base = team.name.clone();
            team.name = (2..).map(|i| format!("{base} ({i})")).find(|n| !taken(n)).unwrap();
        }
        self.teams.push(team);
        Ok(self.teams.len() - 1)
    }

    /// The enabled team whose directory holds `cwd` most closely; a team with no directory applies everywhere. A worktree
    /// is its team's, wherever that has its directory.
    pub fn team_for_dir(&self, cwd: &str) -> Option<&Team> {
        // Those made under an earlier name of the app are where they were.
        let mut roots = crate::setup::legacy_data_dirs().map(|d| d.join("worktrees")).chain([worktrees_dir()]);
        if let Some(id) = roots.find_map(|root| Path::new(cwd).strip_prefix(root).ok()?.components().next()) {
            return self.teams.iter().find(|t| t.enabled && id.as_os_str() == t.id.as_str());
        }
        self.teams
            .iter()
            .filter(|t| t.enabled)
            .filter(|t| {
                let dir = t.directory.trim().trim_end_matches(crate::os::is_sep);
                dir.is_empty() || cwd.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with(crate::os::is_sep))
            })
            .max_by_key(|t| t.directory.trim().len())
    }
}

/// Whether a remembered (id, subject) is `task`: the id alone may be a later task's.
pub fn is_task((id, subject): &(String, String), task: &Task) -> bool {
    *id == task.id && *subject == task.subject
}

// Session-start hooks may read while we write, so never expose a half-written file.
pub fn write_atomic(path: &PathBuf, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_defaults_for_an_old_store_and_survives_a_round_trip() {
        let old: Store = serde_json::from_str(r#"{"teams":[]}"#).unwrap();
        assert_eq!(old.layout, Layout::default());
        let partial: Store = serde_json::from_str(r#"{"teams":[],"panels":{"tasks_open":false}}"#).unwrap();
        assert!(!partial.layout.tasks_open);
        assert!(partial.layout.teams_open);
        assert_eq!(partial.layout.tasks_width, 304.0);
        let store = Store { layout: Layout { teams_open: false, teams_width: 222.0, tasks_open: true, tasks_width: 333.0 }, ..Store::default() };
        let back: Store = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        assert_eq!(back.layout, store.layout);
    }

    #[test]
    fn members_use_their_role_prompt_unless_overridden() {
        // Saved before roles existed: no override_prompt field, so the member keeps its own text.
        let old: Member = serde_json::from_str(r#"{"name":"A","role":"Developer","model":"","instructions":"mine"}"#).unwrap();
        assert!(old.override_prompt);
        assert_eq!(old.prompt(&[]), "mine");
        let roles = vec![TeamRole::new("Developer", "team dev"), TeamRole::new("Writer", "writes")];
        let mut m = Member::new("B", Role::Developer);
        assert!(!m.override_prompt);
        assert_eq!(m.prompt(&[]), Role::Developer.default_instructions());
        assert_eq!(m.prompt(&roles), "team dev");
        m.team_role = "Writer".into();
        assert_eq!((m.role_label(), m.prompt(&roles)), ("Writer", "writes"));
        m.override_prompt = true;
        m.instructions = "own".into();
        assert_eq!(m.prompt(&roles), "own");
    }

    #[test]
    fn members_use_their_role_summary_unless_they_override_the_prompt() {
        let roles = vec![TeamRole { summary: "Builds it.".into(), ..TeamRole::new("Developer", "team dev") }, TeamRole::new("QA", "team qa")];
        let mut m = Member::new("A", Role::Developer);
        assert_eq!(m.role_summary(&[]), Role::Developer.default_summary());
        assert_eq!(m.role_summary(&roles), "Builds it.");
        // A team role replaces the built-in one, so the built-in summary may not describe it.
        assert_eq!(Member::new("B", Role::Qa).role_summary(&roles), "");
        m.override_prompt = true;
        assert_eq!(m.role_summary(&roles), "");
        m.summary = "Own work.".into();
        assert_eq!(m.role_summary(&roles), "Own work.");
        for role in Role::ALL {
            assert!(role.default_summary().len() < role.default_instructions().len() || role == Role::Custom);
        }
    }

    #[test]
    fn an_override_takes_its_prompt_and_summary_from_the_same_role() {
        let roles = vec![TeamRole { summary: "Writes the docs. ".into(), ..TeamRole::new("Writer", "") }];
        let qa = (Role::Qa.default_instructions(), Role::Qa.default_summary());
        let own = |m: &Member| (m.instructions.clone(), m.summary.clone());
        let to_qa = |m: &mut Member| {
            m.override_prompt = false;
            (m.role, m.team_role) = (Role::Qa, String::new());
            m.start_override(&roles);
            assert!(m.override_prompt);
        };
        // A role without a prompt leaves the agent's empty, so the next override starts over from the new role.
        let mut m = Member { team_role: "Writer".into(), ..Member::new("A", Role::Custom) };
        m.start_override(&roles);
        assert_eq!(own(&m), (String::new(), "Writes the docs. ".into()));
        to_qa(&mut m);
        assert_eq!(own(&m), (qa.0.into(), qa.1.into()));
        // The same after clearing a prompt copied from a built-in role.
        let mut m = Member::new("B", Role::Developer);
        m.start_override(&roles);
        m.instructions.clear();
        to_qa(&mut m);
        assert_eq!(own(&m), (qa.0.into(), qa.1.into()));
        // What the user typed stays: a summary, or a prompt with the summary it was copied with.
        let mut m = Member { summary: "Tests on Windows.".into(), ..Member::new("C", Role::Developer) };
        to_qa(&mut m);
        assert_eq!(own(&m), (qa.0.into(), "Tests on Windows.".into()));
        let mut m = Member { instructions: "Mine.".into(), summary: Role::Developer.default_summary().into(), ..Member::new("D", Role::Developer) };
        to_qa(&mut m);
        assert_eq!(own(&m), ("Mine.".into(), Role::Developer.default_summary().into()));
    }

    #[test]
    fn summaries_round_trip_and_old_teams_load_without_them() {
        let old = r#"{"name":"Old","enabled":true,"directory":"","rules":"","roles":[{"name":"QA","prompt":"p"}],
            "members":[{"name":"Dev","role":"Developer","model":"","instructions":"mine"}]}"#;
        let mut team: Team = serde_json::from_str(old).unwrap();
        assert_eq!((team.roles[0].summary.as_str(), team.members[0].summary.as_str()), ("", ""));
        team.roles[0].summary = "Tests.".into();
        team.members[0].summary = "Builds.".into();
        let saved: Team = serde_json::from_str(&serde_json::to_string(&team).unwrap()).unwrap();
        assert_eq!((saved.roles[0].summary.as_str(), saved.members[0].summary.as_str()), ("Tests.", "Builds."));
    }

    #[test]
    fn schedules_find_their_next_run() {
        assert_eq!(Schedule::Every { n: 15, hours: false }.next_after(1000), 1000 + 900);
        assert_eq!(Schedule::Every { n: 2, hours: true }.next_after(0), 7200);
        assert_eq!(Schedule::Daily { hour: 9, minute: 0, days: [false; 7] }.next_after(0), i64::MAX);
        // Every day at 09:30: within a day after t, at 09:30 local, and stable when asked again from the result.
        let daily = Schedule::Daily { hour: 9, minute: 30, days: [true; 7] };
        let t = 1_800_000_000;
        let next = daily.next_after(t);
        assert!(next > t && next <= t + 86_400);
        assert!(crate::history::format_time(next).ends_with("09:30"));
        assert!(daily.next_after(next) - next >= 82_800, "next day, allowing a DST shift");
        // Only one weekday ticked: the next run is within a week.
        let mut days = [false; 7];
        days[2] = true;
        let weekly = Schedule::Daily { hour: 9, minute: 30, days };
        let next = weekly.next_after(t);
        assert!(next > t && next <= t + 7 * 86_400);
        assert!(weekly.next_after(next) - next >= 6 * 86_400);
    }

    #[test]
    fn team_for_dir_prefers_the_closest_enabled_directory() {
        let mut global = Team::new("global");
        let mut myapp = Team::new("myapp");
        myapp.directory = "/src/MyApp/".into();
        let mut linux = Team::new("linux");
        linux.directory = "/src/MyApp/Linux".into();
        let mut off = Team::new("off");
        off.directory = "/src/MyApp/Linux/Core".into();
        off.enabled = false;
        global.directory.clear();
        let store = Store { teams: vec![global, myapp, linux, off], ..Store::default() };

        assert_eq!(store.team_for_dir("/src/MyApp/Linux/Core").unwrap().name, "linux");
        assert_eq!(store.team_for_dir("/src/MyApp").unwrap().name, "myapp");
        assert_eq!(store.team_for_dir("/src/MyAppX").unwrap().name, "global");
        // A worktree of a team, also of a deleted one, is nobody else's.
        let mut store = store;
        store.fill_ids();
        let tree = |id: &str| worktrees_dir().join(id).join("task-1/Linux").display().to_string();
        assert_eq!(store.team_for_dir(&tree(&store.teams[1].id)).unwrap().name, "myapp");
        assert_eq!(store.team_for_dir(&tree(&store.teams[1].id).replace(".crewdinator", ".crewloom")).unwrap().name, "myapp");
        assert!([tree(&store.teams[3].id), tree("gone")].iter().all(|cwd| store.team_for_dir(cwd).is_none()));
        assert_eq!(store.team_for_dir(&worktrees_dir().display().to_string()).unwrap().name, "global");
    }

    #[test]
    fn team_saved_before_the_lead_model_existed_still_loads() {
        let old = r#"{"teams":[{"name":"Old","enabled":true,"directory":"","rules":"",
            "members":[{"name":"Dev","role":"Developer","model":"","instructions":""}]}]}"#;
        let mut store: Store = serde_json::from_str(old).unwrap();
        assert_eq!(store.teams[0].lead_model, "");
        assert!(store.teams[0].secrets.is_empty());
        assert!(store.fill_ids() && !store.teams[0].id.is_empty());
        assert!(!store.fill_ids());
        assert_eq!(store.teams[0].members[0].name, "Dev");
        assert!(!store.teams[0].worktrees && !store.teams[0].worktrees_auto, "worktrees stay off");
    }

    #[test]
    fn session_policies_round_trip_and_old_teams_stay_as_they_were() {
        let old = r#"{"teams":[{"name":"Old","enabled":true,"directory":"","rules":"","members":[]}],
            "history":[{"team":"Old","agent":"Dev","id":"s1","started_at":5,"preview":"hi","completed":[["3","Fix login"]]}]}"#;
        let mut store: Store = serde_json::from_str(old).unwrap();
        let set = |t: &Team| (t.sessions, t.context_limit, t.escalate_to.clone());
        assert_eq!(set(&store.teams[0]), (SessionPolicy::Fresh, 150_000, String::new()));
        assert_eq!(set(&Team::new("New")), set(&store.teams[0]));
        let three = task("3", "Fix login");
        assert!(store.checked.is_empty() && store.check("Old", &three).is_none() && store.task_session("Old", &three).is_some());

        (store.teams[0].sessions, store.teams[0].context_limit, store.teams[0].escalate_to) = (SessionPolicy::Adaptive, 90_000, "opus".into());
        let check = store.check_mut("Old", &three);
        (check.failures, check.escalated) = (2, true);
        store.check_mut("Other", &three).failures = 1;
        let mut back: Store = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        assert_eq!(set(&back.teams[0]), (SessionPolicy::Adaptive, 90_000, "opus".into()));
        assert_eq!(back.checked, store.checked);
        // Kept with the task, and forgotten with it: another subject is another task.
        assert!(back.check("Old", &task("3", "Another task")).is_none());
        back.keep_tasks("Old", std::slice::from_ref(&three));
        assert!(back.check("Old", &three).unwrap().escalated);
        back.keep_tasks("Old", &[task("3", "Another task")]);
        assert!(back.check("Old", &three).is_none() && back.check("Other", &three).is_some());
    }

    #[test]
    fn members_without_a_model_use_the_lead_model() {
        let mut team = Team::new("T");
        team.lead_model = "opus".into();
        let mut own = Member::new("A", Role::Developer);
        own.model = "haiku".into();
        assert_eq!(team.model_of(&own), "haiku");
        assert_eq!(team.model_of(&Member::new("B", Role::Qa)), "opus");
        team.lead_model.clear();
        assert_eq!(team.model_of(&Member::new("B", Role::Qa)), "");
    }

    #[test]
    fn model_and_effort_go_member_then_role_then_lead() {
        let mut team = Team::new("T");
        team.lead_model = "opus".into();
        let mut role = TeamRole::new("QA", "");
        role.model = "sonnet".into();
        role.effort = "high".into();
        team.roles.push(role);
        let qa = Member::new("B", Role::Qa);
        assert_eq!((team.model_of(&qa), team.effort_of(&qa)), ("sonnet".into(), "high".into()));
        let mut own = qa.clone();
        own.model = "haiku".into();
        own.effort = "low".into();
        assert_eq!((team.model_of(&own), team.effort_of(&own)), ("haiku".into(), "low".into()));
        team.escalate_to = "sonnet".into();
        assert_eq!((team.runs_on(&own, false), team.runs_on(&own, true)), ("haiku".into(), "sonnet".into()));
        let dev = Member::new("A", Role::Developer);
        assert_eq!((team.model_of(&dev), team.effort_of(&dev)), ("opus".into(), String::new()));
        team.lead_effort = "max".into();
        assert_eq!(team.effort_of(&dev), "max");
    }

    #[test]
    fn roles_saved_before_model_and_effort_still_load() {
        let old = r#"{"name":"Old","enabled":true,"directory":"","rules":"","members":[],"roles":[{"name":"QA","prompt":"p"}]}"#;
        let team: Team = serde_json::from_str(old).unwrap();
        assert_eq!((team.roles[0].model.as_str(), team.roles[0].effort.as_str(), team.lead_effort.as_str()), ("", "", ""));
        assert_eq!(team.roles[0].mcp_servers, None);
    }

    #[test]
    fn stores_with_the_old_fresh_session_option_still_load() {
        let old = r#"{"teams":[{"name":"Old","enabled":true,"directory":"","rules":"","members":[],"roles":[
            {"name":"QA","prompt":"q","fresh_session":true},{"name":"Dev","prompt":"d","fresh_session":false}]}],
            "history":[{"team":"Old","agent":"Dev","id":"s1","started_at":5,"preview":"hi"},
            {"team":"Old","agent":"Dev","id":"s2","started_at":6,"preview":"","tasks":["3","4"]}]}"#;
        let mut store: Store = serde_json::from_str(old).unwrap();
        let roles = &store.teams[0].roles;
        assert_eq!((roles[0].name.as_str(), roles[0].prompt.as_str(), roles[1].prompt.as_str()), ("QA", "q", "d"));
        assert_eq!((store.history[0].id.as_str(), store.history[0].preview.as_str()), ("s1", "hi"));
        assert!(!serde_json::to_string(&store).unwrap().contains("fresh_session"));
        // Its completed tasks were saved by id: they are those that are completed on the list when it is first read.
        store = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        let four = Task { status: "pending".into(), ..task("4", "Four") };
        store.keep_tasks("Old", &[task("3", "Three"), four.clone()]);
        assert_eq!(store.task_session("Old", &task("3", "Three")).unwrap().id, "s2");
        assert!(store.task_session("Old", &four).is_none() && store.history[1].completed.len() == 1);
    }

    fn task(id: &str, subject: &str) -> Task {
        serde_json::from_value(serde_json::json!({ "id": id, "subject": subject, "status": "completed" })).unwrap()
    }

    #[test]
    fn records_which_session_completed_a_task() {
        let past = |team: &str, id: &str| PastSession { team: team.into(), agent: "Dev".into(), id: id.into(), started_at: 0, preview: String::new(), completed: Vec::new() };
        let mut store = Store { history: vec![past("T", "s1"), past("T", "s2"), past("U", "u1")], ..Store::default() };
        let three = task("3", "Fix login");
        let session = |store: &Store, team: &str, t: &Task| store.task_session(team, t).map(|h| h.id.clone());
        store.record_task("T", Some("s1"), &three);
        store.record_task("U", Some("u1"), &three);
        assert_eq!(session(&store, "T", &three).as_deref(), Some("s1"));
        assert_eq!(session(&store, "U", &three).as_deref(), Some("u1"));
        assert_eq!(session(&store, "T", &task("3", "Another task")), None, "a reused id is not the same task");
        // Completed again by a later session: that one is resumed next time.
        store.record_task("T", Some("s2"), &three);
        assert_eq!(session(&store, "T", &three).as_deref(), Some("s2"));
        assert!(store.history[0].completed.is_empty());
        let saved: Store = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        assert_eq!(session(&saved, "T", &three).as_deref(), Some("s2"));
        // Still on the list: kept. Gone from it, or its id now another task's: forgotten.
        store.keep_tasks("T", &[task("1", "x"), three.clone()]);
        assert!(session(&store, "T", &three).is_some());
        store.keep_tasks("T", &[task("3", "Another task")]);
        assert!(session(&store, "T", &three).is_none());
        assert!(session(&store, "U", &three).is_some());
        // Completed again, nobody knows by which session: the earlier one is not it.
        store.record_task("U", None, &three);
        assert!(session(&store, "U", &three).is_none());
    }

    fn field(key: &str, kind: FieldKind) -> ActionField {
        ActionField { label: key.to_uppercase(), key: key.into(), kind }
    }

    #[test]
    fn actions_render_their_fields_into_the_prompt() {
        let action = Action {
            name: "Fix".into(),
            prompt: "Fix issue {{issue}} on {{ branch }}. Tests: {{tests}}. Keep {{unknown}} and {{issue}}.".into(),
            fields: vec![field("issue", FieldKind::Text), field("branch", FieldKind::Text), field("tests", FieldKind::Checkbox)],
        };
        let values = ["#12 ".to_string(), "main".into(), "true".into()];
        assert_eq!(action.render(&values), "Fix issue #12 on main. Tests: true. Keep {{unknown}} and #12.");
        // Fields the prompt does not mention are listed after it.
        let mut extra = action.clone();
        extra.prompt = "Do it {{issue}}".into();
        extra.fields.push(field("notes", FieldKind::Multiline));
        let values = ["1".to_string(), "dev".into(), "false".into(), "line one\nline two".into()];
        assert_eq!(extra.render(&values), "Do it 1\n\nbranch: dev\ntests: false\nnotes: line one\nline two");
        // No fields, and an unclosed placeholder, are left as they are.
        let plain = Action { name: "P".into(), prompt: " Hello {{name ".into(), fields: Vec::new() };
        assert_eq!(plain.render(&[]), "Hello {{name");
        assert_eq!(FieldKind::Checkbox.initial_value(), "false");
    }

    #[test]
    fn actions_need_a_name_a_prompt_and_unique_keys() {
        let mut a = Action { name: " ".into(), prompt: "p".into(), fields: vec![field("a", FieldKind::Text)] };
        assert!(a.problem().is_some());
        a.name = "A".into();
        assert_eq!(a.problem(), None);
        a.fields.push(field(" a ", FieldKind::Checkbox));
        assert!(a.problem().unwrap().contains("Two fields"));
        a.fields[1].key = "".into();
        assert!(a.problem().unwrap().contains("Field 2"));
        a.fields[1].key = "{b}".into();
        assert!(a.problem().is_some());
        a.fields[1].key = "b".into();
        a.prompt = "  ".into();
        assert!(a.problem().is_some());
    }

    #[test]
    fn actions_round_trip_and_old_stores_load_without_them() {
        let old = r#"{"teams":[{"name":"Old","enabled":true,"directory":"","rules":"","members":[]}]}"#;
        let store: Store = serde_json::from_str(old).unwrap();
        assert!(store.teams[0].actions.is_empty());
        let mut team = Team::new("T");
        team.actions.push(Action {
            name: "Review".into(),
            prompt: "Review {{pr}}".into(),
            fields: vec![field("pr", FieldKind::Text), field("deep", FieldKind::Checkbox), field("notes", FieldKind::Multiline)],
        });
        let store = Store { teams: vec![team], ..Store::default() };
        let saved: Store = serde_json::from_str(&serde_json::to_string_pretty(&store).unwrap()).unwrap();
        assert_eq!(saved.teams[0].actions, store.teams[0].actions);
    }

    #[test]
    fn export_import_round_trip_suffixes_clashing_names() {
        let path = std::env::temp_dir().join(format!("cf-export-{}.json", std::process::id()));
        let mut team = Team::new("Foo");
        team.members.push(Member::new("Dev", Role::Developer));
        Store::export(&team, &path).unwrap();
        let mut store = Store { teams: vec![team, Team::new("Foo (2)")], ..Store::default() };
        let i = store.import(&path).unwrap();
        assert_eq!(store.teams[i].name, "Foo (3)");
        assert_eq!(store.teams[i].members[0].name, "Dev");
        assert_ne!(store.teams[i].id, store.teams[0].id);
        // An imported team keeps its setting, also when the app chose it where it was exported.
        for on in [false, true] {
            let mut team = Team::new("Bar");
            assert!(team.worktrees_auto);
            team.worktrees = on;
            Store::export(&team, &path).unwrap();
            let i = store.import(&path).unwrap();
            assert_eq!((store.teams[i].worktrees, store.teams[i].worktrees_auto), (on, false));
            store.teams.pop();
        }
        fs::write(&path, "{\"name\": 1}").unwrap();
        assert!(store.import(&path).is_err());
        assert_eq!(store.teams.len(), 3);
        fs::remove_file(path).unwrap();
    }
}
