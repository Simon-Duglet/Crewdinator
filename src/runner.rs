use crate::chat_log::Log;
use crate::handoff::{self, Asked, Attempt, Outcome, SendState};
use crate::worktree::Spot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::process::Child;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// Set on every agent the app starts, so the SessionStart hook does not add the lead prompt on top of the agent's own.
pub const AGENT_ENV: &str = "CREWDINATOR_AGENT";
/// Answered right away with the session's slash commands and models; the `init` event waits for the first turn.
pub const INITIALIZE: &str = r#"{"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}"#;
/// What agents started under the app's earlier names carry instead; their Xephyrs are still stopped.
#[cfg(unix)]
const LEGACY_AGENT_ENVS: [&[u8]; 2] = [b"CREWLOOM_AGENT=1", b"CLAUDE_FACTORY_AGENT=1"];

/// Serialized for the remote link, which streams a worker's conversations to the master.
/// `remote = "Self"` makes the derived code plain functions, which the impls below use for all but messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Entry {
    /// What the user typed in the app.
    User(String),
    /// A message from a teammate (`from`), or from some other session when the sender is unknown.
    Incoming { from: String, text: String },
    Assistant(String),
    Tool(String),
    Error(String),
    /// A SendMessage the agent made. What became of it is a later `Outcome`.
    #[serde(skip)]
    Send(Attempt),
    #[serde(skip)]
    Outcome(Outcome),
}

/// Messages travel as the tool line an older peer shows for them, with the rest beside it, which it ignores.
impl Serialize for Entry {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Entry::Send(a) => json!({ "kind": "tool", "data": a.summary(), "send": a }).serialize(to),
            Entry::Outcome(o) => json!({ "kind": "tool", "data": o.summary(), "outcome": o }).serialize(to),
            plain => Entry::serialize(plain, to),
        }
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(from)?;
        // One this version cannot read stays the tool line it also is.
        if let Ok(a) = Attempt::deserialize(&v["send"]) {
            return Ok(Entry::Send(a));
        }
        if let Ok(o) = Outcome::deserialize(&v["outcome"]) {
            return Ok(Entry::Outcome(o));
        }
        Entry::deserialize(v).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,
    Working,
    Idle,
    Exited,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Working => "working",
            Status::Idle => "idle",
            Status::Exited => "stopped",
        }
    }
}

/// Turns the nested-desktop grabs on or off for every agent; mirrors the store's setting.
pub static DESKTOP_PREVIEW: AtomicBool = AtomicBool::new(true);

/// Next X display to hand out as NESTED_DISPLAY; the nested-desktop MCP defaults to :100.
#[cfg(unix)]
static NEXT_DISPLAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);

/// A small RGBA snapshot of an agent's nested desktop.
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// How wide a preview is captured: as large as it is shown on hover, and sharp in the agent list on HiDPI.
#[cfg(unix)]
const THUMB_WIDTH: u32 = 320;

/// The session name of every process the app started, stopped ones included.
static NAMES: Mutex<BTreeMap<u32, String>> = Mutex::new(BTreeMap::new());

/// The name of our session behind an inbox socket (`uds:/…/<pid>.sock`), which is how a reply addresses its sender.
fn session_at(to: &str) -> Option<String> {
    let pid = to.strip_suffix(".sock")?.rsplit(crate::os::is_sep).next()?.parse().ok()?;
    NAMES.lock().unwrap().get(&pid).cloned()
}

#[derive(Default)]
struct Shared {
    /// Between the agent's start_desktop and stop_desktop calls.
    desktop: bool,
    thumbnail: Option<Arc<Thumbnail>>,
    entries: Log,
    /// How many of them are from before the agent was started.
    earlier: usize,
    status: Option<Status>,
    /// Messages this agent sent, and those Claude could not send, until the app routes them.
    outbox: (Vec<Attempt>, Vec<Attempt>),
    /// The messages the app asked this agent to send again.
    asked: Vec<Asked>,
    /// PushNotification messages this agent sent, until the app shows them.
    notifications: Vec<String>,
    /// Questions and permission requests waiting for the user's answer, oldest first.
    questions: Vec<Question>,
    /// Here rather than on Agent so the reader thread can answer permission requests.
    stdin: Option<Box<dyn Write + Send>>,
    /// Goes when the session ends, even while the agent keeps its seat.
    mcp_config: Option<crate::mcp::ConfigFile>,
    /// Slash commands (skills included) the session accepts, as (name, description).
    commands: Vec<(String, String)>,
    /// The models the session's Claude Code offers; empty until it says, and with `model_flag`.
    models: Vec<crate::models::Model>,
    /// Started with `--model`, which Claude Code adds to its list even when it does not know that model.
    model_flag: bool,
    /// Claude's id for this conversation, from the first event that carries it.
    session_id: Option<String>,
    /// Tasks (background Bash, subagents) started but not yet notified as finished; the agent is waiting on them.
    open_tasks: std::collections::HashMap<String, BackgroundTask>,
    /// When the session last wrote to stdout, or was last sent a message.
    last_event: Option<Instant>,
    /// Tool calls the model made that have no result yet; while one runs, silence is the tool, not the API.
    running_tools: std::collections::HashSet<String>,
    /// Automatic "continue" messages sent since the last turn that succeeded.
    retries: u32,
    /// When to send the next automatic "continue", after a turn cut off by a connection error.
    retry_at: Option<Instant>,
    /// The watchdog interrupted a stalled turn; the turn's end is then resumed like a connection error.
    interrupted: bool,
    /// Claude is in a turn: from its `init` to its `result`.
    in_turn: bool,
    /// The user paused it, and has not sent it a message since. Nothing else sets it going again.
    paused: bool,
    /// For its reports: see `Report`.
    launch: u32,
    /// The session it was started on, if not a new one.
    resume: Option<String>,
    /// The model of the last answer, subagents' aside.
    model: String,
    /// What the `result` events said the session used, until the ledger takes it.
    reports: Vec<Report>,
    /// The model answered since the last `result`, so tokens were used that no report has yet.
    unreported: bool,
    /// Subagents answered since the last `result`.
    subagents: bool,
    /// The tokens the model read for its last answer, subagents' aside: how full the session is.
    context: Option<u64>,
    /// Its TaskUpdate calls that have no result yet, by tool-use id.
    updating: Vec<(String, Value)>,
    /// The QA verdicts of those Claude carried out, until the planner takes them.
    verdicts: Vec<Verdict>,
    /// The ids of the tasks those completed, until the planner takes them.
    completed: Vec<String>,
    /// There is no session `resume`.
    missing: bool,
}

/// Background Bash, or a subagent.
struct BackgroundTask {
    /// It calls the model, as a shell command does not.
    subagent: bool,
    about: String,
    /// When Claude was asked to stop it, until the user is told that it did not.
    stopping: Option<Instant>,
}

impl BackgroundTask {
    /// The one a `task_started` event tells of.
    fn of(event: &Value) -> Self {
        let subagent = matches!(event["task_type"].as_str(), Some("local_agent" | "local_workflow"));
        Self { subagent, about: event["description"].as_str().unwrap_or("").into(), stopping: None }
    }
}

/// What an agent recorded of a task it checked, with `{"qa": "pass"}` or `{"qa": "fail"}` in the task's metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    /// The task's id.
    pub task: String,
    pub pass: bool,
}

impl Verdict {
    /// The one a TaskUpdate with that `input` records, if any.
    fn of(input: &Value) -> Option<Self> {
        let qa = input["metadata"]["qa"].as_str()?;
        let pass = qa.eq_ignore_ascii_case("pass");
        (pass || qa.eq_ignore_ascii_case("fail")).then_some(Self { task: input["taskId"].as_str()?.into(), pass })
    }
}

/// Whether the result `block` of a TaskUpdate says that it was carried out. Claude reports an unknown task without
/// `is_error`.
fn updated(event: &Value, block: &Value) -> bool {
    block["is_error"] != true && event["tool_use_result"]["success"] != false && !block["content"].to_string().contains("not found")
}

/// Numbers the processes the app starts.
static LAUNCHES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn next_launch() -> u32 {
    LAUNCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// What a `result` event says its session used.
#[derive(Clone, Debug)]
pub struct Report {
    pub session: String,
    /// The process it comes from: another one may count from somewhere else.
    pub launch: u32,
    /// That process resumed a session, so `total` may include what came before it.
    pub resumed: bool,
    pub model: String,
    /// Since the counters started; None when the event does not say.
    pub total: Option<Usage>,
    /// The turn that just ended, without its subagents and its cost.
    pub turn: Usage,
    /// The turn had subagents, so the counters grew by more than `turn`; Claude does not say by how much.
    pub subagents: bool,
}

/// Token counts and cost. Claude reports them cumulatively in every `result` event. On `--resume` they go on from
/// where the earlier process left them when it exited by itself or on SIGTERM; one that was killed left nothing, so
/// they go on from an even earlier one, or from zero. Only `ledger` can tell what a session used in all.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: f64,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Sums `modelUsage` over every model the session used (subagents can run on another model).
    fn from_result(event: &Value) -> Option<Self> {
        let models = event["modelUsage"].as_object()?;
        let mut u = Usage { cost_usd: event["total_cost_usd"].as_f64()?, ..Default::default() };
        for m in models.values() {
            let n = |k: &str| m[k].as_u64().unwrap_or(0);
            u.input += n("inputTokens");
            u.output += n("outputTokens");
            u.cache_read += n("cacheReadInputTokens");
            u.cache_write += n("cacheCreationInputTokens");
        }
        Some(u)
    }

    fn of_turn(event: &Value) -> Self {
        let n = |k: &str| event["usage"][k].as_u64().unwrap_or(0);
        Usage {
            input: n("input_tokens"),
            output: n("output_tokens"),
            cache_read: n("cache_read_input_tokens"),
            cache_write: n("cache_creation_input_tokens"),
            cost_usd: 0.0,
        }
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.cost_usd += o.cost_usd;
    }
}

/// Automatic "continue" messages in a row before the watchdog gives up and leaves the agent to the user.
const MAX_RETRIES: u32 = 3;
/// Wait after a connection error before resuming, so a VPN or route change can settle.
const RETRY_DELAY: Duration = Duration::from_secs(20);
/// A turn waiting on the model with no output this long is taken as a dead connection and interrupted.
/// Claude Code's own watchdog (see the env in `Agent::start`) normally catches it within a minute; this is the backstop.
const STALL: Duration = Duration::from_secs(10 * 60);
const INTERRUPT: &str = r#"{"type":"control_request","request_id":"interrupt","request":{"subtype":"interrupt"}}"#;
/// Claude ends a subagent at once. One it has not ended after this long goes on.
const STOP_LIMIT: Duration = Duration::from_secs(10);
/// Starts the id of a request to stop a task; that of the task follows.
const STOP_ID: &str = "stop-";
const RESUME_PROMPT: &str = "[Crewdinator] The connection to the API dropped and your last turn was cut off. Continue where you left off.";

