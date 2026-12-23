//! The link between Crewdinators on two machines. A master holds a queue of overflow tasks and serves it on one port:
//! plain HTTP for the leads' queue tools, and a websocket at /link for workers. A worker keeps that websocket open,
//! takes the next task when its team is idle, and streams its team's state, conversations and notifications back.
//! Everything runs on std threads; the UI side is `tick`, called once a second.

use crate::chat_log::{self, Log};
use crate::runner::{Entry, Status};
use crate::sessions::{Planner, Seats, seats};
use crate::tasks;
use crate::team::Team;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket};

pub const DEFAULT_PORT: u16 = 7878;
/// The keychain entry (under the team's id) holding the shared token; never listed in the team's secrets.
const TOKEN_SECRET: &str = "remote-link-token";
/// A task claimed by a worker that has been gone this long goes back to the queue.
const RELEASE_AFTER: Duration = Duration::from_secs(10 * 60);
/// A worker resends its snapshot at least this often, which also keeps the link's silence check happy.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(5);
const PING_EVERY: Duration = Duration::from_secs(15);
/// No frame at all for this long means the other side is gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// How much of a conversation a worker sends when it (re)connects.
const TRANSCRIPT_REPLAY: usize = 200;
/// Notifications kept for the master while the link is down.
const HELD_NOTIFICATIONS: usize = 200;

// ---------------------------------------------------------------------------------------------------------------
// Settings

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Off,
    /// Holds the queue and serves workers and the lead tools on `port`.
    Master,
    /// Connects to `master`.
    Worker,
}

/// A team's remote link settings. The token is in the OS keychain (see `token`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mode: Mode,
    /// Master: the port it listens on, on every interface.
    pub port: u16,
    /// Worker: the master's "host:port".
    pub master: String,
    /// Worker: run start/stop/message commands the master sends.
    pub allow_remote_control: bool,
    /// What this machine is called on the other side; empty = the hostname.
    pub machine: String,
}

impl Default for Config {
    fn default() -> Self {
        Self { mode: Mode::Off, port: DEFAULT_PORT, master: String::new(), allow_remote_control: false, machine: String::new() }
    }
}

impl Config {
    /// Where the HTTP queue is, as seen from this machine; None when the link is off.
    pub fn queue_url(&self) -> Option<String> {
        match self.mode {
            Mode::Off => None,
            Mode::Master => Some(format!("http://127.0.0.1:{}", self.port)),
            Mode::Worker => Some(format!("http://{}", self.master.trim())),
        }
    }

    pub fn machine_name(&self) -> String {
        if self.machine.trim().is_empty() { hostname() } else { self.machine.trim().to_string() }
    }
}

/// The team's link token from the OS keychain; None when none was set.
pub fn token(team_id: &str) -> Result<Option<String>, String> {
    use crate::secrets::SecretStore;
    crate::secrets::Keychain.get(team_id, TOKEN_SECRET)
}

/// Saves the team's link token; an empty one removes it.
pub fn set_token(team_id: &str, value: &str) -> Result<(), String> {
    use crate::secrets::SecretStore;
    let store = crate::secrets::Keychain;
    if value.is_empty() { store.delete(team_id, TOKEN_SECRET) } else { store.set(team_id, TOKEN_SECRET, value) }
}

pub fn hostname() -> String {
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    #[cfg(unix)]
    let name = {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer outlives the call and its length is passed.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if ok { String::from_utf8_lossy(&buf[..end]).into_owned() } else { String::new() }
    };
    if name.is_empty() { "this machine".into() } else { name }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A random token for a new link, to paste on both machines.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2).map(|_| format!("{:016x}", std::collections::hash_map::RandomState::new().build_hasher().finish())).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// What the UI reads

/// One member of a worker's team, as the master shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteMember {
    pub name: String,
    pub role: String,
    /// Mid-turn.
    pub busy: bool,
    /// What it is doing: its status, or the last tool it ran.
    pub activity: String,
}

/// A worker team's state, as last reported to the master.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSnapshot {
    pub machine: String,
    pub team: String,
    /// The local master team the worker connected to.
    pub master_team: String,
    /// The worker's websocket is open.
    pub connected: bool,
    /// When the master last heard from the worker, in ms since the epoch.
    pub last_seen: u64,
    pub tasks: Vec<tasks::Task>,
    /// Why `tasks` may be out of date, if the worker could not read its whole list.
    pub stale: Option<String>,
    /// The lead first (role "Team lead"), then the members.
    pub members: Vec<RemoteMember>,
    /// The worker's team is started.
    pub running: bool,
    /// The worker accepts commands (its `allow_remote_control`).
    pub remote_control: bool,
}

/// What the master can ask a worker to do; it runs them only with `allow_remote_control` on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Command {
    StartTeam,
    StopTeam,
    MessageLead { text: String },
}

/// What the UI reads of the workers connected to this master; cheap to clone, shared with the link threads.
#[derive(bevy::prelude::Resource, Clone, Default)]
pub struct Remotes(Arc<Mutex<Hub>>);

#[derive(Default)]
struct Hub {
    snapshots: Vec<RemoteSnapshot>,
    /// Each worker member's conversation, by (machine, team, member).
    transcripts: HashMap<(String, String, String), Log>,
    /// The open links, by (machine, team): frames for the worker.
    senders: HashMap<(String, String), Sender<String>>,
}

impl Hub {
    fn snapshot(&mut self, machine: &str, team: &str, master_team: &str) -> &mut RemoteSnapshot {
        let i = match self.snapshots.iter().position(|s| s.machine == machine && s.team == team) {
            Some(i) => i,
            None => {
                self.snapshots.push(RemoteSnapshot {
                    machine: machine.into(),
                    team: team.into(),
                    master_team: master_team.into(),
                    connected: false,
                    last_seen: 0,
                    tasks: Vec::new(),
                    stale: None,
                    members: Vec::new(),
                    running: false,
                    remote_control: false,
                });
                self.snapshots.len() - 1
            }
        };
        &mut self.snapshots[i]
    }
}

impl Remotes {
    /// Every worker team that has connected since the app started, connected or not.
    pub fn snapshots(&self) -> Vec<RemoteSnapshot> {
        self.0.lock().unwrap().snapshots.clone()
    }

    /// Reads a worker member's conversation so far (the last part of it, for links opened mid-conversation), if there
    /// is any.
    pub fn transcript(&self, machine: &str, team: &str, member: &str, read: impl FnOnce(&Log)) {
        self.0.lock().unwrap().transcripts.get(&(machine.into(), team.into(), member.into())).map(read);
    }

    /// Sends a command to a connected worker team. Err when it is not connected; a worker that refuses it says so
    /// in a notification.
    pub fn send_command(&self, machine: &str, team: &str, command: Command) -> Result<(), String> {
        let hub = self.0.lock().unwrap();
        let tx = hub.senders.get(&(machine.into(), team.into())).ok_or_else(|| format!("{team} on {machine} is not connected"))?;
        let frame = serde_json::to_string(&ToWorker::Command { command }).map_err(|e| e.to_string())?;
        tx.send(frame).map_err(|_| format!("{team} on {machine} is not connected"))
    }