/// A tool call that waits until the app answers its `can_use_tool` request: a question of the agent, or a call the
/// permission mode leaves to the user.
#[derive(Clone)]
pub struct Question {
    pub request_id: String,
    /// The tool that needs permission; None for AskUserQuestion.
    pub tool: Option<String>,
    /// The tool input. That of AskUserQuestion has `questions`, each with `question`, `header`, `options` (`label`,
    /// `description`) and `multiSelect`.
    pub input: Value,
    /// Asked by a subagent, which can go on in the background after the turn.
    subagent: bool,
    /// When it was asked.
    pub at: Instant,
    /// Not yet handed out by `Agent::questions`, so the app alerts the user once.
    pub new: bool,
}

pub struct Launch<'a> {
    pub name: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    /// `--effort`; empty = no flag.
    pub effort: &'a str,
    pub permission_mode: &'a str,
    pub system_prompt: String,
    /// Shared by every agent of the team, so the lead's tasks are the ones teammates update.
    pub task_list_id: &'a str,
    /// Continue this past session (`--resume`) instead of starting a new one.
    pub resume: Option<&'a str>,
    /// What limits the MCP servers (`mcp::launch_args`) or adds to them.
    pub mcp_args: crate::mcp::Args,
    /// The team's id, for `crewdinator secret get` (`secrets::TEAM_ENV`).
    pub team_id: &'a str,
}

/// One teammate: a long-lived `claude -p` session the app talks to over stream-json.
pub struct Agent {
    pid: u32,
    /// The session name it was started with.
    name: String,
    /// The folder it was started in.
    pub cwd: String,
    shared: Arc<Mutex<Shared>>,
    /// The agent's NESTED_DISPLAY, to stop a Xephyr that outlives the agent.
    #[cfg(unix)]
    display: String,
    /// Holds the agent's process tree; closing it kills the tree, which Windows also does when the app dies.
    /// Never read: it is kept only for its Drop, which stops the agent.
    #[cfg(windows)]
    _job: Job,
    /// Has no process behind it, only a made-up pid: one that did not start, or a test's.
    fake: bool,
    /// Started on the team's stronger model instead of its own.
    pub raised: bool,
    /// The task it was given last, and what it was told of it.
    pub given: Option<(String, String)>,
    /// The folder it was started in for a task; None = the team folder.
    pub spot: Option<Spot>,
    /// The team used worktrees when it was started: its prompt says how that works.
    pub worktrees: bool,
}

impl Agent {
    pub fn start(launch: Launch, repaint: impl Fn() + Send + Clone + 'static) -> std::io::Result<Self> {
        #[cfg(unix)]
        let display = free_display();
        // Windows: resolves to claude.exe (the native install). An npm install's claude.cmd cannot take the
        // multi-line system prompt as an argument, so it is not tried.
        let mut cmd = crate::os::command("claude");
        cmd.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
            .args(["--name", launch.name])
            .args(["--permission-mode", launch.permission_mode])
            // Questions and permission prompts come to the app over stdio, for the user to answer (see `apply`).
            .args(["--permission-prompts", "host", "--permission-prompt-tool", "stdio"])
            // Teammates must receive each other's messages whatever the permission modes are.
            .args(["--settings", r#"{"crossSessionInbound":"accept"}"#])
            .args(["--append-system-prompt", &launch.system_prompt])
            .env(AGENT_ENV, "1")
            .env(crate::secrets::TEAM_ENV, launch.team_id)
            .env("CLAUDE_CODE_TASK_LIST_ID", launch.task_list_id)
            // Task tools are only on by default for some models.
            .env("CLAUDE_CODE_ENABLE_TODO_TOOLS", "1")
            // A VPN or route change silently kills open API streams. Claude Code drops a stream after this long
            // without bytes (180 s by default) and retries it; the API sends pings, so a live stream is never idle that long.
            .env("CLAUDE_BYTE_STREAM_IDLE_TIMEOUT_MS", "60000")
            // Same for a request that never gets its response headers.
            .env("CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS", "60000")
            .current_dir(launch.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.env("NESTED_DISPLAY", &display);
        if let Some(id) = launch.resume {
            cmd.args(["--resume", id]);
        }
        if !launch.model.trim().is_empty() {
            cmd.args(["--model", launch.model.trim()]);
        }
        if !launch.effort.trim().is_empty() {
            cmd.args(["--effort", launch.effort.trim()]);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group, so stopping the agent reaches its MCP servers and tool processes too.
            cmd.process_group(0);
            // SAFETY: prctl is async-signal-safe. The session dies with the app even if the app crashes.
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }
        #[cfg(test)]
        if STARTED.with_borrow_mut(|s| s.as_mut().map(|s| s.push(cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()))).is_some() {
            let mut agent = Self::fake(u32::MAX - next_launch(), launch.name);
            agent.cwd = launch.cwd.into();
            return Ok(match launch.resume {
                Some(id) => agent.resuming(id),
                None => agent,
            });
        }
        let (mcp_flags, mcp_config) = launch.mcp_args.write(&crate::mcp::config_dir())?;
        cmd.args(mcp_flags);
        let mut child = cmd.spawn()?;
        NAMES.lock().unwrap().insert(child.id(), launch.name.into());
        #[cfg(unix)]
        record(child.id(), &display);
        #[cfg(windows)]
        let job = Job::adopt(&child);
        let resume = launch.resume.map(String::from);
        // A resumed session keeps its id.
        let shared = Shared { status: Some(Status::Starting), launch: next_launch(), session_id: resume.clone(), resume, model_flag: !launch.model.trim().is_empty(), mcp_config, ..Default::default() };
        let shared = Arc::new(Mutex::new(shared));

        let stdout = child.stdout.take().expect("piped stdout");
        let (s, r) = (shared.clone(), repaint.clone());
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str::<Value>(&line) {
                    let mut s = s.lock().unwrap();
                    s.last_event = Some(Instant::now());
                    apply(&mut s, &event);
                    drop(s);
                    r();
                }
            }
            ended(&mut s.lock().unwrap());
            r();
        });

        #[cfg(unix)]
        {
            let weak = Arc::downgrade(&shared);
            let d = display.clone();
            thread::spawn(move || grab_loop(weak, d));
        }
        let weak = Arc::downgrade(&shared);
        let r = repaint.clone();
        thread::spawn(move || watchdog(weak, r));

        let stderr = child.stderr.take().expect("piped stderr");
        let s = shared.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    s.lock().unwrap().error(line);
                    repaint();
                }
            }
        });

        let mut stdin = child.stdin.take();
        if let Some(w) = stdin.as_mut() {
            let _ = writeln!(w, "{INITIALIZE}").and_then(|_| w.flush());
        }
        shared.lock().unwrap().stdin = stdin.map(|w| Box::new(w) as _);
        Ok(Self {
            pid: child.id(),
            name: launch.name.into(),
            cwd: launch.cwd.into(),
            shared,
            #[cfg(unix)]
            display,
            #[cfg(windows)]
            _job: job,
            fake: false,
            raised: false,
            given: None,
            spot: None,
            worktrees: false,
        })
    }

    /// The seat of one that could not be started on `resume`, or on a new session: it keeps the chat, and can be
    /// started again.
    pub fn failed(name: &str, resume: Option<String>) -> Self {
        let launch = next_launch();
        let shared = Shared { status: Some(Status::Exited), launch, session_id: resume.clone(), resume, ..Default::default() };
        // Above any real pid, and another one each time, as for a process.
        Self::unreal(u32::MAX - launch, name, shared)
    }

    fn unreal(pid: u32, name: &str, shared: Shared) -> Self {
        Self {
            pid,
            name: name.into(),
            cwd: String::new(),
            shared: Arc::new(Mutex::new(shared)),
            #[cfg(unix)]
            display: String::new(),
            #[cfg(windows)]
            _job: Job(0),
            fake: true,
            raised: false,
            given: None,
            spot: None,
            worktrees: false,
        }
    }

    /// Sends it a message, which also ends a pause. False when it is not running.
    pub fn send(&mut self, text: &str, files: &[std::path::PathBuf]) -> bool {
        let (text, content) = crate::attach::message(text, files);
        let line = json!({ "type": "user", "message": { "role": "user", "content": content } }).to_string();
        let mut shared = self.shared.lock().unwrap();
        let sent = shared.write(&line);
        if sent {
            shared.entries.push(Entry::User(text));
            shared.status = Some(Status::Working);
            shared.last_event = Some(Instant::now());
            shared.retry_at = None;
            shared.paused = false;
        } else {
            shared.entries.push(Entry::Error("The session is not running; message not sent.".into()));
        }
        sent
    }

    /// Whether there is something to pause: a turn, background work, a question, or another try after a lost connection.
    pub fn can_pause(&self) -> bool {
        self.shared.lock().unwrap().can_pause()
    }

    /// Interrupts what it does, for the user, and stops its subagents; shell commands in the background go on. The session
    /// stays, and waits for a message from the user.
    pub fn pause(&self) {
        let mut shared = self.shared.lock().unwrap();
        if !shared.can_pause() {
            return;
        }
        (shared.paused, shared.interrupted, shared.retry_at) = (true, false, None);
        // Claude takes them back too, but only once it gets to it.
        shared.questions.clear();
        // Before its `init`, a turn would be lost with the message that starts it: `apply` interrupts it then.
        if shared.in_turn {
            shared.write(INTERRUPT);
        }
        shared.entries.push(Entry::Tool("You paused this agent.".into()));
        shared.stop_subagents();
    }

    pub fn paused(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        shared.paused && shared.status != Some(Status::Exited)
    }

    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().status()
    }

    /// Reads the conversation so far. `read` must not call the agent: its state is locked meanwhile.
    pub fn log<R>(&self, read: impl FnOnce(&Log) -> R) -> R {
        read(&self.shared.lock().unwrap().entries)
    }

    /// The latest snapshot of the agent's nested desktop, while it has one and the grab works.
    pub fn thumbnail(&self) -> Option<Arc<Thumbnail>> {
        self.shared.lock().unwrap().thumbnail.clone()
    }

    /// Takes what Claude reported of the session's usage since the last call, and tells whether it used tokens that no
    /// report has yet: lost to the app if it ends now. Both at once, since a report can come in at any time.
    pub fn take_reports(&self) -> (Vec<Report>, bool) {
        let mut shared = self.shared.lock().unwrap();
        (std::mem::take(&mut shared.reports), shared.unreported)
    }

    /// The number of its process, and whether that resumed a session, as in its reports.
    pub fn launch(&self) -> (u32, bool) {
        let shared = self.shared.lock().unwrap();
        (shared.launch, shared.resume.is_some())
    }

    /// How many tokens its session holds, as of the model's last answer; None before the first.
    pub fn context(&self) -> Option<u64> {
        self.shared.lock().unwrap().context
    }

    /// The model that last answered; empty before the first answer.
    pub fn model(&self) -> String {
        self.shared.lock().unwrap().model.clone()
    }

    /// The session to resume to go on where it is; None while it is a new one the model has not answered in, and when
    /// Claude does not find it.
    pub fn conversation(&self) -> Option<String> {
        let shared = self.shared.lock().unwrap();
        shared.session_id.clone().filter(|_| shared.context.is_some() || !shared.missing && shared.session_id == shared.resume)
    }

    /// It stopped because there is no session as the one it was to resume.
    pub fn missing(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        shared.missing && shared.status == Some(Status::Exited)
    }

    /// Takes the ids of the tasks it marked completed itself since the last call.
    pub fn take_completed(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.lock().unwrap().completed)
    }

    /// Takes the QA verdicts it recorded since the last call.
    pub fn take_verdicts(&self) -> Vec<Verdict> {
        std::mem::take(&mut self.shared.lock().unwrap().verdicts)
    }

    pub fn session_id(&self) -> Option<String> {
        self.shared.lock().unwrap().session_id.clone()
    }

    /// The first message of the session the agent was started on, typed or from a teammate, as (from, text); `from` is None
    /// for the user. None on a resumed session, which had it before.
    pub fn first_message(&self) -> Option<(Option<String>, String)> {
        let shared = self.shared.lock().unwrap();
        shared.entries.iter().skip(shared.earlier).filter(|_| shared.resume.is_none()).find_map(|e| match e {
            Entry::User(t) => Some((None, t.clone())),
            Entry::Incoming { from, text } => Some((Some(from.clone()), text.clone())),
            _ => None,
        })
    }

    /// Puts a resumed session's earlier conversation above what the agent says from now on.
    pub fn preload(&self, mut earlier: Log) {
        handoff::unconfirm(&mut earlier, SESSION_ENDED);
        let mut shared = self.shared.lock().unwrap();
        shared.earlier += earlier.len();
        let later = std::mem::take(&mut shared.entries);
        shared.entries = earlier.followed_by(later);
    }

    pub fn commands(&self) -> Vec<(String, String)> {
        self.shared.lock().unwrap().commands.clone()
    }

    pub fn models(&self) -> Vec<crate::models::Model> {
        self.shared.lock().unwrap().models.clone()
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether Claude lists the session under its name, which is when teammates can message it.
    pub fn registered(&self) -> bool {
        let sessions = dirs::home_dir().map(|h| h.join(".claude/sessions"));
        self.status() != Status::Exited && sessions.is_some_and(|dir| registered_in(&dir, self.pid, &self.name))
    }

    /// Takes the messages to teammates Claude reported as sent since the last call, and those it could not send.
    pub fn take_outbox(&self) -> (Vec<Attempt>, Vec<Attempt>) {
        std::mem::take(&mut self.shared.lock().unwrap().outbox)
    }

    /// `handoff::unsent` of this agent's log.
    pub fn unsent(&self) -> Vec<Attempt> {
        handoff::unsent(&self.shared.lock().unwrap().entries)
    }

    /// Sends `text`, which asks for the attempt `id` to be sent again to `to`.
    pub fn ask_again(&mut self, id: &str, to: &str, text: &str) {
        {
            let mut shared = self.shared.lock().unwrap();
            // Each request can take a turn, after the one under way and those asked before.
            let before = shared.asked.iter().map(|q| q.turns).max().unwrap_or((shared.status == Some(Status::Working)) as u8);
            shared.asked.push(Asked { id: id.into(), to: to.into(), turns: before.saturating_add(1) });
        }
        self.send(text, &[]);
    }

    /// The ids of the attempts this agent was asked to send again and has not yet.
    pub fn asked(&self) -> Vec<String> {
        self.shared.lock().unwrap().asked.iter().map(|q| q.id.clone()).collect()
    }

    /// Adds a line from the app to the chat.
    pub fn note(&self, text: String) {
        self.shared.lock().unwrap().entries.push(Entry::Tool(text));
    }

    /// Takes the PushNotification messages this agent sent since the last call.
    pub fn take_notifications(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.lock().unwrap().notifications)
    }

    /// The questions and permission requests waiting for the user; each comes back with `new` set exactly once.
    pub fn questions(&self) -> Vec<Question> {
        let mut shared = self.shared.lock().unwrap();
        let out = shared.questions.clone();
        shared.questions.iter_mut().for_each(|q| q.new = false);
        out
    }

    /// Done with its turn, not waiting on a background task or on the user, and no message of it under way: safe to
    /// restart. Not one the user paused: that is for the user to set going, or to restart.
    pub fn at_rest(&self) -> bool {
        self.busy().is_none() && !self.paused()
    }

    /// What it must not be interrupted in; None when it is at rest.
    pub fn busy(&self) -> Option<&'static str> {
        let shared = self.shared.lock().unwrap();
        match shared.status() {
            Status::Starting => Some("It is starting."),
            Status::Exited => Some("It is stopped."),
            Status::Working if shared.status == Some(Status::Idle) => Some("It has work running in the background."),
            Status::Working => Some("It is in the middle of a turn."),
            Status::Idle if !shared.questions.is_empty() => Some("It waits for your answer."),
            Status::Idle if shared.retry_at.is_some() => Some("It is about to try again after a connection error."),
            Status::Idle => {
                let routed = shared.outbox.0.is_empty() && shared.outbox.1.is_empty();
                let sending = !routed || handoff::Sends::of(shared.entries.iter()).pending().next().is_some();
                sending.then_some("A message of it is under way.")
            }
        }
    }

    /// Answers a pending question; `answers` maps each question's text to the chosen label(s) or the user's own text.
    pub fn answer(&self, request_id: &str, answers: serde_json::Map<String, Value>) {
        let mut shared = self.shared.lock().unwrap();
        let Some(i) = shared.questions.iter().position(|q| q.request_id == request_id) else { return };
        let mut input = shared.questions.remove(i).input;
        let shown: Vec<String> = answers.iter().map(|(q, a)| format!("{q} → {}", a.as_str().unwrap_or(""))).collect();
        input["answers"] = Value::Object(answers);
        shared.reply(request_id, json!({ "behavior": "allow", "updatedInput": input }));
        shared.entries.push(Entry::User(shown.join("\n")));
    }

    /// Allows or denies the call of a pending permission request, and only that one.
    pub fn permit(&self, request_id: &str, allow: bool) {
        let mut shared = self.shared.lock().unwrap();
        let Some(i) = shared.questions.iter().position(|q| q.request_id == request_id) else { return };
        let Question { tool, input, .. } = shared.questions.remove(i);
        let call = tool_summary(&json!({ "name": tool, "input": input }));
        let response = if allow { json!({ "behavior": "allow", "updatedInput": input }) } else { json!({ "behavior": "deny", "message": "The user denied this." }) };
        shared.reply(request_id, response);
        shared.entries.push(Entry::Tool(format!("You {} {call}", if allow { "allowed" } else { "denied" })));
    }

    /// Shows a teammate's message in this agent's chat: the stream never echoes messages received from other sessions.
    pub fn note_incoming(&self, from: &str, text: &str) {
        self.shared.lock().unwrap().entries.push(Entry::Incoming { from: from.into(), text: text.into() });
    }
}