    /// The hub of a master with this one worker team, where `member` has said `log`.
    #[cfg(test)]
    pub fn showing(snapshot: RemoteSnapshot, member: &str, log: Log) -> Self {
        let transcripts = HashMap::from([((snapshot.machine.clone(), snapshot.team.clone(), member.to_string()), log)]);
        Self(Arc::new(Mutex::new(Hub { snapshots: vec![snapshot], transcripts, ..Default::default() })))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Protocol: JSON text frames on /link

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToMaster {
    Hello { machine: String, token: String, team: String },
    Status { idle: bool },
    Snapshot {
        tasks: Vec<tasks::Task>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stale: Option<String>,
        members: Vec<RemoteMember>,
        #[serde(default)]
        running: bool,
        #[serde(default)]
        remote_control: bool,
    },
    /// Entries appended to a member's conversation; `reset` replaces what the master had (sent on each connect,
    /// and for another conversation).
    Transcript {
        member: String,
        entries: Vec<Entry>,
        #[serde(default)]
        reset: bool,
    },
    Complete { id: String, result: String },
    Notification { text: String, at: u64 },
    /// A command the worker would not or could not run.
    Error { text: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    Task { id: String, subject: String, description: String, origin: String },
    Command {
        #[serde(flatten)]
        command: Command,
    },
}

/// What a lead receives for a task it claimed from the queue.
pub fn task_prompt(item: &QueueItem) -> String {
    format!(
        "[Remote task {id} from {origin}] {subject}\n\n{description}\n\nWhen it is done, call the complete_task tool with id {id} and a result summary that names the branch you pushed.",
        id = item.id,
        origin = item.origin,
        subject = item.subject,
        description = item.description
    )
}

// ---------------------------------------------------------------------------------------------------------------
// The queue

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueStatus {
    Queued,
    Claimed,
    Done,
}

/// One entry of the master's queue; also the shape GET /queue returns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: String,
    pub subject: String,
    pub description: String,
    pub origin: String,
    pub status: QueueStatus,
    pub claimed_by: Option<String>,
    pub result: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    next: u64,
    items: Vec<QueueItem>,
}

impl Queue {
    fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    fn save(&self, path: &std::path::Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(tmp, path)
    }

    fn add(&mut self, subject: &str, description: &str, origin: &str) -> String {
        self.next += 1;
        let id = format!("q-{}", self.next);
        self.items.push(QueueItem {
            id: id.clone(),
            subject: subject.into(),
            description: description.into(),
            origin: origin.into(),
            status: QueueStatus::Queued,
            claimed_by: None,
            result: None,
        });
        id
    }

    fn has_claim(&self, machine: &str) -> bool {
        self.items.iter().any(|i| i.status == QueueStatus::Claimed && i.claimed_by.as_deref() == Some(machine))
    }

    /// The oldest queued task, now claimed by `machine`; None when nothing is queued or it already holds one.
    fn claim_next(&mut self, machine: &str) -> Option<QueueItem> {
        if self.has_claim(machine) {
            return None;
        }
        let item = self.items.iter_mut().find(|i| i.status == QueueStatus::Queued)?;
        item.status = QueueStatus::Claimed;
        item.claimed_by = Some(machine.into());
        Some(item.clone())
    }

    fn complete(&mut self, id: &str, machine: &str, result: &str) -> Result<QueueItem, String> {
        let item = self.items.iter_mut().find(|i| i.id == id).ok_or_else(|| format!("no task {id}"))?;
        if item.status == QueueStatus::Done {
            return Err(format!("{id} is already done"));
        }
        item.status = QueueStatus::Done;
        item.claimed_by = Some(machine.into());
        item.result = Some(result.into());
        Ok(item.clone())
    }

    /// Puts `machine`'s claimed tasks back in the queue; returns their ids.
    fn release(&mut self, machine: &str) -> Vec<String> {
        let mut ids = Vec::new();
        for i in self.items.iter_mut().filter(|i| i.status == QueueStatus::Claimed && i.claimed_by.as_deref() == Some(machine)) {
            i.status = QueueStatus::Queued;
            i.claimed_by = None;
            ids.push(i.id.clone());
        }
        ids
    }

    fn count(&self, status: QueueStatus) -> usize {
        self.items.iter().filter(|i| i.status == status).count()
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Master

/// Something the master's threads hand to the UI thread.
#[derive(Debug, PartialEq)]
enum MasterEvent {
    Completed { item: QueueItem, machine: String },
    Notification { machine: String, team: String, text: String },
}

/// A worker machine the master knows of: connected now, or holding a claim from before.
struct Seat {
    /// Frames for its link thread; None while disconnected.
    tx: Option<Sender<String>>,
    /// Which connection `tx` belongs to, so a stale connection's end does not clear a newer one.
    conn: u64,
    idle: bool,
    gone_since: Option<Instant>,
}

struct Master {
    /// The local team that is master; shown with its workers.
    team: String,
    /// This machine: the master team claims under it.
    machine: String,
    token: String,
    /// None in tests.
    path: Option<PathBuf>,
    queue: Queue,
    workers: HashMap<String, Seat>,
    events: Vec<MasterEvent>,
    next_conn: u64,
}

impl Master {
    fn new(team: &str, machine: &str, token: &str, path: Option<PathBuf>, now: Instant) -> Self {
        let queue = path.as_deref().map(Queue::load).unwrap_or_default();
        let mut m = Self { team: team.into(), machine: machine.into(), token: token.into(), path, queue, workers: HashMap::new(), events: Vec::new(), next_conn: 0 };
        // Claims from before a restart: their workers count as gone since now, so the claims come back if they don't.
        let claimants: Vec<String> = m.queue.items.iter().filter(|i| i.status == QueueStatus::Claimed).filter_map(|i| i.claimed_by.clone()).collect();
        for c in claimants.into_iter().filter(|c| *c != m.machine) {
            m.workers.entry(c).or_insert(Seat { tx: None, conn: 0, idle: false, gone_since: Some(now) });
        }
        m
    }

    fn save(&self) {
        if let Some(path) = &self.path
            && let Err(e) = self.queue.save(path)
        {
            eprintln!("could not save the remote queue to {}: {e}", path.display());
        }
    }

    fn add(&mut self, subject: &str, description: &str, origin: &str) -> String {
        let id = self.queue.add(subject, description, origin);
        self.save();
        self.dispatch();
        id
    }

    fn complete(&mut self, id: &str, machine: &str, result: &str) -> Result<(), String> {
        let item = self.queue.complete(id, machine, result)?;
        self.events.push(MasterEvent::Completed { item, machine: machine.into() });
        self.save();
        self.dispatch();
        Ok(())
    }

    fn connect(&mut self, machine: &str, tx: Sender<String>) -> u64 {
        self.next_conn += 1;
        let conn = self.next_conn;
        self.workers.insert(machine.into(), Seat { tx: Some(tx), conn, idle: false, gone_since: None });
        conn
    }

    fn disconnect(&mut self, machine: &str, conn: u64, now: Instant) {
        if let Some(seat) = self.workers.get_mut(machine)
            && seat.conn == conn
        {
            seat.tx = None;
            seat.idle = false;
            seat.gone_since = Some(now);
        }
    }

    fn set_idle(&mut self, machine: &str, idle: bool) {
        if let Some(seat) = self.workers.get_mut(machine) {
            seat.idle = idle;
        }
        self.dispatch();
    }

    /// Hands the next queued task to each connected idle worker that holds none.
    fn dispatch(&mut self) {
        let mut changed = false;
        for (machine, seat) in &mut self.workers {
            let Some(tx) = &seat.tx else { continue };
            if !seat.idle {
                continue;
            }
            let Some(item) = self.queue.claim_next(machine) else { continue };
            let frame = ToWorker::Task { id: item.id.clone(), subject: item.subject, description: item.description, origin: item.origin };
            if tx.send(serde_json::to_string(&frame).unwrap_or_default()).is_err() {
                self.queue.release(machine);
                continue;
            }
            // Busy until it says otherwise: a status sent before the task arrived must not get it a second one.
            seat.idle = false;
            changed = true;
        }
        if changed {
            self.save();
        }
    }

    /// Requeues the claims of workers gone for `RELEASE_AFTER`, then dispatches.
    fn release_stale(&mut self, now: Instant) {
        let mut released = false;
        for (machine, seat) in &self.workers {
            if seat.gone_since.is_some_and(|t| now.saturating_duration_since(t) >= RELEASE_AFTER) {
                released |= !self.queue.release(machine).is_empty();
            }
        }
        if released {
            self.save();
        }
        self.dispatch();
    }

    /// The next task for the master's own team, when it holds none.
    fn claim_local(&mut self) -> Option<QueueItem> {
        let item = self.queue.claim_next(&self.machine.clone())?;
        self.save();
        Some(item)
    }
}

/// An HTTP request, as far as the queue routes need it.
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }
}

/// Reads a request head (and its body, if any). Byte by byte, so nothing past the head is consumed: on /link the
/// websocket frames follow.
fn read_request(stream: &mut TcpStream) -> io::Result<Request> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return Err(bad("request head too large"));
        }
        if stream.read(&mut byte)? == 0 {
            return Err(bad("connection closed"));
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
    let headers: HashMap<String, String> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 1024 * 1024 {
        return Err(bad("body too large"));
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body)?;
    Ok(Request { method, path, headers, body })
}

/// The queue routes, and the master lead's view and control of its worker teams: (status code, JSON body).
fn http(master: &Mutex<Master>, hub: &Remotes, req: &Request) -> (u16, String) {
    let error = |code: u16, text: &str| (code, serde_json::json!({ "error": text }).to_string());
    let token = master.lock().unwrap().token.clone();
    if req.header("authorization").strip_prefix("Bearer ").is_none_or(|t| t.trim() != token) {
        return error(401, "bad or missing token");
    }
    let body: serde_json::Value = if req.body.is_empty() { serde_json::Value::Null } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return error(400, &format!("bad JSON: {e}")),
        }
    };
    let text = |key: &str| body[key].as_str().unwrap_or("").to_string();
    let path = req.path.split('?').next().unwrap_or("");
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["queue"]) => (200, serde_json::to_string(&master.lock().unwrap().queue.items).unwrap_or_default()),
        ("POST", ["queue"]) => {
            if text("subject").trim().is_empty() {
                return error(400, "subject is required");
            }
            let id = master.lock().unwrap().add(&text("subject"), &text("description"), &text("origin"));
            (200, serde_json::json!({ "id": id }).to_string())
        }
        ("POST", ["queue", id, "complete"]) => match master.lock().unwrap().complete(id, &text("machine"), &text("result")) {
            Ok(()) => (200, "{}".into()),
            Err(e) => error(404, &e),
        },
        ("GET", ["remotes"]) => (200, remote_teams(master, hub).to_string()),
        ("POST", ["remotes", machine, team, "command"]) => {
            let (machine, team) = (percent_decode(machine), percent_decode(team));
            let command: Command = match serde_json::from_value(body.clone()) {
                Ok(c) => c,
                Err(e) => return error(400, &format!("bad command (action must be start_team, stop_team or message_lead): {e}")),
            };
            if matches!(&command, Command::MessageLead { text } if text.trim().is_empty()) {
                return error(400, "text is required");
            }
            let Some(snapshot) = hub.snapshots().into_iter().find(|s| s.machine == machine && s.team == team && s.connected) else {
                return error(404, &format!("{team} on {machine} is not connected"));
            };
            if !snapshot.remote_control {
                return error(409, &format!("remote control is off for {team} on {machine}: the user has to run it there by hand"));
            }
            match hub.send_command(&machine, &team, command) {
                Ok(()) => (200, serde_json::json!({ "sent": true }).to_string()),
                Err(e) => error(404, &e),
            }
        }
        _ => error(404, "no such route"),
    }
}

/// What GET /remotes returns: every worker team the master has heard from, with the queue task it holds.
fn remote_teams(master: &Mutex<Master>, hub: &Remotes) -> serde_json::Value {
    let (snapshots, open): (Vec<RemoteSnapshot>, Vec<(String, String)>) = {
        let h = hub.0.lock().unwrap();
        (h.snapshots.clone(), h.senders.keys().cloned().collect())
    };
    let m = master.lock().unwrap();
    let now = now_ms();
    let list: Vec<serde_json::Value> = snapshots
        .iter()
        .map(|s| {
            let connected = open.iter().any(|(machine, team)| *machine == s.machine && *team == s.team)
                && now.saturating_sub(s.last_seen) < SILENCE_LIMIT.as_millis() as u64;
            let idle = connected && m.workers.get(&s.machine).is_some_and(|w| w.tx.is_some() && w.idle);
            let task = m
                .queue
                .items
                .iter()
                .find(|i| i.status == QueueStatus::Claimed && i.claimed_by.as_deref() == Some(s.machine.as_str()))
                .map(|i| serde_json::json!({ "id": i.id, "subject": i.subject }));
            serde_json::json!({
                "machine": s.machine,
                "team": s.team,
                "connected": connected,
                "running": s.running,
                "idle": idle,
                "remote_control": s.remote_control,
                "members": s.members,
                "task": task,
            })
        })
        .collect();
    serde_json::Value::Array(list)
}

/// Undoes %XX escapes in a path segment (team and machine names may hold spaces).
fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(stream: &mut TcpStream, (code, body): (u16, String)) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        409 => "Conflict",
        _ => "Not Found",
    };
    let _ = write!(stream, "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
}

fn would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

/// Accepts connections until `stop`; also requeues stale claims once a second.
fn serve(listener: TcpListener, master: Arc<Mutex<Master>>, hub: Remotes, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    let mut last_sweep = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let (master, hub, stop) = (master.clone(), hub.clone(), stop.clone());
                thread::spawn(move || handle(stream, &master, &hub, &stop));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                eprintln!("remote link: accept failed: {e}");
                thread::sleep(Duration::from_millis(500));
            }
        }
        if last_sweep.elapsed() >= Duration::from_secs(1) {
            master.lock().unwrap().release_stale(Instant::now());
            last_sweep = Instant::now();
        }
    }
}

fn handle(mut stream: TcpStream, master: &Mutex<Master>, hub: &Remotes, stop: &AtomicBool) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(req) = read_request(&mut stream) else { return };
    let key = req.header("sec-websocket-key").to_string();
    if req.path == "/link" && req.header("upgrade").eq_ignore_ascii_case("websocket") && !key.is_empty() {
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        if write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").is_err() {
            return;
        }
        let ws = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, None);
        link(ws, master, hub, stop);
    } else {
        let reply = http(master, hub, &req);
        respond(&mut stream, reply);
    }
}

/// One worker's websocket, from its hello to its end.
fn link(mut ws: WebSocket<TcpStream>, master: &Mutex<Master>, hub: &Remotes, stop: &AtomicBool) {
    let hello = match ws.read() {
        Ok(Message::Text(t)) => serde_json::from_str::<ToMaster>(&t).ok(),
        _ => None,
    };
    let Some(ToMaster::Hello { machine, token, team }) = hello else {
        let _ = ws.close(None);
        return;
    };
    let (expected, master_team) = {
        let m = master.lock().unwrap();
        (m.token.clone(), m.team.clone())
    };
    if token != expected {
        let _ = ws.close(Some(tungstenite::protocol::CloseFrame { code: tungstenite::protocol::frame::coding::CloseCode::Policy, reason: "bad token".into() }));
        let _ = ws.flush();
        return;
    }
    let (tx, rx) = mpsc::channel();
    let conn = master.lock().unwrap().connect(&machine, tx.clone());
    {
        let mut h = hub.0.lock().unwrap();
        h.senders.insert((machine.clone(), team.clone()), tx);
        let s = h.snapshot(&machine, &team, &master_team);
        s.connected = true;
        s.last_seen = now_ms();
    }
    let why = pump(&mut ws, &rx, stop, |frame| on_frame(frame, &machine, &team, &master_team, master, hub));
    eprintln!("remote link: {machine} ({team}) disconnected: {why}");
    let current = {
        let mut m = master.lock().unwrap();
        m.disconnect(&machine, conn, Instant::now());
        // A newer connection from the same machine may already have replaced this one.
        m.workers.get(&machine).is_none_or(|s| s.conn == conn)
    };
    if current {
        let mut h = hub.0.lock().unwrap();
        h.senders.remove(&(machine.clone(), team.clone()));
        h.snapshot(&machine, &team, &master_team).connected = false;
    }
}

fn on_frame(frame: ToMaster, machine: &str, team: &str, master_team: &str, master: &Mutex<Master>, hub: &Remotes) {
    hub.0.lock().unwrap().snapshot(machine, team, master_team).last_seen = now_ms();
    match frame {
        ToMaster::Hello { .. } => {}
        ToMaster::Status { idle } => master.lock().unwrap().set_idle(machine, idle),
        ToMaster::Snapshot { tasks, stale, members, running, remote_control } => {
            let mut h = hub.0.lock().unwrap();
            let s = h.snapshot(machine, team, master_team);
            s.tasks = tasks;
            s.stale = stale;
            s.members = members;
            s.running = running;
            s.remote_control = remote_control;
        }
        ToMaster::Transcript { member, entries, reset } => {
            let mut h = hub.0.lock().unwrap();
            let t = h.transcripts.entry((machine.into(), team.into(), member)).or_default();
            if reset {
                *t = Log::default();
            }
            t.extend(entries);
        }
        ToMaster::Complete { id, result } => {
            if let Err(e) = master.lock().unwrap().complete(&id, machine, &result) {
                eprintln!("remote link: {machine} completed {id}: {e}");
            }
        }
        ToMaster::Notification { text, .. } => {
            master.lock().unwrap().events.push(MasterEvent::Notification { machine: machine.into(), team: team.into(), text })
        }
        ToMaster::Error { text } => master.lock().unwrap().events.push(MasterEvent::Notification {
            machine: machine.into(),
            team: team.into(),
            text: format!("Command failed: {text}"),
        }),
    }
}

/// Moves frames both ways until the link ends: incoming text frames go to `on`, `rx` goes out. Returns why it
/// ended. The stream must have a short read timeout.
fn pump<T: for<'de> Deserialize<'de>>(ws: &mut WebSocket<TcpStream>, rx: &Receiver<String>, stop: &AtomicBool, mut on: impl FnMut(T)) -> String {
    let _ = ws.get_mut().set_read_timeout(Some(Duration::from_millis(200)));
    let (mut heard, mut pinged) = (Instant::now(), Instant::now());
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            let _ = ws.flush();
            return "stopped".into();
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                heard = Instant::now();
                match serde_json::from_str::<T>(&t) {
                    Ok(frame) => on(frame),
                    Err(e) => eprintln!("remote link: bad frame: {e}"),
                }
            }
            Ok(Message::Close(frame)) => return frame.map_or("closed".into(), |f| format!("closed: {}", f.reason)),
            Ok(_) => heard = Instant::now(),
            Err(e) if would_block(&e) => {}
            Err(e) => return e.to_string(),
        }
        loop {
            match rx.try_recv() {
                Ok(frame) => {
                    if let Err(e) = ws.send(Message::text(frame)) {
                        return e.to_string();
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return "replaced by a newer connection".into(),
            }
        }
        if pinged.elapsed() >= PING_EVERY {
            pinged = Instant::now();
            if let Err(e) = ws.send(Message::Ping(Default::default())) {
                return e.to_string();
            }
        }
        if heard.elapsed() >= SILENCE_LIMIT {
            return "nothing heard for 45 s".into();
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Worker

#[derive(Default)]
struct WorkerShared {
    connected: bool,
    /// Bumped on each connect, so the UI thread resends its whole state.
    generation: u64,
    /// Why the last connection failed or ended.
    error: Option<String>,
    /// Frames worth sending only on this connection (status, snapshot, transcript); dropped on disconnect.
    outbox: Vec<String>,
    /// Frames kept until sent, across reconnects (notifications, errors).
    held: VecDeque<String>,
    /// Frames from the master, for the UI thread.
    inbox: Vec<ToWorker>,
}

fn worker_loop(addr: String, hello: String, shared: Arc<Mutex<WorkerShared>>, stop: Arc<AtomicBool>) {
    let mut backoff = 1;
    while !stop.load(Ordering::Relaxed) {
        let (was_connected, why) = worker_connection(&addr, &hello, &shared, &stop);
        {
            let mut s = shared.lock().unwrap();
            s.connected = false;
            s.outbox.clear();
            s.error = Some(why);
        }
        if was_connected {
            backoff = 1;
        }
        let until = Instant::now() + Duration::from_secs(backoff);
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        backoff = (backoff * 2).min(30);
    }
}

/// One connection to the master; returns whether it got through the hello, and why it ended.
fn worker_connection(addr: &str, hello: &str, shared: &Mutex<WorkerShared>, stop: &AtomicBool) -> (bool, String) {
    let sock = match addr.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        Ok(None) => return (false, format!("{addr} resolves to nothing")),
        Err(e) => return (false, format!("{addr}: {e}")),
    };
    let stream = match TcpStream::connect_timeout(&sock, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(e) => return (false, format!("cannot reach {addr}: {e}")),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut ws = match tungstenite::client(format!("ws://{addr}/link"), stream) {
        Ok((ws, _)) => ws,
        Err(e) => return (false, format!("handshake with {addr} failed: {e}")),
    };
    if let Err(e) = ws.send(Message::text(hello)) {
        return (false, e.to_string());
    }
    {
        let mut s = shared.lock().unwrap();
        s.connected = true;
        s.generation += 1;
        s.error = None;
    }
    // Sends what the UI thread queued: this connection's frames, then the held ones, each dropped once sent.
    let forward = |ws: &mut WebSocket<TcpStream>| -> Result<(), String> {
        let (outbox, held) = {
            let mut s = shared.lock().unwrap();
            (std::mem::take(&mut s.outbox), s.held.clone())
        };
        for frame in outbox {
            ws.send(Message::text(frame)).map_err(|e| e.to_string())?;
        }
        for frame in held {
            ws.send(Message::text(frame)).map_err(|e| e.to_string())?;
            shared.lock().unwrap().held.pop_front();
        }
        Ok(())
    };
    let _ = ws.get_mut().set_read_timeout(Some(Duration::from_millis(200)));
    let (mut heard, mut pinged) = (Instant::now(), Instant::now());
    let why = loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            let _ = ws.flush();
            break "stopped".to_string();
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                heard = Instant::now();
                match serde_json::from_str::<ToWorker>(&t) {
                    Ok(frame) => shared.lock().unwrap().inbox.push(frame),
                    Err(e) => eprintln!("remote link: bad frame: {e}"),
                }
            }
            Ok(Message::Close(frame)) => break frame.map_or("the master closed the link".into(), |f| format!("the master closed the link: {}", f.reason)),
            Ok(_) => heard = Instant::now(),
            Err(e) if would_block(&e) => {}
            Err(e) => break e.to_string(),
        }
        if let Err(e) = forward(&mut ws) {
            break e;
        }
        if pinged.elapsed() >= PING_EVERY {
            pinged = Instant::now();
            if let Err(e) = ws.send(Message::Ping(Default::default())) {
                break e.to_string();
            }
        }
        if heard.elapsed() >= SILENCE_LIMIT {
            break "nothing heard from the master for 45 s".into();
        }
    };
    (true, why)
}