#[cfg(test)]
thread_local! {
    /// Once a test sets it, `Agent::start` starts nothing on that thread: it puts the arguments here and gives a `fake`.
    pub static STARTED: std::cell::RefCell<Option<Vec<Vec<String>>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl Agent {
    /// An agent without a process, for tests: `replay` stands in for what `claude` prints.
    pub fn fake(pid: u32, name: &str) -> Self {
        let shared = Shared { status: Some(Status::Idle), stdin: Some(Box::new(std::io::sink())), launch: next_launch(), ..Default::default() };
        NAMES.lock().unwrap().insert(pid, name.into());
        Self::unreal(pid, name, shared)
    }

    /// As one started with `--resume`.
    pub fn resuming(self, session: &str) -> Self {
        {
            let mut shared = self.shared.lock().unwrap();
            (shared.session_id, shared.resume) = (Some(session.into()), Some(session.into()));
        }
        self
    }

    /// Takes one line of the session's output; None is its end.
    pub fn replay(&self, line: Option<&str>) {
        let mut shared = self.shared.lock().unwrap();
        match line {
            Some(line) => apply(&mut shared, &serde_json::from_str(line).unwrap()),
            None => ended(&mut shared),
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.stdin.take();
            shared.mcp_config.take();
        }
        if self.fake {
            return;
        }
        #[cfg(unix)]
        {
            // TERM the whole group now; the grace period and the KILL run off the UI thread.
            let (pid, display) = (self.pid, std::mem::take(&mut self.display));
            signal_group(pid, libc::SIGTERM);
            thread::spawn(move || {
                stop_group(pid, &display);
                unrecord(pid);
            });
        }
        // Windows: `_job` stops the agent when it drops, right after this.
    }
}

/// Whether `dir`, Claude's session registry, has process `pid` as a session called `name` that can be messaged.
fn registered_in(dir: &std::path::Path, pid: u32, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(format!("{pid}.json"))) else { return false };
    let Ok(session) = serde_json::from_str::<Value>(&text) else { return false };
    let socket = session["messagingSocketPath"].as_str();
    session["name"] == name && (cfg!(windows) || socket.is_some_and(|s| std::path::Path::new(s).exists()))
}

/// A Job Object that kills every process in it when its last handle closes: on `stop`, or when the app exits or
/// crashes. Children of a process in the job join it too, so it covers the agent's MCP servers and tools.
#[cfg(windows)]
struct Job(isize);

#[cfg(windows)]
impl Job {
    fn adopt(child: &Child) -> Job {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: plain Win32 calls on a handle we own and the child's live process handle.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Job(0);
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = std::mem::size_of_val(&info) as u32;
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const info).cast(), size);
            // shortcut: a process the agent starts before this line escapes the job; claude spawns nothing that early.
            AssignProcessToJobObject(job, child.as_raw_handle());
            Job(job as isize)
        }
    }

    /// Gives the agent about 1 s to exit after its stdin closed, then kills what is left, off the UI thread.
    fn stop(&mut self) {
        use windows_sys::Win32::{Foundation::CloseHandle, System::JobObjects::*};
        let job = std::mem::take(&mut self.0);
        if job == 0 {
            return;
        }
        thread::spawn(move || {
            let handle = job as windows_sys::Win32::Foundation::HANDLE;
            for _ in 0..20 {
                // SAFETY: we own the handle until CloseHandle below; info is plain data of the queried size.
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
                let size = std::mem::size_of_val(&info) as u32;
                let ok = unsafe {
                    QueryInformationJobObject(handle, JobObjectBasicAccountingInformation, (&raw mut info).cast(), size, std::ptr::null_mut())
                };
                if ok == 0 || info.ActiveProcesses == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            // SAFETY: as above. Closing the last handle would kill the job anyway; terminating first is explicit.
            unsafe {
                TerminateJobObject(handle, 1);
                CloseHandle(handle);
            }
        });
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One agent the app started, in ~/.crewdinator/running.json: its process group and the leader's start time.
#[cfg(unix)]
#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    pgid: u32,
    start: u64,
    display: String,
}

/// Serializes read-modify-write of running.json between the UI and the stop threads.
#[cfg(unix)]
static RUNNING_LOCK: Mutex<()> = Mutex::new(());

#[cfg(unix)]
fn running_path() -> std::path::PathBuf {
    crate::team::data_dir().join("running.json")
}

#[cfg(unix)]
fn edit_running(f: impl FnOnce(&mut Vec<Record>)) {
    let _guard = RUNNING_LOCK.lock().unwrap();
    let path = running_path();
    let mut records: Vec<Record> = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    f(&mut records);
    let _ = std::fs::create_dir_all(crate::team::data_dir());
    let _ = std::fs::write(&path, serde_json::to_string(&records).unwrap_or_default());
}

#[cfg(unix)]
fn record(pgid: u32, display: &str) {
    let Some(start) = start_time(pgid) else { return };
    edit_running(|r| r.push(Record { pgid, start, display: display.into() }));
}

#[cfg(unix)]
fn unrecord(pgid: u32) {
    edit_running(|r| r.retain(|x| x.pgid != pgid));
}

/// Stops what a crashed or killed app left behind. On Windows the job objects already did.
#[cfg(windows)]
pub fn reap_leftovers() {}

/// Stops what a crashed or killed app left behind. A group is only touched if its leader still has the start
/// time recorded for it, so a reused PID is never killed.
#[cfg(unix)]
pub fn reap_leftovers() {
    let mut records = Vec::new();
    edit_running(|r| records = std::mem::take(r));
    let handles: Vec<_> = records
        .into_iter()
        .map(|r| {
            thread::spawn(move || {
                if start_time(r.pgid) == Some(r.start) {
                    signal_group(r.pgid, libc::SIGTERM);
                    stop_group(r.pgid, &r.display);
                } else {
                    stop_xephyr(&r.display);
                }
            })
        })
        .collect();
    handles.into_iter().for_each(|h| drop(h.join()));
}

/// The leader's start time in clock ticks since boot (field 22 of /proc/<pid>/stat).
#[cfg(unix)]
fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses: fields are counted after the last ')'.
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: i32) {
    // SAFETY: plain syscall. A negative pid targets the whole group and nothing outside it.
    unsafe { libc::kill(-(pgid as i32), signal) };
}