// ---------------------------------------------------------------------------------------------------------------
// The links of every team, run from the UI thread

enum Link {
    /// Configured, but not running: no token, or the port is taken. Retried every few seconds.
    Down { config: Config, why: String, since: Instant },
    Master(MasterLink),
    Worker(WorkerLink),
}

impl Link {
    fn config(&self) -> &Config {
        match self {
            Link::Down { config, .. } => config,
            Link::Master(m) => &m.config,
            Link::Worker(w) => &w.config,
        }
    }
}

struct MasterLink {
    config: Config,
    state: Arc<Mutex<Master>>,
    stop: Arc<AtomicBool>,
    /// Completions waiting for the master lead to run.
    completions: Vec<(QueueItem, String)>,
}

impl Drop for MasterLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct WorkerLink {
    config: Config,
    shared: Arc<Mutex<WorkerShared>>,
    stop: Arc<AtomicBool>,
    /// The connection the state below was sent on.
    generation: u64,
    sent_idle: Option<bool>,
    sent_snapshot: Option<(String, Instant)>,
    /// Where the part of each member's conversation already sent ends.
    sent_entries: HashMap<String, chat_log::End>,
    /// Tasks from the master waiting for the lead to run.
    tasks: Vec<QueueItem>,
}

impl Drop for WorkerLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl WorkerLink {
    fn push(&self, frame: &ToMaster) {
        let mut s = self.shared.lock().unwrap();
        if s.connected {
            s.outbox.push(serde_json::to_string(frame).unwrap_or_default());
        }
    }

    fn hold(&self, frame: &ToMaster) {
        let mut s = self.shared.lock().unwrap();
        s.held.push_back(serde_json::to_string(frame).unwrap_or_default());
        while s.held.len() > HELD_NOTIFICATIONS {
            s.held.pop_front();
        }
    }
}

/// Every team's link, by team id.
#[derive(Default)]
pub struct Links {
    links: HashMap<String, Link>,
    pub remotes: Remotes,
}

impl Links {
    /// Starts, restarts and stops links to match the teams' settings.
    fn sync(&mut self, teams: &[Team]) {
        self.links.retain(|id, link| {
            let retry = matches!(link, Link::Down { since, .. } if since.elapsed() >= Duration::from_secs(5));
            !retry && teams.iter().any(|t| t.id == *id && t.remote.mode != Mode::Off && t.remote == *link.config())
        });
        for team in teams.iter().filter(|t| t.remote.mode != Mode::Off) {
            if !self.links.contains_key(&team.id) {
                let link = self.start(team);
                self.links.insert(team.id.clone(), link);
            }
        }
    }

    /// Stops the team's link so the next tick starts it again, e.g. with a new token.
    pub fn restart(&mut self, team_id: &str) {
        self.links.remove(team_id);
    }

    fn start(&self, team: &Team) -> Link {
        let config = team.remote.clone();
        let token = match token(&team.id) {
            Ok(Some(t)) if !t.is_empty() => t,
            Ok(_) => return Link::Down { config, since: Instant::now(), why: "no token set".into() },
            Err(e) => return Link::Down { config, since: Instant::now(), why: e },
        };
        let stop = Arc::new(AtomicBool::new(false));
        match config.mode {
            Mode::Off => Link::Down { config, since: Instant::now(), why: "off".into() },
            Mode::Master => {
                let listener = match TcpListener::bind(("0.0.0.0", config.port)) {
                    Ok(l) => l,
                    Err(e) => return Link::Down { why: format!("cannot listen on port {}: {e}", config.port), config, since: Instant::now() },
                };
                let path = crate::team::data_dir().join("remote").join(format!("queue-{}.json", team.id));
                let state = Arc::new(Mutex::new(Master::new(&team.name, &config.machine_name(), &token, Some(path), Instant::now())));
                let (s, h, st) = (state.clone(), self.remotes.clone(), stop.clone());
                thread::spawn(move || serve(listener, s, h, st));
                Link::Master(MasterLink { config, state, stop, completions: Vec::new() })
            }
            Mode::Worker => {
                let hello = ToMaster::Hello { machine: config.machine_name(), token, team: team.name.clone() };
                let shared = Arc::new(Mutex::new(WorkerShared::default()));
                let (addr, hello, sh, st) = (config.master.trim().to_string(), serde_json::to_string(&hello).unwrap_or_default(), shared.clone(), stop.clone());
                thread::spawn(move || worker_loop(addr, hello, sh, st));
                Link::Worker(WorkerLink {
                    config,
                    shared,
                    stop,
                    generation: 0,
                    sent_idle: None,
                    sent_snapshot: None,
                    sent_entries: HashMap::new(),
                    tasks: Vec::new(),
                })
            }
        }
    }

    /// Passes a notification the user is shown for `team` on to the master, when `team` is a worker.
    pub fn forward_notification(&self, teams: &[Team], team: &str, text: &str) {
        let Some(t) = teams.iter().find(|t| t.name == team) else { return };
        if let Some(Link::Worker(w)) = self.links.get(&t.id) {
            w.hold(&ToMaster::Notification { text: text.into(), at: now_ms() });
        }
    }

    /// One line on how the team's link is doing.
    pub fn describe(&self, team: &Team) -> String {
        match self.links.get(&team.id) {
            None => "Off".into(),
            Some(Link::Down { why, .. }) => format!("Not running: {why}"),
            Some(Link::Master(m)) => {
                let s = m.state.lock().unwrap();
                let connected = s.workers.values().filter(|w| w.tx.is_some()).count();
                format!(
                    "Listening on port {}: {connected} worker(s) connected, {} queued, {} claimed, {} done",
                    m.config.port,
                    s.queue.count(QueueStatus::Queued),
                    s.queue.count(QueueStatus::Claimed),
                    s.queue.count(QueueStatus::Done)
                )
            }
            Some(Link::Worker(w)) => {
                let s = w.shared.lock().unwrap();
                match (&s.error, s.connected) {
                    (_, true) => format!("Connected to {}", w.config.master.trim()),
                    (Some(e), false) => format!("Not connected ({e}); retrying"),
                    (None, false) => format!("Connecting to {}…", w.config.master.trim()),
                }
            }
        }
    }
}

/// The team's lead is running, no agent of it is mid-turn or waiting on the user, and its task list is up to date and
/// has nothing pending or in progress. The agents must also have been at rest `before` the list was read: what one
/// did in a turn that ended after that may not be on it.
fn team_idle(team: &Team, before: &Seats, now: &Seats, list: &tasks::List) -> bool {
    let done = |s: &crate::sessions::Seat| s.exited || s.at_rest;
    now.get(&(team.name.clone(), team.lead_name())).is_some_and(|s| !s.exited)
        && now.iter().filter(|((t, _), _)| *t == team.name).all(|(k, s)| done(s) && before.get(k).is_some_and(done))
        && list.stale.is_none()
        && !list.tasks.iter().any(|t| t.status == "pending" || t.in_progress())
}

fn members_of(team: &Team, running: &crate::Running) -> Vec<RemoteMember> {
    let lead = team.lead_name();
    std::iter::once((lead.clone(), "Team lead".to_string()))
        .chain(team.members.iter().map(|m| (m.name.clone(), m.role_label().to_string())))
        .map(|(name, role)| {
            let agent = running.get(&(team.name.clone(), name.clone()));
            let busy = agent.is_some_and(|a| matches!(a.status(), Status::Working | Status::Starting));
            let activity = match agent {
                None => "stopped".into(),
                Some(a) if busy => {
                    let tool = a.log(|log| {
                        log.iter().rev().find_map(|e| match e {
                            Entry::Tool(t) => Some(t.clone()),
                            Entry::Send(a) => Some(a.summary()),
                            _ => None,
                        })
                    });
                    tool.unwrap_or_else(|| a.status().label().into())
                }
                Some(a) => a.status().label().into(),
            };
            RemoteMember { name, role, busy, activity }
        })
        .collect()
}