/// After a TERM: gives the group about 1 s to exit, KILLs what is left, reaps the leader, then stops a Xephyr
/// that escaped the group on the agent's display.
#[cfg(unix)]
fn stop_group(pgid: u32, display: &str) {
    for _ in 0..20 {
        // SAFETY: plain syscalls. WNOHANG reaps the leader if it is our child and has exited; kill 0 only probes.
        unsafe { libc::waitpid(pgid as i32, std::ptr::null_mut(), libc::WNOHANG) };
        if unsafe { libc::kill(-(pgid as i32), 0) } != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    signal_group(pgid, libc::SIGKILL);
    // SAFETY: as above; fails harmlessly when the leader is not our child (crash recovery).
    unsafe { libc::waitpid(pgid as i32, std::ptr::null_mut(), 0) };
    stop_xephyr(display);
}

/// TERMs a Xephyr serving `display` that one of the app's agents started (it carries AGENT_ENV in its environment).
#[cfg(unix)]
fn stop_xephyr(display: &str) {
    let Ok(procs) = std::fs::read_dir("/proc") else { return };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let Ok(cmdline) = std::fs::read(p.path().join("cmdline")) else { continue };
        let mut args = cmdline.split(|b| *b == 0).map(String::from_utf8_lossy);
        let is_xephyr = args.next().is_some_and(|a| a.rsplit('/').next() == Some("Xephyr"));
        if !is_xephyr || !args.any(|a| a == display) {
            continue;
        }
        let ours = std::fs::read(p.path().join("environ"))
            .is_ok_and(|e| e.split(|b| *b == 0).any(|v| v == format!("{AGENT_ENV}=1").as_bytes() || LEGACY_AGENT_ENVS.contains(&v)));
        if ours {
            // SAFETY: plain syscall on a process we identified above.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

impl Shared {
    /// An idle agent still waiting on a background task counts as working.
    fn status(&self) -> Status {
        match self.status {
            Some(Status::Idle) if !self.open_tasks.is_empty() => Status::Working,
            s => s.unwrap_or(Status::Starting),
        }
    }

    fn can_pause(&self) -> bool {
        let idle = self.status() == Status::Idle && self.questions.is_empty() && self.retry_at.is_none();
        !self.paused && !idle && !matches!(self.status(), Status::Starting | Status::Exited)
    }

    /// Asks Claude to stop the subagents that it was not asked to stop before.
    fn stop_subagents(&mut self) {
        let mut ids = Vec::new();
        for (id, task) in self.open_tasks.iter_mut().filter(|(_, t)| t.subagent && t.stopping.is_none()) {
            task.stopping = Some(Instant::now());
            ids.push(id.clone());
        }
        for id in ids {
            let line = json!({ "type": "control_request", "request_id": format!("{STOP_ID}{id}"), "request": { "subtype": "stop_task", "task_id": id } });
            self.write(&line.to_string());
        }
    }

    /// Tells the user of the subagents that go on although Claude was asked to stop them: those `failed` picks, by id and
    /// by when it was asked.
    fn not_stopped(&mut self, failed: impl Fn(&str, Instant) -> bool) -> bool {
        let mut left = Vec::new();
        for (id, task) in &mut self.open_tasks {
            if task.stopping.is_some_and(|t| failed(id, t)) {
                task.stopping = None;
                left.push(format!("This subagent was not stopped and may still be working: {}. Stop the team to end it.", task.about));
            }
        }
        let any = !left.is_empty();
        self.entries.extend(left.into_iter().map(Entry::Error));
        any
    }

    /// Adds an error to the chat, unless it is there already: Claude can both print a reason and answer with it.
    fn error(&mut self, text: String) {
        self.missing |= self.resume.is_some() && text.starts_with("No conversation found with session ID");
        let entry = Entry::Error(text);
        let shown = self.entries.last(5).iter().rev().take_while(|e| matches!(***e, Entry::Error(_))).any(|e| **e == entry);
        if !shown {
            self.entries.push(entry);
        }
    }

    /// Writes one stream-json line to the session; false when it is not running.
    fn write(&mut self, line: &str) -> bool {
        self.stdin.as_mut().is_some_and(|w| writeln!(w, "{line}").and_then(|_| w.flush()).is_ok())
    }

    fn reply(&mut self, request_id: &str, response: Value) {
        let line = json!({ "type": "control_response",
            "response": { "subtype": "success", "request_id": request_id, "response": response } });
        self.write(&line.to_string());
        // The wait was for the user, not for the API.
        self.last_event = Some(Instant::now());
    }

    /// Its turn has waited on the model with no output for `STALL`.
    fn stalled(&self, now: Instant) -> bool {
        self.status == Some(Status::Working)
            && !self.interrupted
            && self.running_tools.is_empty()
            && self.questions.is_empty()
            && self.last_event.is_some_and(|t| now.saturating_duration_since(t) > STALL)
    }
}

const SESSION_ENDED: &str = "The session ended before Claude said whether it was sent.";

/// The session's output closed: nothing more comes from it.
fn ended(shared: &mut Shared) {
    shared.status = Some(Status::Exited);
    shared.mcp_config = None;
    shared.desktop = false;
    shared.questions.clear();
    handoff::unconfirm(&mut shared.entries, SESSION_ENDED);
}

fn apply(shared: &mut Shared, event: &Value) {
    // The first event (startup hooks, title) means the process is up; `init` itself only comes with a turn.
    if shared.status == Some(Status::Starting) {
        shared.status = Some(Status::Idle);
    }
    if let Some(id) = event["session_id"].as_str()
        && shared.session_id.as_deref() != Some(id)
    {
        shared.session_id = Some(id.into());
        shared.context = None;
    }
    match (event["type"].as_str(), event["subtype"].as_str()) {
        (Some("command_lifecycle"), _) => match event["state"].as_str() {
            Some("started") => {
                shared.status = Some(Status::Working);
                // Something else (a teammate's message) started a turn: no need to resume the cut-off one.
                shared.retry_at = None;
            }
            Some("completed") => shared.status = Some(Status::Idle),
            _ => {}
        },
        (Some("assistant"), _) => {
            // Claude's own error messages carry the model "<synthetic>".
            if let Some(model) = event["message"]["model"].as_str().filter(|m| !m.starts_with('<')) {
                shared.unreported = true;
                if event["parent_tool_use_id"].is_null() {
                    shared.model = model.into();
                    let n = |k: &str| event["message"]["usage"][k].as_u64();
                    if let Some(input) = n("input_tokens") {
                        shared.context = Some(input + n("cache_read_input_tokens").unwrap_or(0) + n("cache_creation_input_tokens").unwrap_or(0));
                    }
                } else {
                    shared.subagents = true;
                }
            }
            for block in event["message"]["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("text") => shared.entries.push(Entry::Assistant(block["text"].as_str().unwrap_or("").into())),
                    Some("tool_use") => {
                        if let Some(id) = block["id"].as_str() {
                            shared.running_tools.insert(id.into());
                            if block["name"] == "TaskUpdate" {
                                shared.updating.push((id.into(), block["input"].clone()));
                            }
                        }
                        match Attempt::of(shared.session_id.as_deref().unwrap_or(""), block) {
                            Some(mut attempt) => {
                                attempt.to = session_at(&attempt.to).unwrap_or(attempt.to);
                                handoff::add(&mut shared.entries, attempt, &mut shared.asked);
                            }
                            None => shared.entries.push(Entry::Tool(tool_summary(block))),
                        }
                        match block["name"].as_str() {
                            Some("mcp__nested-desktop__start_desktop") => shared.desktop = true,
                            Some("mcp__nested-desktop__stop_desktop") => shared.desktop = false,
                            _ => {}
                        }
                        if let (Some("PushNotification"), Some(text)) = (block["name"].as_str(), block["input"]["message"].as_str()) {
                            shared.notifications.push(text.into());
                        }
                    }
                    _ => {}
                }
            }
        }
        // Without --replay-user-messages a user event carrying text is something we did not type: a teammate's message.
        (Some("user"), _) => match &event["message"]["content"] {
            Value::String(text) => shared.entries.push(Entry::Incoming { from: "another session".into(), text: text.clone() }),
            Value::Array(blocks) => {
                for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    shared.running_tools.remove(b["tool_use_id"].as_str().unwrap_or(""));
                    // Taken out whatever the result is: one seen twice records nothing twice.
                    let calls: Vec<_> = shared.updating.extract_if(.., |(id, _)| b["tool_use_id"] == **id).filter(|_| updated(event, b)).map(|(_, input)| input).collect();
                    shared.verdicts.extend(calls.iter().filter_map(Verdict::of));
                    shared.completed.extend(calls.iter().filter(|i| i["status"] == "completed").filter_map(|i| i["taskId"].as_str().map(String::from)));
                }
                for (attempt, state) in handoff::settle(&mut shared.entries, shared.session_id.as_deref().unwrap_or(""), event) {
                    match state {
                        SendState::Sent => shared.outbox.0.push(attempt),
                        SendState::Failed => shared.outbox.1.push(attempt),
                        SendState::Unconfirmed => {}
                    }
                }
                for b in blocks.iter().filter(|b| b["type"] == "text") {
                    let text = b["text"].as_str().unwrap_or("");
                    // Claude's own note that a turn or a subagent was cut off; nobody sent it.
                    if !matches!(text.trim(), "[Request interrupted by user]" | "[Request interrupted by user for tool use]") {
                        shared.entries.push(Entry::Incoming { from: "another session".into(), text: text.into() });
                    }
                }
            }
            _ => {}
        },
        (Some("control_request"), _) if event["request"]["subtype"] == "can_use_tool" => {
            let request = &event["request"];
            shared.questions.push(Question {
                request_id: event["request_id"].as_str().unwrap_or("").into(),
                tool: Some(request["tool_name"].as_str().unwrap_or("a tool")).filter(|t| *t != "AskUserQuestion").map(String::from),
                input: request["input"].clone(),
                subagent: request["agent_id"].is_string(),
                at: Instant::now(),
                new: true,
            });
        }
        (Some("control_cancel_request"), _) => shared.questions.retain(|q| q.request_id != event["request_id"].as_str().unwrap_or("")),
        (Some("control_response"), _) => {
            // Its success says nothing: Claude gives that for a task it does not know too.
            if event["response"]["subtype"] == "error"
                && let Some(stop) = event["response"]["request_id"].as_str().and_then(|r| r.strip_prefix(STOP_ID))
            {
                shared.not_stopped(|id, _| id == stop);
            }
            if let Some(commands) = event["response"]["response"]["commands"].as_array() {
                shared.commands = commands
                    .iter()
                    .filter_map(|c| Some((c["name"].as_str()?.into(), c["description"].as_str().unwrap_or("").into())))
                    .collect();
            }
            if !shared.model_flag && let Some(models) = crate::models::listed(event) {
                shared.models = models;
            }
        }
        // Every turn starts with it, also one that a teammate's message, a queued one or a finished background task starts.
        (Some("system"), Some("init")) => {
            (shared.status, shared.in_turn) = (Some(Status::Working), true);
            // What started it is in the conversation by now, for when the user sends a message.
            if shared.paused {
                shared.write(INTERRUPT);
            }
        }
        (Some("system"), Some("task_started")) => {
            if let Some(id) = event["task_id"].as_str() {
                shared.open_tasks.insert(id.into(), BackgroundTask::of(event));
                // Its start was under way when the user paused the agent.
                if shared.paused {
                    shared.stop_subagents();
                }
            }
        }
        (Some("system"), Some("task_notification")) => {
            if let Some(task) = event["task_id"].as_str().and_then(|id| shared.open_tasks.remove(id))
                && task.stopping.is_some()
                && event["status"] == "stopped"
            {
                shared.entries.push(Entry::Tool(format!("Subagent stopped: {}", task.about)));
            }
        }
        (Some("result"), _) => {
            let subagents = std::mem::take(&mut shared.subagents);
            shared.reports.push(Report {
                session: shared.session_id.clone().unwrap_or_default(),
                launch: shared.launch,
                resumed: shared.resume.is_some(),
                model: shared.model.clone(),
                total: Usage::from_result(event),
                turn: Usage::of_turn(event),
                subagents,
            });
            shared.unreported = false;
            (shared.status, shared.in_turn) = (Some(Status::Idle), false);
            shared.running_tools.clear();
            shared.updating.clear();
            // Claude still waits for the answer to a subagent in the background, and cancels the request if it stops it.
            shared.questions.retain(|q| q.subagent);
            handoff::unconfirm(&mut shared.entries, "The turn ended before Claude said whether it was sent.");
            shared.asked.retain_mut(|q| {
                q.turns -= 1;
                q.turns > 0
            });
            let interrupted = std::mem::take(&mut shared.interrupted);
            let result = event["result"].as_str();
            let why = result.or(event["subtype"].as_str()).unwrap_or("error");
            // Only to show: these can have notes of Claude Code for itself, whose words are not the cause.
            let errors = event["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).flat_map(str::lines);
            let errors: Vec<&str> = errors.filter(|l| !l.starts_with("[ede_diagnostic]")).collect();
            let said = result.map(String::from).or(Some(errors.join("\n")).filter(|e| !e.is_empty()));
            // Without a turn, as when there is no such session to resume, the reason is what it printed before it ended.
            let known = said.is_some() || event["num_turns"] != 0;
            let failed = event["is_error"] == true;
            // The user can have sent a message before the turn they paused ended.
            let aborted = event["terminal_reason"].as_str().is_some_and(|r| r.starts_with("aborted"));
            if !interrupted && (aborted || shared.paused && event["subtype"] == "error_during_execution") {
                return;
            }
            if !failed && !interrupted {
                shared.retries = 0;
                return;
            }
            if failed && !interrupted && known {
                shared.error(said.unwrap_or_else(|| why.into()));
            }
            if !shared.paused && (interrupted || connection_error(why)) {
                if shared.retries < MAX_RETRIES {
                    shared.retry_at = Some(Instant::now() + RETRY_DELAY);
                } else {
                    shared.entries.push(Entry::Error(format!("Connection lost {MAX_RETRIES} times in a row; not resuming again. Send a message to continue.")));
                }
            }
        }
        _ => {}
    }
}

/// An error result caused by the network or the API being unreachable, as opposed to a usage limit or a bad request.
fn connection_error(why: &str) -> bool {
    let why = why.to_lowercase();
    ["connection", "timed out", "timeout", "network", "fetch failed", "socket", "econn", "enotfound", "eai_again", "stream", "overloaded", "529", "502", "503", "504"]
        .iter()
        .any(|k| why.contains(k))
}

/// Recovers a session whose API connection died: resumes a turn cut off by a connection error, and interrupts a
/// turn that has waited on the model with no output for `STALL`. Ends when the agent is dropped or exits.
fn watchdog(shared: Weak<Mutex<Shared>>, repaint: impl Fn()) {
    while let Some(shared) = shared.upgrade() {
        let mut s = shared.lock().unwrap();
        if s.status == Some(Status::Exited) {
            return;
        }
        if recover(&mut s, Instant::now()) {
            repaint();
        }
        drop(s);
        drop(shared);
        thread::sleep(Duration::from_secs(5));
    }
}

/// One look of the watchdog; whether it did something.
fn recover(s: &mut Shared, now: Instant) -> bool {
    // Also when the user sent the agent a message meanwhile.
    let told = s.not_stopped(|_, asked| now.saturating_duration_since(asked) > STOP_LIMIT);
    if s.paused {
        return told;
    }
    if s.retry_at.is_some_and(|t| now >= t) && s.status == Some(Status::Idle) {
        s.retry_at = None;
        s.retries += 1;
        let line = json!({ "type": "user", "message": { "role": "user", "content": RESUME_PROMPT } }).to_string();
        if s.write(&line) {
            let n = s.retries;
            s.entries.push(Entry::Error(format!("Connection lost, resuming… (attempt {n}/{MAX_RETRIES})")));
            s.status = Some(Status::Working);
            s.last_event = Some(now);
            return true;
        }
    } else if s.stalled(now) && s.write(INTERRUPT) {
        s.interrupted = true;
        s.entries.push(Entry::Error(format!("No response from the API for {} min; interrupting the turn to resume it.", STALL.as_secs() / 60)));
        return true;
    }
    told
}

/// The next display from :100 up whose X socket and lock file are both absent.
#[cfg(unix)]
fn free_display() -> String {
    loop {
        let n = NEXT_DISPLAY.fetch_add(1, Ordering::Relaxed);
        let used = std::path::Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() || std::path::Path::new(&format!("/tmp/.X{n}-lock")).exists();
        if !used {
            return format!(":{n}");
        }
    }
}

/// Grabs the agent's display a few times per second while it has a desktop; ends when the agent is dropped.
#[cfg(unix)]
fn grab_loop(shared: Weak<Mutex<Shared>>, display: String) {
    while let Some(shared) = shared.upgrade() {
        let wanted = shared.lock().unwrap().desktop && DESKTOP_PREVIEW.load(Ordering::Relaxed);
        let thumb = if wanted { grab(&display).map(Arc::new) } else { None };
        shared.lock().unwrap().thumbnail = thumb;
        drop(shared);
        thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(unix)]
fn grab(display: &str) -> Option<Thumbnail> {
    use x11rb::{connection::Connection, protocol::xproto::*};
    let (conn, screen) = x11rb::connect(Some(display)).ok()?;
    let root = &conn.setup().roots[screen];
    let (w, h) = (root.width_in_pixels as u32, root.height_in_pixels as u32);
    let img = conn.get_image(ImageFormat::Z_PIXMAP, root.root, 0, 0, w as u16, h as u16, !0).ok()?.reply().ok()?;
    // Xephyr's default 24-bit visual is 32 bits per pixel, BGRX little-endian.
    if w == 0 || img.data.len() != (w * h * 4) as usize {
        return None;
    }
    // BGRX to RGBA in place, then an area-averaging downscale (sharp text, no nearest-neighbour blocks).
    let mut data = img.data;
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    let full = image::RgbaImage::from_raw(w, h, data)?;
    let tw = THUMB_WIDTH.min(w);
    let th = (tw * h / w).max(1);
    let rgba = image::imageops::thumbnail(&full, tw, th).into_raw();
    Some(Thumbnail { width: tw, height: th, rgba })
}

/// A call in one line. It ends in "…" when that is not all of it.
pub fn tool_summary(block: &Value) -> String {
    let name = block["name"].as_str().unwrap_or("tool");
    let input = &block["input"];
    let detail = ["command", "file_path", "to", "pattern", "query", "description", "url", "message"]
        .iter()
        .find_map(|k| input[*k].as_str())
        .unwrap_or("")
        .trim();
    let line: String = detail.lines().next().unwrap_or("").chars().take(120).collect();
    let more = if line.len() < detail.len() { "…" } else { "" };
    if line.is_empty() { name.into() } else { format!("{name}: {line}{more}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_it_was_started_with_does_not_count_as_offered() {
        let mut answer = crate::models::tests::answer();
        let custom = json!({ "value": "opuss", "resolvedModel": "opuss", "description": "Custom model", "supportedEffortLevels": ["high"] });
        answer["response"]["response"]["models"].as_array_mut().unwrap().push(custom);
        let mut s = Shared { model_flag: true, ..Default::default() };
        apply(&mut s, &answer);
        assert!(s.models.is_empty());
        let mut s = Shared::default();
        apply(&mut s, &crate::models::tests::answer());
        assert_eq!(s.models.len(), 6);
    }

    #[test]
    fn tracks_turns_and_messages() {
        let mut s = Shared { status: Some(Status::Starting), ..Default::default() };
        apply(&mut s, &json!({"type":"system","subtype":"hook_started","session_id":"abc"}));
        assert!(s.status == Some(Status::Idle));
        assert_eq!(s.session_id.as_deref(), Some("abc"));
        apply(&mut s, &json!({"type":"control_response","response":{"subtype":"success","request_id":"init",
            "response":{"commands":[{"name":"simplify","description":"Clean up code","argumentHint":""}]}}}));
        assert_eq!(s.commands, [("simplify".to_string(), "Clean up code".to_string())]);
        apply(&mut s, &json!({"type":"command_lifecycle","state":"started"}));
        apply(&mut s, &json!({"type":"user","message":{"content":"ping from Bob"}}));
        apply(&mut s, &json!({"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}));
        apply(&mut s, &json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"Bash","input":{"command":"cargo build\nmore"}},
            {"type":"tool_use","id":"m1","name":"SendMessage","input":{"to":"Bob","message":"please test"}},
            {"type":"tool_use","name":"PushNotification","input":{"message":"PR #12 opened"}},
            {"type":"text","text":"done"}]}}));
        assert!(s.status == Some(Status::Working));
        apply(&mut s, &json!({"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5,
            "modelUsage":{"a":{"inputTokens":1,"outputTokens":2,"cacheReadInputTokens":3,"cacheCreationInputTokens":4},
                          "b":{"inputTokens":10,"outputTokens":20}}}));
        assert!(s.status == Some(Status::Idle));
        let total = s.reports[0].total.unwrap();
        assert_eq!(total, Usage { input: 11, output: 22, cache_read: 3, cache_write: 4, cost_usd: 0.5 });
        assert_eq!(total.tokens(), 40);
        apply(&mut s, &json!({"type":"system","subtype":"task_started","task_id":"b1"}));
        assert!(s.status() == Status::Working);
        apply(&mut s, &json!({"type":"system","subtype":"task_notification","task_id":"b1","status":"completed"}));
        assert!(s.status() == Status::Idle);

        let shown: Vec<String> = s
            .entries
            .iter()
            .map(|e| match e {
                Entry::Incoming { text, .. } => format!("in:{text}"),
                Entry::Tool(t) => format!("tool:{t}"),
                Entry::Assistant(t) => format!("out:{t}"),
                Entry::Send(a) => format!("send:{}", a.to),
                Entry::Outcome(o) => format!("{:?}:{}", o.state, o.to),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(shown, ["in:ping from Bob", "tool:Bash: cargo build…", "send:Bob", "tool:PushNotification: PR #12 opened", "out:done", "Unconfirmed:Bob"]);
        assert_eq!(s.notifications, ["PR #12 opened"]);

        let ask = |id: &str, tool: &str| json!({"type":"control_request","request_id":id,
            "request":{"subtype":"can_use_tool","tool_name":tool,"input":{"questions":[]}}});
        apply(&mut s, &ask("q1", "AskUserQuestion"));
        apply(&mut s, &ask("q2", "AskUserQuestion"));
        apply(&mut s, &ask("b1", "Bash"));
        apply(&mut s, &json!({"type":"control_cancel_request","request_id":"q1"}));
        let ids: Vec<&str> = s.questions.iter().map(|q| q.request_id.as_str()).collect();
        assert_eq!(ids, ["q2", "b1"]);
    }

    /// What the app wrote to a session.
    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn request(id: &str, tool: &str, input: Value, subagent: Option<&str>) -> String {
        let mut event = json!({"type":"control_request","request_id":id,"request":{"subtype":"can_use_tool","tool_name":tool,"input":input}});
        if let Some(id) = subagent {
            event["request"]["agent_id"] = id.into();
        }
        event.to_string()
    }

    fn pending(agent: &Agent) -> Vec<String> {
        agent.questions().into_iter().map(|q| q.request_id).collect()
    }

    #[test]
    fn a_permission_request_waits_for_the_user_who_answers_that_one_only() {
        let agent = Agent::fake(36, "Dev-ab12");
        let written = Written::default();
        agent.shared.lock().unwrap().stdin = Some(Box::new(written.clone()));
        let input = json!({"command":"rm -r build","timeout":5});
        for id in ["p1", "p2", "p3"] {
            agent.replay(Some(&request(id, "Bash", input.clone(), None)));
        }
        let replies = || -> Vec<Value> { String::from_utf8(written.0.lock().unwrap().clone()).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect() };
        assert!(replies().is_empty(), "nothing is answered for the user");
        assert_eq!(agent.busy(), Some("It waits for your answer."));
        assert!(agent.questions().iter().all(|q| q.new && q.tool.as_deref() == Some("Bash")));
        assert!(agent.questions().iter().all(|q| !q.new), "alerted once");
        agent.permit("p2", true);
        agent.permit("p2", false);
        assert_eq!(pending(&agent), ["p1", "p3"]);
        agent.permit("p1", false);
        assert_eq!(pending(&agent), ["p3"]);
        let answer = |id: &str, response: Value| json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}});
        assert_eq!(replies(), [answer("p2", json!({"behavior":"allow","updatedInput":input})), answer("p1", json!({"behavior":"deny","message":"The user denied this."}))]);
        let notes: Vec<Entry> = agent.log(|log| log.iter().cloned().collect());
        assert_eq!(notes, ["You allowed Bash: rm -r build", "You denied Bash: rm -r build"].map(|t| Entry::Tool(t.into())));
        assert!(!crate::chat_log::is_call("You allowed Bash: rm -r build"));
    }

    #[test]
    fn a_summary_shows_that_there_is_more() {
        let summary = |command: &str| tool_summary(&json!({"name":"Bash","input":{"command":command}}));
        assert_eq!(summary("ls"), "Bash: ls");
        assert_eq!(summary("ls\n"), "Bash: ls");
        assert_eq!(summary("ls\nrm -r build"), "Bash: ls…");
        assert_eq!(summary("\n  ls\nrm -r build"), "Bash: ls…");
        assert_eq!(summary(&"é".repeat(120)), format!("Bash: {}", "é".repeat(120)));
        assert_eq!(summary(&"é".repeat(121)), format!("Bash: {}…", "é".repeat(120)));
        assert_eq!(summary(" \n"), "Bash");

        let agent = Agent::fake(39, "Dev-ab12");
        agent.shared.lock().unwrap().stdin = Some(Box::new(Written::default()));
        agent.replay(Some(&request("p1", "Bash", json!({"command":"ls\nrm -r build"}), None)));
        agent.permit("p1", true);
        assert!(agent.log(|log| matches!(log.iter().last(), Some(Entry::Tool(t)) if t == "You allowed Bash: ls…")));
    }

    #[test]
    fn a_note_that_claude_was_interrupted_is_not_a_message() {
        let agent = Agent::fake(40, "Dev-ab12");
        for text in ["[Request interrupted by user]", "[Request interrupted by user for tool use]\n", "[Request interrupted by user] is what I saw"] {
            agent.replay(Some(&json!({"type":"user","message":{"content":[{"type":"text","text":text}]}}).to_string()));
        }
        let texts: Vec<String> = agent.log(|log| log.iter().map(|e| if let Entry::Incoming { text, .. } = e { text.clone() } else { "other".into() }).collect());
        assert_eq!(texts, ["[Request interrupted by user] is what I saw"]);
    }

    #[test]
    fn a_request_goes_with_what_asked_it() {
        let agent = Agent::fake(37, "Dev-ab12");
        let ask = || {
            agent.replay(Some(&request("turn", "Bash", json!({}), None)));
            agent.replay(Some(&request("question", "AskUserQuestion", json!({"questions":[]}), None)));
            agent.replay(Some(&request("background", "Bash", json!({}), Some("a1"))));
        };
        ask();
        agent.replay(Some(r#"{"type":"control_cancel_request","request_id":"turn"}"#));
        assert_eq!(pending(&agent), ["question", "background"]);
        // A subagent in the background still waits once the turn is over.
        agent.replay(Some(r#"{"type":"result","subtype":"success"}"#));
        assert_eq!(pending(&agent), ["background"]);
        agent.replay(Some(r#"{"type":"control_cancel_request","request_id":"background"}"#));
        assert!(pending(&agent).is_empty());
        ask();
        agent.replay(None);
        assert!(pending(&agent).is_empty());
    }

    #[test]
    fn a_turn_that_waits_for_the_user_is_not_stalled() {
        let start = Instant::now();
        let late = start + STALL + Duration::from_secs(1);
        let mut s = Shared { status: Some(Status::Working), last_event: Some(start), ..Default::default() };
        assert!(s.stalled(late) && !s.stalled(start));
        apply(&mut s, &serde_json::from_str(&request("p1", "Bash", json!({}), None)).unwrap());
        assert!(!s.stalled(late));
    }

    #[test]
    fn each_result_is_reported_once_with_the_model_that_answered() {
        let agent = Agent::fake(30, "Dev-ab12");
        let answer = |model: &str, parent: Value| agent.replay(Some(&json!({"type":"assistant","session_id":"s","parent_tool_use_id":parent,"message":{"model":model,"content":[]}}).to_string()));
        answer("claude-opus-5-6", Value::Null);
        answer("claude-haiku-5-5", json!("t1"));
        answer("<synthetic>", Value::Null);
        assert!(matches!(agent.take_reports(), (none, true) if none.is_empty()));
        let usage = json!({"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4});
        agent.replay(Some(&json!({"type":"result","session_id":"s","total_cost_usd":0.1,"modelUsage":{},"usage":usage}).to_string()));
        // Without the cost the event says nothing of the total: zero would read as an older event.
        agent.replay(Some(r#"{"type":"result","session_id":"s","modelUsage":{}}"#));
        let (reports, unreported) = agent.take_reports();
        assert!(!unreported);
        assert_eq!(reports.iter().map(|r| r.subagents).collect::<Vec<_>>(), [true, false]);
        assert_eq!((reports[0].session.as_str(), reports[0].model.as_str(), reports[0].resumed), ("s", "claude-opus-5-6", false));
        assert_eq!(reports[0].turn, Usage { input: 1, output: 2, cache_read: 3, cache_write: 4, cost_usd: 0.0 });
        assert_eq!(reports.iter().map(|r| r.total.map(|t| t.cost_usd)).collect::<Vec<_>>(), [Some(0.1), None]);
        assert!(agent.take_reports().0.is_empty());
        assert_ne!(Agent::fake(31, "Dev-ab12").shared.lock().unwrap().launch, reports[0].launch);
    }

    #[test]
    fn verdicts_come_from_task_updates_that_were_carried_out() {
        let agent = Agent::fake(32, "QA-ab12");
        let call = |id: &str, tool: &str, input: Value| agent.replay(Some(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":tool,"input":input}]}}).to_string()));
        let done = |id: &str, text: &str, more: Value| agent.replay(Some(&json!({"type":"user","tool_use_result":more,"message":{"content":[{"type":"tool_result","tool_use_id":id,"content":text}]}}).to_string()));
        let qa = |task: &str, verdict: &str| json!({"taskId":task,"metadata":{"qa":verdict}});
        call("t1", "TaskUpdate", qa("3", "fail"));
        assert_eq!(agent.take_verdicts(), [], "not carried out yet");
        done("t1", "Updated task #3 metadata", json!({"success":true,"taskId":"3"}));
        done("t1", "Updated task #3 metadata", json!({"success":true,"taskId":"3"}));
        assert_eq!(agent.take_verdicts(), [Verdict { task: "3".into(), pass: false }]);
        assert_eq!(agent.take_verdicts(), []);
        call("t2", "TaskUpdate", qa("3", "PASS"));
        done("t2", "Updated task #3 metadata", Value::Null);
        assert_eq!(agent.take_verdicts(), [Verdict { task: "3".into(), pass: true }]);
        assert!(agent.take_completed().is_empty());
        for (id, text, completed) in [("c1", "Updated task #4 status", vec!["4"]), ("c2", "Task not found", vec![])] {
            call(id, "TaskUpdate", json!({ "taskId": "4", "status": "completed" }));
            done(id, text, Value::Null);
            assert_eq!(agent.take_completed(), completed);
        }
        // An unknown task, a refused call, another value, another tool, plain text, and a turn that ended before the result.
        for (id, tool, input, text, more) in [
            ("t3", "TaskUpdate", qa("99", "fail"), "Task not found", json!({"success":false})),
            ("t4", "TaskUpdate", qa("99", "fail"), "Task not found", Value::Null),
            ("t5", "TaskUpdate", qa("3", "blocked"), "Updated task #3 metadata", Value::Null),
            ("t6", "TaskCreate", qa("3", "fail"), "Task #4 created", Value::Null),
            ("t7", "TaskUpdate", json!({"taskId":"3","description":"qa: fail"}), "Updated task #3 description", Value::Null),
        ] {
            call(id, tool, input);
            done(id, text, more);
        }
        call("t8", "TaskUpdate", qa("3", "fail"));
        agent.replay(Some(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t8","is_error":true,"content":"Denied"}]}}).to_string()));
        call("t9", "TaskUpdate", qa("3", "fail"));
        agent.replay(Some(r#"{"type":"result","subtype":"success"}"#));
        done("t9", "Updated task #3 metadata", Value::Null);
        assert_eq!(agent.take_verdicts(), []);
    }

    #[test]
    fn the_context_is_what_the_model_last_read_and_makes_the_session_worth_resuming() {
        let answer = |session: &str, parent: Value, read: u64| json!({"type":"assistant","session_id":session,"parent_tool_use_id":parent,
            "message":{"model":"claude-opus-5-6","content":[],"usage":{"input_tokens":2,"cache_read_input_tokens":read,"cache_creation_input_tokens":100,"output_tokens":7}}}).to_string();
        let agent = Agent::fake(33, "Dev-ab12");
        agent.replay(Some(r#"{"type":"system","subtype":"hook_started","session_id":"a"}"#));
        assert_eq!((agent.context(), agent.conversation()), (None, None));
        agent.replay(Some(&answer("a", Value::Null, 20_000)));
        agent.replay(Some(&answer("a", json!("t1"), 900_000)));
        assert_eq!((agent.context(), agent.conversation().as_deref(), agent.model().as_str()), (Some(20_102), Some("a"), "claude-opus-5-6"));
        // Smaller after it was compacted; another session holds nothing yet.
        agent.replay(Some(&answer("a", Value::Null, 5_000)));
        assert_eq!(agent.context(), Some(5_102));
        agent.replay(Some(r#"{"type":"system","subtype":"init","session_id":"b"}"#));
        assert_eq!((agent.context(), agent.conversation()), (None, None));
        // A resumed one is worth going back to at once, also when Claude does not find it.
        let agent = Agent::fake(34, "Dev-ab12").resuming("c");
        agent.replay(Some(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"c"}"#));
        agent.replay(None);
        assert!(agent.status() == Status::Exited && agent.busy() == Some("It is stopped."));
        assert_eq!((agent.context(), agent.conversation().as_deref(), agent.missing()), (None, Some("c"), false));
        // Unless that is what Claude says.
        let agent = Agent::fake(35, "Dev-ab12").resuming("c");
        agent.replay(Some(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"c","errors":["No conversation found with session ID: c"]}"#));
        assert!(!agent.missing(), "it still runs");
        agent.replay(None);
        assert_eq!((agent.conversation(), agent.missing()), (None, true));
    }

    #[test]
    fn a_session_that_cannot_be_resumed_shows_the_reason_once() {
        let why = "No conversation found with session ID: c";
        let result = |more: Value| {
            let mut event = json!({"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"c"});
            event.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            event
        };
        // Claude prints it and, in newer versions, also says it in the result; whichever is read first.
        for (printed_first, event) in [(true, result(json!({}))), (true, result(json!({ "errors": [why] }))), (false, result(json!({ "errors": [why] })))] {
            let mut s = Shared::default();
            if printed_first {
                s.error(why.into());
            }
            apply(&mut s, &event);
            if !printed_first {
                s.error(why.into());
            }
            assert_eq!(s.entries.iter().cloned().collect::<Vec<_>>(), [Entry::Error(why.into())], "{printed_first} {event}");
        }
        // What Claude Code notes for itself is not the reason, and does not make the app try again.
        let mut s = Shared::default();
        apply(&mut s, &result(json!({ "num_turns": 3, "errors": ["[ede_diagnostic] stream result_type=user", why] })));
        assert_eq!((s.entries.iter().cloned().collect::<Vec<_>>(), s.retry_at.is_some()), (vec![Entry::Error(why.into())], false));
        // One in the middle of a conversation has nothing else to say.
        let mut s = Shared::default();
        apply(&mut s, &result(json!({ "num_turns": 3 })));
        assert_eq!(s.entries.iter().count(), 1);
    }

    #[test]
    fn a_session_is_registered_once_listed_under_its_name_with_its_socket() {
        let dir = std::env::temp_dir().join(format!("crewdinator-registry-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("7.sock");
        let list = |name: &str| std::fs::write(dir.join("7.json"), json!({"pid":7,"name":name,"messagingSocketPath":socket}).to_string()).unwrap();
        assert!(!registered_in(&dir, 7, "Bob-ab12"), "no file yet");
        std::fs::write(dir.join("7.json"), "{\"pid\":7,\"na").unwrap();
        assert!(!registered_in(&dir, 7, "Bob-ab12"), "half written");
        list("Bob-ab12");
        assert_eq!(registered_in(&dir, 7, "Bob-ab12"), cfg!(windows), "no socket yet");
        std::fs::write(&socket, "").unwrap();
        assert!(registered_in(&dir, 7, "Bob-ab12"));
        assert!(!registered_in(&dir, 7, "Bob-71d1") && !registered_in(&dir, 8, "Bob-ab12"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `Entry` as versions up to 0.2.1 have it.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind", content = "data", rename_all = "snake_case")]
    enum OldEntry {
        User(String),
        Incoming { from: String, text: String },
        Assistant(String),
        Tool(String),
        Error(String),
    }

    #[test]
    fn old_and_new_peers_read_each_other_s_entries() {
        let attempt = Attempt { session: "s".into(), id: "m2".into(), to: "Bob".into(), text: "please test".into(), retry_of: Some("m1".into()) };
        let outcome = |state, detail: &str| Entry::Outcome(Outcome { session: "s".into(), id: "m2".into(), to: "Bob".into(), state, detail: detail.into() });
        let new = [
            Entry::User("hi".into()),
            Entry::Incoming { from: "Lead".into(), text: "go".into() },
            Entry::Assistant("ok".into()),
            Entry::Tool("Bash: ls".into()),
            Entry::Error("no".into()),
            Entry::Send(attempt),
            outcome(SendState::Sent, ""),
            outcome(SendState::Failed, "No agent named 'Bob' is reachable.\nUse ListAgents."),
        ];
        let wire = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Entry>>(&wire).unwrap(), new);
        let old = [
            OldEntry::User("hi".into()),
            OldEntry::Incoming { from: "Lead".into(), text: "go".into() },
            OldEntry::Assistant("ok".into()),
            OldEntry::Tool("Bash: ls".into()),
            OldEntry::Error("no".into()),
            OldEntry::Tool("SendMessage: Bob".into()),
            OldEntry::Tool("Message to Bob: sent".into()),
            OldEntry::Tool("Message to Bob: not sent. No agent named 'Bob' is reachable.".into()),
        ];
        assert_eq!(serde_json::from_str::<Vec<OldEntry>>(&wire).unwrap(), old);
        // What an old worker sends reads as the same tool lines here.
        let back: Vec<Entry> = serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
        assert_eq!(back[..5], new[..5]);
        assert_eq!(back[5], Entry::Tool("SendMessage: Bob".into()));
        // A state added by a later version is still a line.
        let later = r#"{"kind":"tool","data":"Message to Bob: read","outcome":{"session":"s","id":"m2","to":"Bob","state":"read","detail":""}}"#;
        assert_eq!(serde_json::from_str::<Entry>(later).unwrap(), Entry::Tool("Message to Bob: read".into()));
    }

    #[test]
    fn schedules_resume_only_after_connection_errors() {
        let mut s = Shared::default();
        apply(&mut s, &json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}));
        assert!(s.running_tools.contains("t1"));
        apply(&mut s, &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"x"}]}}));
        assert!(s.running_tools.is_empty());

        apply(&mut s, &json!({"type":"result","is_error":true,"result":"Claude AI usage limit reached"}));
        assert!(s.retry_at.is_none());
        apply(&mut s, &json!({"type":"result","is_error":true,"result":"API Error: Connection error."}));
        assert!(s.retry_at.is_some());
        apply(&mut s, &json!({"type":"command_lifecycle","state":"started"}));
        assert!(s.retry_at.is_none());

        s.retries = MAX_RETRIES;
        apply(&mut s, &json!({"type":"result","is_error":true,"result":"Request timed out."}));
        assert!(s.retry_at.is_none());
        apply(&mut s, &json!({"type":"result","subtype":"success","is_error":false}));
        assert_eq!(s.retries, 0);

        s.interrupted = true;
        apply(&mut s, &json!({"type":"result","subtype":"error_during_execution","is_error":true}));
        assert!(s.retry_at.is_some() && !s.interrupted);
        // The chat shows by that who it is from.
        assert!(RESUME_PROMPT.starts_with("[Crewdinator] "));
    }

    impl Written {
        /// An agent that writes here.
        fn agent(&self, pid: u32) -> Agent {
            let agent = Agent::fake(pid, "Dev-ab12");
            agent.shared.lock().unwrap().stdin = Some(Box::new(self.clone()));
            agent
        }

        /// What was written since the last call: "interrupt", "stop_task" and which one, or the text of a message.
        fn take(&self) -> Vec<String> {
            let text = String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap();
            let lines = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap());
            let line = |v: Value| match (v["request"]["subtype"].as_str(), v["request"]["task_id"].as_str()) {
                (Some(subtype), Some(task)) => format!("{subtype} {task}"),
                (Some(subtype), None) => subtype.into(),
                _ => v["message"]["content"].as_str().unwrap().into(),
            };
            lines.map(line).collect()
        }
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s"}"#;
    /// As Claude 2.1.355 ends an interrupted turn.
    const ABORTED: &str = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":3,"errors":["[ede_diagnostic] result_type=user"],"terminal_reason":"aborted_tools"}"#;

    /// Whether the watchdog does something, however late it looks.
    fn recovers(agent: &Agent) -> bool {
        recover(&mut agent.shared.lock().unwrap(), Instant::now() + STALL * 2)
    }

    #[test]
    fn a_pause_by_the_user_does_not_resume_and_an_interrupt_by_the_watchdog_does() {
        let sent = Written::default();
        let mut dev = sent.agent(110);
        dev.send("Do it", &[]);
        dev.replay(Some(INIT));
        assert!(recovers(&dev));
        dev.replay(Some(ABORTED));
        assert!(recovers(&dev));
        assert_eq!(sent.take(), ["Do it", "interrupt", RESUME_PROMPT]);

        dev.replay(Some(INIT));
        dev.pause();
        dev.pause();
        assert!(dev.paused() && !dev.can_pause() && !recovers(&dev), "also while the interrupt is under way");
        dev.replay(Some(r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#));
        dev.replay(Some(ABORTED));
        assert!(!recovers(&dev) && dev.status() == Status::Idle);
        // The user can restart it, the app does not.
        assert!(dev.busy().is_none() && !dev.at_rest());
        assert_eq!(sent.take(), ["interrupt"]);
        assert_eq!(dev.log(|log| log.last(1).iter().map(|e| (**e).clone()).collect::<Vec<_>>()), [Entry::Tool("You paused this agent.".into())]);

        assert!(dev.send("Go on", &[]));
        assert!(!dev.paused() && dev.status() == Status::Working);
        dev.replay(Some(INIT));
        assert_eq!(sent.take(), ["Go on"]);
        // The watchdog's own interrupt under way becomes the user's, and so does a try that was due.
        assert!(recovers(&dev));
        dev.pause();
        dev.replay(Some(ABORTED));
        assert!(!recovers(&dev));
        dev.send("Go on", &[]);
        dev.replay(Some(INIT));
        dev.replay(Some(r#"{"type":"result","is_error":true,"result":"API Error: Connection error."}"#));
        assert!(dev.can_pause());
        dev.pause();
        assert!(!recovers(&dev) && dev.paused());
    }

    #[test]
    fn a_turn_that_starts_during_a_pause_is_interrupted_once_its_message_is_in_the_conversation() {
        let sent = Written::default();
        let mut dev = sent.agent(111);
        dev.pause();
        assert!(!dev.paused(), "at rest");
        // Paused before its turn began: an interrupt now would lose the message.
        dev.send("Do it", &[]);
        dev.pause();
        assert_eq!(sent.take(), ["Do it"]);
        dev.replay(Some(INIT));
        dev.replay(Some(ABORTED));
        assert_eq!(sent.take(), ["interrupt"]);
        // A teammate's message.
        dev.replay(Some(r#"{"type":"command_lifecycle","state":"started"}"#));
        assert!(sent.take().is_empty());
        dev.replay(Some(INIT));
        assert_eq!(sent.take(), ["interrupt"]);
        // The user goes on before that turn has ended: its end is no error, and no lost connection.
        dev.send("Go on", &[]);
        dev.replay(Some(ABORTED));
        assert!(!recovers(&dev) && dev.log(|log| log.iter().all(|e| !matches!(e, Entry::Error(_)))));
        dev.replay(Some(INIT));
        assert!(dev.status() == Status::Working);
        assert_eq!(sent.take(), ["Go on"]);
    }

    /// As Claude 2.1.355 tells of a background task.
    fn started(id: &str, kind: &str) -> String {
        json!({ "type": "system", "subtype": "task_started", "task_id": id, "description": format!("Look at {id}"), "is_backgrounded": true, "task_type": kind }).to_string()
    }

    fn stopped(id: &str) -> String {
        json!({ "type": "system", "subtype": "task_notification", "task_id": id, "status": "stopped", "summary": "" }).to_string()
    }

    fn last(agent: &Agent) -> Entry {
        agent.log(|log| (*log.last(1)[0]).clone())
    }

    #[test]
    fn a_pause_stops_subagents_and_leaves_commands_running() {
        for in_turn in [false, true] {
            let sent = Written::default();
            let mut dev = sent.agent(113);
            dev.replay(Some(INIT));
            dev.replay(Some(&started("a1", "local_agent")));
            dev.replay(Some(&started("b1", "local_bash")));
            if !in_turn {
                dev.replay(Some(r#"{"type":"result","subtype":"success","result":"done"}"#));
            }
            assert!(dev.can_pause() && dev.status() == Status::Working);
            dev.pause();
            dev.pause();
            assert_eq!(sent.take(), if in_turn { vec!["interrupt", "stop_task a1"] } else { vec!["stop_task a1"] });
            // One whose start was under way.
            dev.replay(Some(&started("a2", "local_agent")));
            dev.replay(Some(&started("b2", "local_bash")));
            assert_eq!(sent.take(), ["stop_task a2"]);
            if in_turn {
                dev.replay(Some(ABORTED));
            }
            dev.replay(Some(&stopped("a1")));
            assert_eq!(last(&dev), Entry::Tool("Subagent stopped: Look at a1".into()));
            dev.replay(Some(&stopped("a2")));
            // Claude hands them back in a turn of their own.
            dev.replay(Some(INIT));
            assert_eq!(sent.take(), ["interrupt"]);
            dev.replay(Some(ABORTED));
            assert!(dev.paused() && !recovers(&dev) && dev.log(|log| log.iter().all(|e| !matches!(e, Entry::Error(_)))));
            assert_eq!(dev.shared.lock().unwrap().open_tasks.len(), 2, "the commands");
            // Afterwards a subagent is left alone again.
            dev.send("Go on", &[]);
            dev.replay(Some(INIT));
            dev.replay(Some(&started("a3", "local_agent")));
            assert_eq!(sent.take(), ["Go on"]);
        }
    }

    #[test]
    fn a_subagent_that_is_not_stopped_is_told_of_once() {
        let left = Entry::Error("This subagent was not stopped and may still be working: Look at a1. Stop the team to end it.".into());
        let count = |dev: &Agent| dev.log(|log| log.iter().filter(|e| **e == left).count());
        for (refused, goes_on) in [(true, false), (false, false), (false, true)] {
            let mut dev = Agent::fake(114, "Dev-ab12");
            dev.replay(Some(&started("a1", "local_agent")));
            dev.pause();
            dev.replay(Some(r#"{"type":"control_response","response":{"subtype":"success","request_id":"stop-a1","response":{}}}"#));
            assert_eq!(count(&dev), 0);
            if goes_on {
                dev.send("Go on", &[]);
            }
            if refused {
                dev.replay(Some(r#"{"type":"control_response","response":{"subtype":"error","request_id":"stop-a1","error":"no"}}"#));
                assert_eq!(count(&dev), 1);
            }
            recovers(&dev);
            recovers(&dev);
            assert_eq!(count(&dev), 1);
        }
        // Done by itself just then.
        let dev = Agent::fake(115, "Dev-ab12");
        dev.replay(Some(&started("a1", "local_agent")));
        dev.pause();
        dev.replay(Some(&stopped("a1").replace("\"stopped\"", "\"completed\"")));
        dev.replay(Some(r#"{"type":"control_response","response":{"subtype":"error","request_id":"stop-a1","error":"no"}}"#));
        assert!(!recovers(&dev) && count(&dev) == 0 && last(&dev) == Entry::Tool("You paused this agent.".into()));
    }

    #[test]
    fn a_pause_takes_a_permission_request_back_unanswered() {
        // The agent's own call, that of a subagent in its turn, and that of one that went on after the turn.
        for (subagent, in_turn) in [(false, true), (true, true), (true, false)] {
            let sent = Written::default();
            let mut dev = sent.agent(116);
            dev.replay(Some(INIT));
            if subagent {
                dev.replay(Some(&started("a1", "local_agent")));
            }
            dev.replay(Some(&request("p1", "Bash", json!({"command":"rm -r build"}), subagent.then_some("a1"))));
            if !in_turn {
                dev.replay(Some(r#"{"type":"result","subtype":"success","result":"done"}"#));
            }
            assert_eq!(pending(&dev), ["p1"]);
            assert!(dev.can_pause());
            dev.pause();
            assert!(pending(&dev).is_empty() && dev.paused());
            // A click on the card just then allows nothing.
            dev.permit("p1", true);
            let expected: Vec<&str> = [(in_turn, "interrupt"), (subagent, "stop_task a1")].into_iter().filter(|(on, _)| *on).map(|(_, line)| line).collect();
            assert_eq!(sent.take(), expected);
            // Claude takes it back as well, and ends the subagent and the turn.
            dev.replay(Some(r#"{"type":"control_cancel_request","request_id":"p1"}"#));
            if subagent {
                dev.replay(Some(&stopped("a1")));
            }
            if in_turn {
                dev.replay(Some(ABORTED));
            }
            assert!(dev.paused() && !recovers(&dev) && !dev.at_rest() && dev.status() == Status::Idle);
            dev.send("Go on", &[]);
            dev.replay(Some(INIT));
            dev.replay(Some(&request("p2", "Bash", json!({}), None)));
            assert_eq!(pending(&dev), ["p2"], "it can ask again");
            assert_eq!(sent.take(), ["Go on"]);
        }
    }

    #[test]
    fn a_pause_takes_the_question_back_and_shows_other_errors() {
        let dev = Agent::fake(112, "Dev-ab12");
        dev.replay(Some(INIT));
        dev.replay(Some(r#"{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[]}}}"#));
        assert_eq!(dev.questions().len(), 1);
        dev.pause();
        assert!(dev.questions().is_empty());
        dev.replay(Some(r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached"}"#));
        assert!(dev.log(|log| log.iter().any(|e| *e == Entry::Error("Claude AI usage limit reached".into()))));
        dev.replay(None);
        assert!(!dev.paused() && !dev.can_pause(), "stopped");
    }
}