/// Runs every team's link for one UI tick: claims and delivers tasks, reports completions, shows the workers'
/// notifications, and on a worker, streams the team's state and runs the master's commands. `before` is what the
/// agents were doing before the task lists were read.
pub fn tick(f: &mut crate::Factory, before: &Seats) {
    f.links.sync(&f.store.teams);
    let teams = f.store.teams.clone();
    for team in &teams {
        // Read at every refresh for a team with a link.
        let Some(list) = f.board.list(team) else { continue };
        match f.links.links.get_mut(&team.id) {
            Some(Link::Master(m)) => master_tick(m, team, list, before, &mut f.running, &mut f.notifications),
            Some(Link::Worker(w)) => worker_tick(w, team, list, before, &mut f.running, &mut f.tags, &mut f.ledger, &f.planner),
            _ => {}
        }
    }
}

/// Whether an agent of the team runs. Those that could not be started or have ended keep their seat, for their chat.
fn is_running(team: &Team, running: &crate::Running) -> bool {
    running.iter().any(|((t, _), a)| *t == team.name && a.status() != Status::Exited)
}

fn running_lead<'a>(team: &Team, running: &'a mut crate::Running) -> Option<&'a mut crate::Agent> {
    running.get_mut(&(team.name.clone(), team.lead_name())).filter(|a| a.status() != Status::Exited)
}

fn master_tick(m: &mut MasterLink, team: &Team, list: &tasks::List, before: &Seats, running: &mut crate::Running, notifications: &mut Vec<(String, String, bool)>) {
    let idle = team_idle(team, before, &seats(running), list);
    let (claimed, events) = {
        let mut s = m.state.lock().unwrap();
        (if idle { s.claim_local() } else { None }, std::mem::take(&mut s.events))
    };
    if let Some(item) = claimed
        && let Some(lead) = running_lead(team, running)
    {
        lead.send(&task_prompt(&item), &[]);
    }
    for event in events {
        match event {
            MasterEvent::Completed { item, machine } => m.completions.push((item, machine)),
            MasterEvent::Notification { machine, team: from, text } => {
                let text = format!("[{machine}] {text}");
                crate::os::notify(&format!("Crewdinator: {from}"), &text, false);
                notifications.push((from, text, false));
            }
        }
    }
    if !m.completions.is_empty()
        && !crate::on_hold(running, &team.name)
        && let Some(lead) = running_lead(team, running)
    {
        for (item, machine) in m.completions.drain(..) {
            lead.send(&format!("[Remote task {} completed by {machine}] {}\n\n{}", item.id, item.subject, item.result.unwrap_or_default()), &[]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_tick(
    w: &mut WorkerLink,
    team: &Team,
    list: &tasks::List,
    before: &Seats,
    running: &mut crate::Running,
    tags: &mut HashMap<String, String>,
    ledger: &mut crate::ledger::Ledger,
    planner: &Planner,
) {
    let (connected, generation, inbox) = {
        let mut s = w.shared.lock().unwrap();
        (s.connected, s.generation, std::mem::take(&mut s.inbox))
    };
    for frame in inbox {
        match frame {
            ToWorker::Task { id, subject, description, origin } => {
                w.tasks.push(QueueItem { id, subject, description, origin, status: QueueStatus::Claimed, claimed_by: None, result: None })
            }
            ToWorker::Command { command } => {
                if let Err(text) = run_command(&w.config, team, command, running, tags, ledger, planner) {
                    w.hold(&ToMaster::Error { text });
                }
            }
        }
    }
    if !w.tasks.is_empty()
        && !crate::on_hold(running, &team.name)
        && let Some(lead) = running_lead(team, running)
    {
        for item in w.tasks.drain(..) {
            lead.send(&task_prompt(&item), &[]);
        }
    }
    if !connected {
        return;
    }
    if generation != w.generation {
        w.generation = generation;
        w.sent_idle = None;
        w.sent_snapshot = None;
        w.sent_entries.clear();
    }
    let idle = w.tasks.is_empty() && team_idle(team, before, &seats(running), list);
    if w.sent_idle != Some(idle) {
        w.push(&ToMaster::Status { idle });
        w.sent_idle = Some(idle);
    }
    let snapshot = ToMaster::Snapshot {
        tasks: list.tasks.clone(),
        stale: list.stale.clone(),
        members: members_of(team, running),
        running: is_running(team, running),
        remote_control: w.config.allow_remote_control,
    };
    let json = serde_json::to_string(&snapshot).unwrap_or_default();
    if w.sent_snapshot.as_ref().is_none_or(|(last, at)| *last != json || at.elapsed() >= SNAPSHOT_EVERY) {
        w.push(&snapshot);
        w.sent_snapshot = Some((json, Instant::now()));
    }
    for ((t, member), agent) in running.iter() {
        if *t != team.name {
            continue;
        }
        let sent = w.sent_entries.get(member);
        let (entries, reset, end) = agent.log(|log| {
            let new = sent.and_then(|end| log.after(end));
            let entries = new.unwrap_or_else(|| log.last(TRANSCRIPT_REPLAY));
            (entries.iter().map(|e| (**e).clone()).collect::<Vec<_>>(), new.is_none(), log.end())
        });
        if reset || !entries.is_empty() {
            w.push(&ToMaster::Transcript { member: member.clone(), entries, reset });
            w.sent_entries.insert(member.clone(), end);
        }
    }
}

fn run_command(
    config: &Config,
    team: &Team,
    command: Command,
    running: &mut crate::Running,
    tags: &mut HashMap<String, String>,
    ledger: &mut crate::ledger::Ledger,
    planner: &Planner,
) -> Result<(), String> {
    let machine = config.machine_name();
    if !config.allow_remote_control {
        return Err(format!("remote control is off for {} on {machine}", team.name));
    }
    let team_running = is_running(team, running);
    match command {
        Command::StartTeam if team_running => Err(format!("{} is already running on {machine}", team.name)),
        Command::StartTeam if team.members.is_empty() => Err(format!("{} has no members on {machine}", team.name)),
        Command::StartTeam => {
            // What is left of an earlier start.
            ledger.stop(Some(&team.name), running);
            crate::start_team(team, running, tags, planner);
            if is_running(team, running) {
                return Ok(());
            }
            let error = |a: &crate::Agent| a.log(|log| log.iter().find_map(|e| if let Entry::Error(text) = e { Some(text.clone()) } else { None }));
            let why = running.get(&(team.name.clone(), team.lead_name())).and_then(error).unwrap_or_else(|| "no agent could be started".into());
            Err(format!("{} was not started on {machine}: {why}", team.name))
        }
        Command::StopTeam => {
            ledger.stop(Some(&team.name), running);
            Ok(())
        }
        Command::MessageLead { text } => {
            let lead = running_lead(team, running).ok_or_else(|| format!("the lead of {} is not running on {machine}", team.name))?;
            lead.send(&text, &[]);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Settings UI

/// The token being typed on the Remote link page.
#[derive(Default)]
pub struct Form {
    token: String,
    show: bool,
}

/// What the Remote link page sets. Returns a status line after a keychain operation.
pub fn settings_ui(ui: &mut bevy_egui::egui::Ui, team: &mut Team, form: &mut Form, links: &mut Links) -> Option<String> {
    use crate::{form_row, theme};
    use bevy_egui::egui;
    let mut status = None;
    let cfg = &mut team.remote;
    crate::form(ui, "remote", |ui| {
        form_row(ui, "Mode", "", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                ui.radio_value(&mut cfg.mode, Mode::Off, "Off");
                ui.radio_value(&mut cfg.mode, Mode::Master, "Master").on_hover_text("This machine holds the queue");
                ui.radio_value(&mut cfg.mode, Mode::Worker, "Worker").on_hover_text("This machine takes tasks from a master");
            });
        });
        if cfg.mode == Mode::Off {
            return;
        }
        form_row(ui, "This machine", "", |ui| _ = ui.add(theme::field(&mut cfg.machine).hint_text(hostname()).desired_width(240.0)));
        match cfg.mode {
            Mode::Master => _ = form_row(ui, "Port", "", |ui| _ = ui.add(egui::DragValue::new(&mut cfg.port).range(1..=65535))),
            Mode::Worker => {
                form_row(ui, "Master", "", |ui| _ = ui.add(theme::field(&mut cfg.master).hint_text(format!("192.168.1.10:{DEFAULT_PORT}")).desired_width(240.0)));
                form_row(ui, "", "", |ui| _ = theme::checkbox(ui, &mut cfg.allow_remote_control, "Let the master start, stop and message this team"));
            }
            Mode::Off => {}
        }
        form_row(ui, "Token", "", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add(theme::field(&mut form.token).password(!form.show).hint_text("the same on both machines").desired_width(240.0));
                theme::checkbox(ui, &mut form.show, "Show");
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Generate").on_hover_text("Fill in a random token; save it, then enter it on the other machine").clicked() {
                    form.token = new_token();
                    form.show = true;
                }
                if ui.add_enabled(!form.token.trim().is_empty(), theme::primary(ui, "Save token")).clicked() {
                    status = Some(match set_token(&team.id, form.token.trim()) {
                        Ok(()) => {
                            form.token.clear();
                            form.show = false;
                            links.restart(&team.id);
                            "Remote link token saved".to_string()
                        }
                        Err(e) => format!("Token not saved: {e}"),
                    });
                }
            });
        });
    });
    if team.remote.mode != Mode::Off {
        ui.add_space(8.0);
        ui.label(theme::small(ui, links.describe(team)));
    }
    status
}

// ---------------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn master() -> Master {
        Master::new("Main", "main", "secret", None, Instant::now())
    }

    fn request(method: &str, path: &str, token: Option<&str>, body: &str) -> Request {
        let mut headers = HashMap::new();
        if let Some(t) = token {
            headers.insert("authorization".into(), format!("Bearer {t}"));
        }
        Request { method: method.into(), path: path.into(), headers, body: body.as_bytes().to_vec() }
    }

    #[test]
    fn a_task_goes_to_exactly_one_claimant_and_one_task_per_team() {
        let mut q = Queue::default();
        let a = q.add("first", "", "main");
        let b = q.add("second", "", "main");
        assert_eq!(q.claim_next("win").unwrap().id, a);
        // One claimed task at a time per team.
        assert!(q.claim_next("win").is_none());
        assert_eq!(q.claim_next("main").unwrap().id, b);
        assert!(q.claim_next("other").is_none());
        q.complete(&a, "win", "pushed fix-a").unwrap();
        assert!(q.claim_next("win").is_none(), "nothing left to claim");
        assert!(q.complete(&a, "win", "again").is_err());
    }

    #[test]
    fn a_team_is_idle_only_on_an_up_to_date_list_read_after_its_agents_came_to_rest() {
        let mut team = Team::new("T");
        team.members.push(crate::team::Member::new("Dev", crate::team::Role::Developer));
        // As (at rest, exited) of the lead and of Dev.
        let seats = |lead: (bool, bool), dev: (bool, bool)| -> Seats {
            let seat = |(at_rest, exited)| crate::sessions::Seat { pid: 1, at_rest, exited, ..Default::default() };
            [("T-lead", seat(lead)), ("Dev", seat(dev))].into_iter().map(|(n, s)| (("T".to_string(), n.to_string()), s)).collect()
        };
        let (rest, busy, exited) = ((true, false), (false, false), (false, true));
        let list = |status: &str, stale: Option<&str>| tasks::List {
            tasks: vec![serde_json::from_value(serde_json::json!({ "id": "1", "subject": "s", "status": status })).unwrap()],
            version: 1,
            stale: stale.map(Into::into),
            ..Default::default()
        };
        let done = list("completed", None);
        let idle = |before: Seats, now: Seats| team_idle(&team, &before, &now, &done);
        assert!(idle(seats(rest, rest), seats(rest, rest)));
        assert!(idle(seats(rest, exited), seats(rest, exited)));
        // The turn that ended after the list was read may have added tasks to it.
        assert!(!idle(seats(busy, rest), seats(rest, rest)));
        assert!(!idle(seats(rest, busy), seats(rest, exited)));
        assert!(!idle(Seats::new(), seats(rest, rest)), "started since");
        assert!(!idle(seats(rest, rest), seats(busy, rest)), "given a task since");
        assert!(!idle(seats(exited, rest), seats(exited, rest)) && !idle(Seats::new(), Seats::new()), "no lead");
        for list in [list("completed", Some("2.json: bad")), list("pending", None), list("in_progress", None)] {
            assert!(!team_idle(&team, &seats(rest, rest), &seats(rest, rest), &list), "{list:?}");
        }
    }

    #[test]
    fn idle_workers_get_tasks_once_each() {
        let mut m = master();
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        m.connect("win", tx1);
        m.connect("mac", tx2);
        let id = m.add("only", "do it", "main");
        assert!(rx1.try_recv().is_err() && rx2.try_recv().is_err(), "nobody is idle yet");
        m.set_idle("win", true);
        m.set_idle("mac", true);
        // A late idle report from the claimant must not get it a second task either.
        m.set_idle("win", true);
        let got: Vec<String> = rx1.try_iter().chain(rx2.try_iter()).collect();
        assert_eq!(got.len(), 1);
        let frame: ToWorker = serde_json::from_str(&got[0]).unwrap();
        assert_eq!(frame, ToWorker::Task { id: id.clone(), subject: "only".into(), description: "do it".into(), origin: "main".into() });
        assert!(m.claim_local().is_none(), "the master team cannot take it too");
    }

    #[test]
    fn a_gone_workers_claim_returns_to_the_queue_after_ten_minutes() {
        let t0 = Instant::now();
        let mut m = master();
        let (tx, rx) = mpsc::channel();
        let conn = m.connect("win", tx);
        m.add("task", "", "main");
        m.set_idle("win", true);
        assert_eq!(rx.try_iter().count(), 1);
        m.disconnect("win", conn, t0);
        m.release_stale(t0 + Duration::from_secs(9 * 60));
        assert!(m.claim_local().is_none(), "still claimed after 9 minutes");
        m.release_stale(t0 + RELEASE_AFTER);
        assert_eq!(m.claim_local().unwrap().subject, "task");
    }

    #[test]
    fn a_reconnect_keeps_the_claim_and_a_stale_disconnect_is_ignored() {
        let t0 = Instant::now();
        let mut m = master();
        let (tx, _rx) = mpsc::channel();
        let old = m.connect("win", tx);
        m.add("task", "", "main");
        m.set_idle("win", true);
        let (tx, _rx2) = mpsc::channel();
        m.connect("win", tx);
        m.disconnect("win", old, t0);
        m.release_stale(t0 + RELEASE_AFTER * 2);
        assert!(m.workers["win"].tx.is_some());
        assert!(m.queue.has_claim("win"));
    }

    #[test]
    fn the_queue_survives_a_restart_and_old_claims_expire() {
        let dir = std::env::temp_dir().join(format!("crewdinator-remote-test-{}", std::process::id()));
        let path = dir.join("queue.json");
        let t0 = Instant::now();
        let mut m = Master::new("Main", "main", "s", Some(path.clone()), t0);
        let (tx, _rx) = mpsc::channel();
        m.connect("win", tx);
        m.add("one", "d1", "main");
        m.add("two", "d2", "win");
        m.set_idle("win", true);
        drop(m);
        let mut m = Master::new("Main", "main", "s", Some(path), t0);
        assert_eq!(m.queue.items.len(), 2);
        assert_eq!(m.queue.items[0].claimed_by.as_deref(), Some("win"));
        assert_eq!(m.queue.add("three", "", "main"), "q-3");
        // The worker never came back after the restart.
        m.release_stale(t0 + RELEASE_AFTER);
        assert_eq!(m.claim_local().unwrap().subject, "one");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn http_routes_follow_the_contract() {
        let m = Mutex::new(master());
        let hub = Remotes::default();
        assert_eq!(http(&m, &hub, &request("GET", "/queue", None, "")).0, 401);
        assert_eq!(http(&m, &hub, &request("GET", "/queue", Some("wrong"), "")).0, 401);
        let (code, body) = http(&m, &hub, &request("POST", "/queue", Some("secret"), r#"{"subject":"Fix it","description":"details","origin":"main"}"#));
        assert_eq!((code, body.as_str()), (200, r#"{"id":"q-1"}"#));
        let (code, body) = http(&m, &hub, &request("GET", "/queue", Some("secret"), ""));
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            list,
            serde_json::json!([{ "id": "q-1", "subject": "Fix it", "description": "details", "origin": "main", "status": "queued", "claimed_by": null, "result": null }])
        );
        let (code, _) = http(&m, &hub, &request("POST", "/queue/q-1/complete", Some("secret"), r#"{"machine":"win","result":"branch fix-it"}"#));
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&http(&m, &hub, &request("GET", "/queue", Some("secret"), "")).1).unwrap();
        assert_eq!((list[0]["status"].as_str(), list[0]["claimed_by"].as_str(), list[0]["result"].as_str()), (Some("done"), Some("win"), Some("branch fix-it")));
        assert_eq!(http(&m, &hub, &request("POST", "/queue/q-9/complete", Some("secret"), "{}")).0, 404);
        assert_eq!(http(&m, &hub, &request("POST", "/queue", Some("secret"), "{}")).0, 400);
        let events = &m.lock().unwrap().events;
        assert!(matches!(&events[..], [MasterEvent::Completed { machine, .. }] if machine == "win"));
    }

    #[test]
    fn the_master_lead_lists_and_commands_its_worker_teams() {
        let m = Mutex::new(master());
        let hub = Remotes::default();
        let get = |hub: &Remotes| -> serde_json::Value { serde_json::from_str(&http(&m, hub, &request("GET", "/remotes", Some("secret"), "")).1).unwrap() };
        assert_eq!(http(&m, &hub, &request("GET", "/remotes", None, "")).0, 401);
        assert_eq!(get(&hub), serde_json::json!([]));
        // A worker team connects, stopped, with remote control on; one task is queued.
        let (tx, rx) = mpsc::channel();
        m.lock().unwrap().connect("win pc", tx.clone());
        {
            let mut h = hub.0.lock().unwrap();
            h.senders.insert(("win pc".into(), "My App".into()), tx);
            let s = h.snapshot("win pc", "My App", "Main");
            s.connected = true;
            s.last_seen = now_ms();
            s.remote_control = true;
            s.members = vec![RemoteMember { name: "My App-lead".into(), role: "Team lead".into(), busy: false, activity: "stopped".into() }];
        }
        let id = m.lock().unwrap().add("queued", "d", "main");
        let list = get(&hub);
        assert_eq!(
            (&list[0]["machine"], &list[0]["team"], &list[0]["connected"], &list[0]["running"], &list[0]["idle"], &list[0]["remote_control"], &list[0]["task"]),
            (&"win pc".into(), &"My App".into(), &true.into(), &false.into(), &false.into(), &true.into(), &serde_json::Value::Null)
        );
        assert_eq!(list[0]["members"][0]["activity"], "stopped");

        let command = |path: &str, body: &str| http(&m, &hub, &request("POST", path, Some("secret"), body));
        assert_eq!(command("/remotes/win%20pc/My%20App/command", r#"{"action":"start_team"}"#).0, 200);
        let frame: ToWorker = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(frame, ToWorker::Command { command: Command::StartTeam });
        assert_eq!(command("/remotes/win%20pc/My%20App/command", r#"{"action":"message_lead","text":"go"}"#).0, 200);
        assert!(matches!(serde_json::from_str(&rx.try_recv().unwrap()).unwrap(), ToWorker::Command { command: Command::MessageLead { text } } if text == "go"));
        assert_eq!(command("/remotes/win%20pc/My%20App/command", r#"{"action":"message_lead"}"#).0, 400);
        assert_eq!(command("/remotes/win%20pc/My%20App/command", r#"{"action":"explode"}"#).0, 400);
        assert_eq!(command("/remotes/mac/My%20App/command", r#"{"action":"start_team"}"#).0, 404);

        // Once started and idle it gets the task, and the listing shows it holding it.
        m.lock().unwrap().set_idle("win pc", true);
        assert!(matches!(serde_json::from_str(&rx.try_recv().unwrap()).unwrap(), ToWorker::Task { id: got, .. } if got == id));
        hub.0.lock().unwrap().snapshot("win pc", "My App", "Main").running = true;
        let list = get(&hub);
        assert_eq!((&list[0]["running"], &list[0]["task"]["id"], &list[0]["task"]["subject"]), (&true.into(), &id.clone().into(), &"queued".into()));

        // Remote control off: the lead is told to have the user do it.
        hub.0.lock().unwrap().snapshot("win pc", "My App", "Main").remote_control = false;
        let (code, body) = command("/remotes/win%20pc/My%20App/command", r#"{"action":"stop_team"}"#);
        assert!(code == 409 && body.contains("by hand"), "{body}");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_team_the_master_stops_keeps_what_its_agents_used() {
        use crate::ledger::tests::{Records, result};
        let (lists, records) = (tasks::tests::Lists::new("remote-stop"), Records::new("remote-stop"));
        let mut team = Team::new("T");
        team.remote.allow_remote_control = true;
        let (teams, mut ledger, mut board) = ([team.clone()], records.ledger(), lists.board());
        let mut running = crate::Running::from([(("T".into(), team.lead_name()), crate::Agent::fake(61, "T-lead-ab12"))]);
        ledger.collect(&teams, &running);
        board.refresh(&teams, 0, &seats(&running), &HashMap::new());
        ledger.refresh(&teams, 0, &board, &running, Instant::now(), |_| true);
        running.values().for_each(|a| a.replay(Some(&result("l1", 0.25, 0.25))));
        run_command(&team.remote, &team, Command::StopTeam, &mut running, &mut HashMap::new(), &mut ledger, &Planner::default()).unwrap();
        assert!(running.is_empty());
        let runs = records.read(&team).runs;
        assert!(runs.len() == 1 && runs[0].end == crate::ledger::End::Stopped && (runs[0].total().cost_usd - 0.25).abs() < 1e-9);
    }

    #[test]
    fn a_team_whose_agents_all_failed_to_start_can_be_started_again() {
        let mut team = Team::new("T");
        team.members.push(crate::team::Member::new("Dev", crate::team::Role::Developer));
        team.remote.allow_remote_control = true;
        // Nothing starts in a folder that is not there.
        team.directory = std::env::temp_dir().join(format!("crewdinator-missing-{}", std::process::id())).display().to_string();
        let records = crate::ledger::tests::Records::new("remote-start");
        let (mut running, mut ledger) = (crate::Running::new(), records.ledger());
        for _ in 0..2 {
            let why = run_command(&team.remote, &team, Command::StartTeam, &mut running, &mut HashMap::new(), &mut ledger, &Planner::default()).unwrap_err();
            assert!(why.starts_with("T was not started on ") && why.contains("T-lead could not be started: "), "{why}");
            assert!(running.len() == 2 && !is_running(&team, &running));
        }
        running.insert(("T".into(), "Dev".into()), crate::Agent::fake(62, "Dev"));
        assert!(is_running(&team, &running));
        let why = run_command(&team.remote, &team, Command::StartTeam, &mut running, &mut HashMap::new(), &mut ledger, &Planner::default()).unwrap_err();
        assert!(why.contains("is already running on "), "{why}");
    }

    #[test]
    fn path_segments_are_percent_decoded() {
        assert_eq!(percent_decode("My%20App"), "My App");
        assert_eq!(percent_decode("caf%C3%A9-1"), "café-1");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn frames_round_trip_with_their_wire_names() {
        let frames = [
            ToMaster::Hello { machine: "win".into(), token: "t".into(), team: "T".into() },
            ToMaster::Status { idle: true },
            ToMaster::Snapshot {
                tasks: vec![serde_json::from_str(r#"{"id":"1","subject":"s","status":"pending","blockedBy":[]}"#).unwrap()],
                stale: None,
                members: vec![RemoteMember { name: "Dev".into(), role: "Developer".into(), busy: true, activity: "Bash: cargo build".into() }],
                running: true,
                remote_control: false,
            },
            ToMaster::Transcript { member: "Dev".into(), entries: vec![Entry::User("hi".into()), Entry::Incoming { from: "Lead".into(), text: "go".into() }], reset: true },
            ToMaster::Complete { id: "q-1".into(), result: "done".into() },
            ToMaster::Notification { text: "PR created".into(), at: 5 },
            ToMaster::Error { text: "no".into() },
        ];
        for f in &frames {
            let back: ToMaster = serde_json::from_str(&serde_json::to_string(f).unwrap()).unwrap();
            match (f, &back) {
                (ToMaster::Snapshot { members, running, .. }, ToMaster::Snapshot { members: m2, tasks, running: r2, .. }) => {
                    assert!(members == m2 && tasks[0].id == "1" && running == r2)
                }
                _ => assert_eq!(*f, back),
            }
        }
        assert_eq!(serde_json::to_value(&frames[1]).unwrap(), serde_json::json!({ "type": "status", "idle": true }));
        let to_worker = [
            ToWorker::Task { id: "q-1".into(), subject: "s".into(), description: "d".into(), origin: "main".into() },
            ToWorker::Command { command: Command::StartTeam },
            ToWorker::Command { command: Command::MessageLead { text: "hello".into() } },
        ];
        for f in &to_worker {
            assert_eq!(serde_json::from_str::<ToWorker>(&serde_json::to_string(f).unwrap()).unwrap(), *f);
        }
        assert_eq!(serde_json::to_value(&to_worker[2]).unwrap(), serde_json::json!({ "type": "command", "action": "message_lead", "text": "hello" }));
    }

    #[test]
    fn snapshots_of_older_peers_are_understood_and_the_reverse() {
        // What a 0.2.1 worker sends.
        let old = r#"{"type":"snapshot","tasks":[{"id":"1","subject":"s","description":"","status":"pending","owner":null,"blockedBy":[]}],"members":[],"running":true,"remote_control":false}"#;
        let frame: ToMaster = serde_json::from_str(old).unwrap();
        assert!(matches!(&frame, ToMaster::Snapshot { tasks, stale: None, .. } if tasks[0].metadata.is_null()));
        // A whole list without metadata goes out as it always did; what is new is only in extra keys.
        assert_eq!(serde_json::to_string(&frame).unwrap(), old);
        let ToMaster::Snapshot { tasks, members, running, remote_control, .. } = frame else { unreachable!() };
        let partial = ToMaster::Snapshot { tasks, stale: Some("2.json: bad".into()), members, running, remote_control };
        let hub = Remotes::default();
        on_frame(serde_json::from_str(&serde_json::to_string(&partial).unwrap()).unwrap(), "win", "T", "Main", &Mutex::new(master()), &hub);
        assert_eq!((hub.snapshots()[0].tasks.len(), hub.snapshots()[0].stale.as_deref()), (1, Some("2.json: bad")));
    }

    #[test]
    fn nobody_is_on_the_task_of_a_remote_agent_that_is_stopped() {
        let lists = crate::tasks::tests::Lists::new("remote-list");
        let records = crate::ledger::tests::Records::new("remote-list");
        let store = crate::team::Store { teams: vec![Team::new("Main")], ..Default::default() };
        let mut f = crate::Factory::of(store, lists.board(), records.ledger(), crate::worktree::Workspaces::new(records.0.join("worktrees")));
        (f.view, f.chat_with) = (crate::View::Chat, crate::remote_view::key("pc", "T", "Dev"));
        let hub = Remotes::default();
        for (activity, on_it) in [("stopped", false), ("working", true)] {
            {
                let mut hub = hub.0.lock().unwrap();
                let s = hub.snapshot("pc", "T", "Main");
                (s.connected, s.running) = (true, true);
                s.members = [("T-lead", "idle"), ("Dev", activity)].map(|(name, activity)| RemoteMember { name: name.into(), role: String::new(), busy: false, activity: activity.into() }).into();
                s.tasks = vec![serde_json::from_str(r#"{"id":"1","subject":"Fix login","status":"in_progress","owner":"Dev"}"#).unwrap()];
            }
            let texts = crate::worktree::tests::draw(&bevy_egui::egui::Context::default(), 400.0, None, |ui| crate::task_panel(ui, &mut f, Some(&hub)));
            assert!(texts.iter().any(|(_, t)| t == "#1 Fix login") && texts.iter().any(|(_, t)| t == "Dev is on it") == on_it, "{activity}: {texts:?}");
        }
    }

    #[test]
    fn the_lead_gets_the_task_in_the_agreed_format() {
        let item = QueueItem {
            id: "q-3".into(),
            subject: "Fix login".into(),
            description: "It crashes.".into(),
            origin: "main".into(),
            status: QueueStatus::Claimed,
            claimed_by: None,
            result: None,
        };
        assert_eq!(
            task_prompt(&item),
            "[Remote task q-3 from main] Fix login\n\nIt crashes.\n\nWhen it is done, call the complete_task tool with id q-3 and a result summary that names the branch you pushed."
        );
    }

    fn worker_link(shared: Arc<Mutex<WorkerShared>>) -> WorkerLink {
        WorkerLink {
            config: Config::default(),
            shared,
            stop: Default::default(),
            generation: 0,
            sent_idle: None,
            sent_snapshot: None,
            sent_entries: HashMap::new(),
            tasks: Vec::new(),
        }
    }

    #[test]
    fn a_replaced_conversation_of_equal_length_shows_whole_on_the_master() {
        use crate::chat_log::{View, tests::{drawn, entry, numbers}};
        use bevy_egui::egui::{Event, Key, Modifiers};
        let shared = Arc::new(Mutex::new(WorkerShared { connected: true, generation: 1, ..Default::default() }));
        let mut link = worker_link(shared.clone());
        let (team, master, hub) = (Team::new("T"), Mutex::new(master()), Remotes::default());
        let mut tick = |running: &mut crate::Running| {
            worker_tick(&mut link, &team, &tasks::List::default(), &seats(running), running, &mut HashMap::new(), &mut crate::ledger::Ledger::new(std::env::temp_dir().join("crewdinator-unused")), &Planner::default());
            for frame in std::mem::take(&mut shared.lock().unwrap().outbox) {
                on_frame(serde_json::from_str(&frame).unwrap(), "win", "T", "Main", &master, &hub);
            }
        };
        let agent = |pid: u32, range: std::ops::Range<usize>| {
            let agent = crate::Agent::fake(pid, "Dev");
            agent.preload(range.map(entry).collect());
            HashMap::from([(("T".to_string(), "Dev".to_string()), agent)])
        };
        // The master's chat of Dev: what is in view last, and all of its text.
        let mut chat = crate::tests::Log::showing(View::live());
        let mut shown = || {
            hub.transcript("win", "T", "Dev", |log| chat.view.follow(log));
            chat.frame(vec![crate::tests::Log::key(Key::Escape, Modifiers::NONE)]);
            let last = chat.text.iter().flat_map(|(_, t)| numbers(t)).last().unwrap();
            chat.frame(vec![crate::tests::Log::key(Key::A, Modifiers::COMMAND)]);
            chat.frame(vec![Event::Copy]);
            (last, numbers(chat.copied.as_deref().unwrap_or_default()))
        };

        let mut running = agent(31, 0..300);
        tick(&mut running);
        assert_eq!(shown(), (299, drawn(100..300)), "the last part, on connecting");
        for i in 300..306 {
            running.values().next().unwrap().note(format!("Note i{i:05}"));
            tick(&mut running);
        }
        tick(&mut running);
        assert_eq!(shown(), (305, [drawn(100..300), (300..306).collect()].concat()), "then each entry once");

        // Another conversation as long as this one, while connected.
        running = agent(32, 1000..1306);
        tick(&mut running);
        assert_eq!(shown(), (1305, drawn(1106..1306)));
        // And one that came while the link was down.
        shared.lock().unwrap().connected = false;
        running = agent(33, 2000..2306);
        tick(&mut running);
        assert_eq!(shown().0, 1305, "nothing new yet");
        {
            let mut s = shared.lock().unwrap();
            (s.connected, s.generation) = (true, 2);
        }
        tick(&mut running);
        assert_eq!(shown(), (2305, drawn(2106..2306)));
        running.values().next().unwrap().note("Note i02308".into());
        tick(&mut running);
        assert_eq!(shown(), (2308, [drawn(2106..2306), vec![2308]].concat()));
    }

    #[test]
    fn an_agent_restarted_with_its_chat_goes_on_from_there_on_the_master() {
        use crate::chat_log::tests::{all, entry, numbers};
        let shared = Arc::new(Mutex::new(WorkerShared { connected: true, generation: 1, ..Default::default() }));
        let mut link = worker_link(shared.clone());
        let (team, master, hub) = (Team::new("T"), Mutex::new(master()), Remotes::default());
        let key = ("T".to_string(), "Dev".to_string());
        let mut tick = |running: &mut crate::Running| {
            worker_tick(&mut link, &team, &tasks::List::default(), &seats(running), running, &mut HashMap::new(), &mut crate::ledger::Ledger::new(std::env::temp_dir().join("crewdinator-unused")), &Planner::default());
            let mut resets = Vec::new();
            for frame in std::mem::take(&mut shared.lock().unwrap().outbox) {
                let frame = serde_json::from_str(&frame).unwrap();
                if let ToMaster::Transcript { reset, .. } = &frame {
                    resets.push(*reset);
                }
                on_frame(frame, "win", "T", "Main", &master, &hub);
            }
            let mut held = Vec::new();
            hub.transcript("win", "T", "Dev", |log| held = log.iter().flat_map(|e| numbers(&serde_json::to_string(e).unwrap())).collect());
            (resets, held)
        };
        let agent = |pid: u32, chat: Log| {
            let agent = crate::Agent::fake(pid, "Dev");
            agent.preload(chat);
            HashMap::from([(key.clone(), agent)])
        };
        // As `restart_seat` does it.
        let restart = |running: &crate::Running, pid: u32, why: usize| {
            let mut chat = running[&key].log(Log::fork);
            chat.push(Entry::Tool(format!("i{why:05}")));
            agent(pid, chat)
        };

        let mut running = agent(41, Log::default());
        assert_eq!(tick(&mut running), (vec![true], vec![]));
        // A long chat put on an agent that had none: only its last part, as on connecting.
        running = agent(42, (0..300).map(entry).collect());
        assert_eq!(tick(&mut running), (vec![true], all(100..300)));
        for i in 300..600 {
            running[&key].note(format!("i{i:05}"));
        }
        let sent: Vec<usize> = all(100..300).into_iter().chain(300..600).collect();
        assert_eq!(tick(&mut running), (vec![false], sent.clone()));

        running = restart(&running, 43, 600);
        assert_eq!(tick(&mut running), (vec![false], [sent.clone(), vec![600]].concat()));
        // Twice before the next tick, with a last word in between.
        running = restart(&running, 44, 601);
        running[&key].note("i00602".into());
        running = restart(&running, 45, 603);
        assert_eq!(tick(&mut running), (vec![false], [sent.clone(), (600..604).collect()].concat()));
        assert_eq!(tick(&mut running), (vec![], [sent, (600..604).collect()].concat()));

        // The same words, but in another conversation.
        running = agent(46, (0..700).map(entry).collect());
        assert_eq!(tick(&mut running), (vec![true], all(500..700)));
    }

    #[test]
    fn a_worker_and_master_talk_over_a_real_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let master = Arc::new(Mutex::new(master()));
        let hub = Remotes::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (m, h, s) = (master.clone(), hub.clone(), stop.clone());
        thread::spawn(move || serve(listener, m, h, s));
        master.lock().unwrap().add("over the wire", "d", "main");

        let shared = Arc::new(Mutex::new(WorkerShared::default()));
        let hello = serde_json::to_string(&ToMaster::Hello { machine: "win".into(), token: "secret".into(), team: "T".into() }).unwrap();
        let (sh, st) = (shared.clone(), stop.clone());
        let a = addr.clone();
        thread::spawn(move || worker_loop(a, hello, sh, st));
        let wait = |what: &str, cond: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !cond() {
                assert!(Instant::now() < until, "timed out waiting for {what}");
                thread::sleep(Duration::from_millis(20));
            }
        };
        wait("connect", &|| shared.lock().unwrap().connected);
        {
            let mut s = shared.lock().unwrap();
            s.outbox.push(serde_json::to_string(&ToMaster::Status { idle: true }).unwrap());
            s.held.push_back(serde_json::to_string(&ToMaster::Notification { text: "hi".into(), at: 1 }).unwrap());
        }
        wait("task", &|| !shared.lock().unwrap().inbox.is_empty());
        assert!(matches!(&shared.lock().unwrap().inbox[0], ToWorker::Task { subject, .. } if subject == "over the wire"));
        wait("notification", &|| !master.lock().unwrap().events.is_empty());
        hub.send_command("win", "T", Command::StopTeam).unwrap();
        wait("command", &|| shared.lock().unwrap().inbox.len() == 2);
        assert!(hub.snapshots()[0].connected);

        // A wrong token is turned away.
        let bad = Arc::new(Mutex::new(WorkerShared::default()));
        let hello = serde_json::to_string(&ToMaster::Hello { machine: "x".into(), token: "nope".into(), team: "T".into() }).unwrap();
        let (connected, why) = worker_connection(&addr, &hello, &bad, &AtomicBool::new(false));
        assert!(connected && why.contains("bad token"), "{why}");
        stop.store(true, Ordering::Relaxed);
    }
}
