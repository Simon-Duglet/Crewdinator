//! Git worktrees: a branch and folder of its own for each task, and a checkout of the finished commit for whoever
//! checks it. The folders are in `~/.crewdinator/worktrees/<team id>/`, their records next to it in `<team id>.json`: ids,
//! subjects, names, paths and commits only. Git runs on a thread, one call at a time per team. Nothing here merges,
//! forces or prunes, and only a click removes something.
use crate::runner::Status;
use crate::theme::{self, NodeState};
use crate::sessions::Places;
use crate::tasks::{Board, List, Task};
use crate::team::{Member, Team, is_task, write_atomic};
use crate::{Running, live, state_color};
use bevy_egui::egui;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What a Git call may take that only reads, and one that writes a folder's files and runs the user's hooks.
const READ: Duration = Duration::from_secs(30);
const WRITE: Duration = Duration::from_secs(600);

/// How often the workspaces of a running team, and of one that is only displayed, are looked at.
const LOOK_RUNNING: Duration = Duration::from_secs(5);
const LOOK_SHOWN: Duration = Duration::from_secs(30);

const NO_DIRECTORY: &str = "the team has no directory";

/// A task, as (id, subject) like a session's completed ones: the id alone may be a later task's. `Book::rename`
/// follows a subject that is edited.
type Key = (String, String);

/// Where an agent does a task.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// In the team folder, as without worktrees.
    Off,
    /// Being made: ask again at the next refresh.
    Preparing,
    Ready(Spot),
    /// Not before `help` did something about it.
    Paused { why: String, help: Help },
}

/// The folder an agent is started in for a task.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spot {
    pub cwd: String,
    /// Tells the agent what that folder is.
    pub note: String,
    /// What it is in a few words, for the user.
    pub name: String,
}

/// Who can end a pause.
#[derive(Clone, Debug, PartialEq)]
pub enum Help {
    /// It ends when the task with this id is completed.
    Task(String),
    /// It ends when a teammate is done in the worktree they share.
    Turn,
    /// The lead: the task, or what a teammate left behind, is not in order.
    Lead,
    /// The user: Git or the disk is in the way.
    User,
}

impl Spot {
    /// The team folder, for a task without a worktree.
    fn team_folder(team: &Team, note: String) -> Self {
        Self { cwd: team.working_dir(), note, name: "in the team folder".into() }
    }

    /// The team folder, for a task that `m` began there before it could get a worktree.
    pub fn begun(team: &Team, m: &Member, task: &Task) -> Self {
        let verdict = if checks(m, task) { verdict(None) } else { String::new() };
        let note = format!("Task #{} was begun in the team folder, {}, without a worktree of its own, and is finished there.{verdict}", task.id, team.working_dir());
        Self::team_folder(team, note)
    }
}

/// Whether `m` does the task to check the work of others.
pub fn checks(m: &Member, task: &Task) -> bool {
    crate::presets::verifies(m.role_label()) || task.linked("reviews").is_some()
}

/// Where the verdict of a check goes; `of`: the id of the task it is of, if known.
fn verdict(of: Option<&str>) -> String {
    let on = of.map_or("If you check a task of someone else, record your verdict on that task".into(), |of| format!("Record your verdict on task #{of}"));
    format!(" {on}, not on your own, with this call: TaskUpdate {{\"taskId\": \"{}\", \"metadata\": {{\"qa\": \"pass\"}}}}, or \"fail\" instead of \"pass\".", of.unwrap_or("<its id>"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Workspace {
    /// The task it was made for, then the follow-ups that go on in it.
    tasks: Vec<Key>,
    path: PathBuf,
    /// The top folder of the checkout the team folder is in, and the team folder's place in it. Empty until planned.
    repo: PathBuf,
    prefix: String,
    kind: Kind,
    /// The commit the branch was made at, or the one checked out for a review. Empty until planned.
    commit: String,
    /// The one that was checked out there last. Nobody made that commit there.
    #[serde(default)]
    checkout: String,
    state: State,
    /// It was ready once, so its branch must exist.
    made: bool,
    /// The ids of its tasks that were completed when last seen.
    done: BTreeSet<String>,
    /// Those that were given the folder, and since then neither completed nor made to wait again.
    #[serde(default)]
    placed: BTreeSet<String>,
    /// Its tasks were cleared from the list: a new one that looks the same is another task.
    #[serde(default)]
    cleared: bool,
    /// None of its tasks is on the team's list.
    #[serde(skip)]
    unlisted: bool,
    /// The id of one of them that somebody is at: in progress, and given the folder.
    #[serde(skip)]
    active: Option<String>,
    /// Counts the completions, to tell a look from before the last one.
    #[serde(skip)]
    round: u32,
    /// Nobody worked there since it was last set up.
    #[serde(skip)]
    fresh: bool,
    /// Since the app started, Git was seen to work there, on the task's branch.
    #[serde(skip)]
    sound: bool,
    /// As of the last look, or why that failed.
    #[serde(skip)]
    seen: Option<Result<Seen, String>>,
    /// The `round` it was in then.
    #[serde(skip)]
    seen_in: u32,
    /// Why the last cleanup stopped.
    #[serde(skip)]
    refused: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Kind {
    /// A branch to work on.
    Work {
        /// Empty until planned.
        branch: String,
        /// Where its completed tasks, by id, were finished: what a check of one is of, and what others build on.
        #[serde(default)]
        finished: BTreeMap<String, Finished>,
        /// Where the last one was.
        #[serde(default)]
        settled: Option<String>,
        /// The branch's last known commit, for when the branch is gone or not looked at yet.
        last: Option<String>,
        verdicts: Vec<Verdict>,
    },
    /// A checkout on no branch, of the finished work of a task or of what the team folder is at.
    Review { of: Option<Key> },
}

impl Default for Kind {
    fn default() -> Self {
        Kind::Work { branch: String::new(), finished: BTreeMap::new(), settled: None, last: None, verdicts: Vec::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Finished {
    commit: String,
    /// Nothing was committed for it: the branch was made there, or a task was finished there last.
    empty: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Verdict {
    /// The id of the task that was checked.
    task: String,
    by: String,
    pass: bool,
    /// What the checkout was at.
    commit: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
enum State {
    /// To be planned, made or moved.
    #[default]
    Making,
    Ready,
    Failed {
        /// Not saved: it may quote what a hook printed.
        #[serde(skip, default = "failed_before")]
        why: String,
        /// Its branch is gone, so trying again makes a new one.
        gone: bool,
    },
    /// The user chose the team folder for it.
    TeamFolder,
}

fn failed_before() -> String {
    "It could not be set up before Crewdinator was restarted.".into()
}

/// What Git says of a workspace.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    /// The branch's commit; None when there is no such branch, or for a review.
    head: Option<String>,
    /// The branch is in what the team folder is at.
    merged: bool,
    /// Those commits at which its tasks were finished that are.
    landed: Vec<String>,
    /// None when the folder is gone.
    folder: Option<Folder>,
}

#[derive(Clone, Debug, PartialEq)]
struct Folder {
    /// The branch it is on; None = no branch.
    on: Option<String>,
    head: String,
    /// Files with changes that are not committed, new ones included.
    changes: usize,
    /// Those that Git tracks.
    tracked: usize,
}

#[derive(Clone, Debug, PartialEq)]
enum Job {
    /// Plans, makes or moves the workspace at this path.
    Setup(PathBuf),
    Look,
    /// Removes the folder, and the branch too if `branch`.
    Remove { path: PathBuf, branch: bool },
}

enum Done {
    Planned { repo: PathBuf, prefix: String, branch: String, commit: String, made: bool },
    /// With what the team folder is at by then.
    Made(Repo),
    /// The branch it had is gone.
    Gone,
    /// `files`: whether anything in the team folder is committed.
    Looked { repo: Repo, files: bool, seen: Vec<Result<Seen, String>> },
    Removed,
}

/// The top folder of the team folder's checkout and the commit that is at, or why there can be no worktrees for it.
type Repo = Result<(PathBuf, String), String>;

/// A job on its thread, with the workspaces as they were when it started.
struct Busy {
    job: Job,
    was: Vec<Workspace>,
    dir: String,
    thread: JoinHandle<Result<Done, String>>,
}

/// One team's workspaces.
#[derive(Default, Serialize, Deserialize)]
struct Book {
    workspaces: Vec<Workspace>,
    /// Where the folders are.
    #[serde(skip)]
    dir: PathBuf,
    /// Why the records cannot be read; nothing is made or saved until they can.
    #[serde(skip)]
    lost: Option<String>,
    #[serde(skip)]
    unsaved: Option<String>,
    #[serde(skip)]
    queue: VecDeque<Job>,
    #[serde(skip)]
    busy: Option<Busy>,
    /// When the last look started; None = look now.
    #[serde(skip)]
    looked: Option<Instant>,
    /// What the last look said of the team folder, by that folder.
    #[serde(skip)]
    repo: Option<(String, Repo)>,
    /// Whether worktrees are of use in the team folder, by that folder, and the folder the team's default was last set for.
    #[serde(skip)]
    fits: Option<(String, bool)>,
    #[serde(skip)]
    default_for: Option<String>,
    /// The user has an agent of the team paused: no worktree is made until they set it going again.
    #[serde(skip)]
    on_hold: bool,
    /// The subjects by task id when the list was last followed, and which list that was.
    #[serde(skip)]
    subjects: (String, HashMap<String, String>),
    /// Why the tasks that were last asked for cannot be started, by id.
    #[serde(skip)]
    paused: HashMap<String, String>,
}

pub struct Workspaces {
    dir: PathBuf,
    /// By team id.
    books: HashMap<String, Book>,
}

fn key(task: &Task) -> Key {
    (task.id.clone(), task.subject.clone())
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// `text` as part of a folder's or a branch's name.
fn slug(text: &str) -> String {
    let words: Vec<String> = text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase).collect();
    let mut slug = words.join("-");
    slug.truncate(40);
    slug.trim_end_matches('-').into()
}

/// `name`, or `name-2`, `name-3`… when that is taken.
fn free(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let numbered = (2..).map(|n| format!("{name}-{n}"));
    std::iter::once(name.to_string()).chain(numbered).find(|n| !taken(n)).expect("endless")
}

/// Worded without a plural, at the end of a reason: another number is not another reason.
fn files(n: usize) -> String {
    format!("uncommitted files: {n}")
}

/// Work on another branch that a task builds on.
struct Built {
    task: String,
    commit: String,
    branch: String,
}

/// Tells the agent what to bring in before it starts: the work its task builds on, and what the team folder is at if that
/// is not `made`, where its branch was made. Git knows whether it is there already.
fn bring(builds: &[Built], head: Option<&str>, made: &str) -> String {
    let works = builds.iter().map(|b| (format!(" It builds on the work of task #{} (commit {} of branch {}).", b.task, short(&b.commit), b.branch), b.commit.as_str()));
    let moved = head.filter(|h| *h != made).map(|h| (format!(" The team folder has moved on to commit {}.", short(h)), h));
    let (what, merges): (String, Vec<String>) = works.chain(moved).map(|(what, commit)| (what, format!("`git merge {commit}`"))).unzip();
    if merges.is_empty() {
        return what;
    }
    format!("{what} Before you start, run {} here. Git says so if it is there already. Conflicts are yours to resolve.", merges.join(" and "))
}

impl Workspace {
    fn has(&self, task: &Task) -> bool {
        !self.cleared && self.tasks.iter().any(|t| is_task(t, task))
    }

    /// Where its agents run: the team folder's place in the checkout.
    fn cwd(&self) -> PathBuf {
        if self.prefix.is_empty() { self.path.clone() } else { self.path.join(&self.prefix) }
    }

    /// Leaves out the tasks that `keep` is false for. One without any other stays on record for what is in it.
    fn keep_tasks(&mut self, keep: impl Fn(&str) -> bool) {
        if self.tasks.iter().any(|(id, _)| keep(id)) {
            self.tasks.retain(|(id, _)| keep(id));
        } else {
            self.cleared = true;
        }
    }

    /// Whether no work would be left behind by not going on in it; None = not looked at yet.
    fn unused(&self) -> Option<bool> {
        let Kind::Work { last, .. } = &self.kind else { return Some(true) };
        if !self.made {
            return Some(true);
        }
        let clean = matches!(self.seen.as_ref()?, Ok(Seen { folder, .. }) if folder.as_ref().is_none_or(|f| f.changes == 0));
        Some(clean && last.as_ref().is_none_or(|c| *c == self.commit))
    }

    /// The ids of its completed tasks for which it is not certain yet at which commit they were finished.
    fn waiting(&self) -> impl Iterator<Item = &String> {
        self.done.iter().filter(|id| self.made && self.state != State::TeamFolder && matches!(&self.kind, Kind::Work { finished, .. } if !finished.contains_key(*id)))
    }

    /// Why the finished work of the task `id` cannot be checked or merged yet.
    fn unready(&self, id: &str) -> Option<(String, Help)> {
        self.hold().filter(|_| self.waiting().any(|w| w == id))
    }

    /// Why that is not certain, and who can end that; None also while it is looked up.
    fn hold(&self) -> Option<(String, Help)> {
        let Kind::Work { branch, .. } = &self.kind else { return None };
        self.waiting().next()?;
        if let Some(id) = &self.active {
            return Some((format!("task #{id} is being worked on in its worktree"), Help::Task(id.clone())));
        }
        // A look from before it was completed may have missed the last commit.
        let why = match self.seen.as_ref().filter(|_| self.seen_in == self.round)? {
            Err(e) => format!("Git cannot read its folder: {e}"),
            Ok(Seen { head: None, .. }) => format!("its branch {branch} is gone"),
            Ok(Seen { folder: Some(f), .. }) if f.on.as_ref() != Some(branch) => {
                format!("its folder is on {}, not on {branch}", f.on.as_deref().unwrap_or("no branch"))
            }
            Ok(Seen { folder: Some(f), .. }) if f.changes > 0 => files(f.changes),
            Ok(_) => return None,
        };
        Some((why, Help::Lead))
    }

    /// Whether it has neither a folder nor a branch, as far as known.
    fn nothing_left(&self) -> bool {
        matches!(&self.seen, Some(Ok(Seen { head: None, folder: None, .. })))
    }

    fn finished(&self, id: &str) -> Option<&Finished> {
        if let Kind::Work { finished, .. } = &self.kind { finished.get(id) } else { None }
    }

    /// What the agent of `task` is told about the folder it is started in. `work`: where the work it checks was done;
    /// `builds`: what it builds on; `head`: what the team folder is at.
    fn note(&self, task: &Task, cwd: &str, work: Option<&Self>, builds: &[Built], head: Option<&str>) -> String {
        let id = &task.id;
        let verdict = |of: &Option<Key>| verdict(of.as_ref().map(|(of, _)| of.as_str()));
        match (&self.kind, &self.state) {
            (Kind::Work { .. }, State::TeamFolder) => {
                let earlier = self.earlier().into_iter().chain(builds.iter().map(|b| (b.branch.as_str(), b.commit.as_str())));
                let earlier: String = earlier.map(|(branch, last)| format!(" Work that it goes on with is on branch {branch}, last at {}, and may not be in this folder: do not do it again, have it merged first.", short(last))).collect();
                format!("The user chose to have task #{id} done in the team folder itself, {cwd}, without a worktree of its own. Others may work there too.{earlier}")
            }
            (Kind::Review { of }, State::TeamFolder) => {
                format!("Do the check of task #{id} in the team folder itself, {cwd}: the work is there, not on a branch of its own. Do not change it.{}", verdict(of))
            }
            (Kind::Work { branch, .. }, _) => {
                let first = &self.tasks[0].0;
                let shared = if first == id { String::new() } else { format!(" It is the one of task #{first}, which this one follows.") };
                format!(
                    "Task #{id} has its own Git worktree: this session's folder, {cwd}, on branch {branch}, made at commit {}.{shared} Work and commit only there, on that branch, and name the branch when you report.{}",
                    short(&self.commit),
                    bring(builds, head, &self.commit)
                )
            }
            (Kind::Review { of }, _) => {
                let what = match (of, work.map(|w| &w.kind)) {
                    (Some((of, _)), Some(Kind::Work { branch, .. })) => format!("the finished work of task #{of} (branch {branch})"),
                    (Some((of, _)), _) => format!("the finished work of task #{of}"),
                    (None, _) => "what the team folder was at".into(),
                };
                let empty = of.as_ref().zip(work).and_then(|((of, _), work)| work.finished(of)).is_some_and(|f| f.empty);
                let empty = if empty { " Nothing new was committed for it: if the task was to change files, that is a failure." } else { "" };
                format!(
                    "For task #{id}, this session's folder, {cwd}, is a checkout of commit {}, {what}.{empty} It is on no branch: check that revision and do not commit there. What other tasks change at the same time is not in it, and that is no failure of this one.{}",
                    self.commit,
                    verdict(of)
                )
            }
        }
    }

    /// What its folder is, for the user.
    fn name(&self) -> String {
        match &self.kind {
            Kind::Work { branch, .. } => format!("in its worktree on branch {branch}"),
            Kind::Review { of } => format!("on commit {}{}", short(&self.commit), of.as_ref().map_or(String::new(), |(of, _)| format!(" of task #{of}"))),
        }
    }

    /// The branch and last commit of what was done on it before, if anything was.
    fn earlier(&self) -> Option<(&str, &str)> {
        let Kind::Work { branch, last, .. } = &self.kind else { return None };
        last.as_ref().filter(|c| **c != self.commit).map(|c| (branch.as_str(), c.as_str()))
    }

    /// What the list in the settings says of it.
    fn status(&self, occupied: bool) -> String {
        let mut parts = Vec::new();
        if occupied {
            parts.push("running".to_string());
        }
        match &self.state {
            State::Making => parts.push("being set up".into()),
            State::Failed { why, .. } => parts.push(format!("not set up: {why}")),
            State::TeamFolder => parts.push("its task uses the team folder".into()),
            State::Ready => {}
        }
        match &self.seen {
            None => parts.push("not looked at yet".into()),
            Some(Err(e)) => parts.push(format!("Git cannot read it: {e}")),
            Some(Ok(seen)) => {
                match &seen.folder {
                    Some(f) if f.changes > 0 => parts.push(files(f.changes)),
                    Some(_) => {}
                    None => parts.push("folder removed".into()),
                }
                if let Some(head) = &seen.head {
                    parts.push(if *head == self.commit { "no commits yet" } else if seen.merged { "merged" } else { "not merged" }.into());
                }
            }
        }
        parts.join(", ")
    }
}

impl Book {
    fn load(dir: PathBuf) -> Self {
        let mut book = Self { dir, ..Self::default() };
        match fs::read_to_string(book.file()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            read => match read.map_err(|e| e.to_string()).and_then(|text| serde_json::from_str::<Self>(&text).map_err(|e| e.to_string())) {
                Ok(read) => {
                    book.workspaces = read.workspaces;
                    // Nobody asks for the place of a completed task any more, but its check needs what was being made.
                    let making = book.workspaces.iter().filter(|w| w.state == State::Making && !w.done.is_empty() && !w.cleared);
                    book.queue = making.map(|w| Job::Setup(w.path.clone())).collect();
                }
                Err(e) => book.lost = Some(format!("The records of the team's worktrees cannot be read: {} ({e}). Repair that file, or move it away to start without them.", book.file().display())),
            },
        }
        book
    }

    fn file(&self) -> PathBuf {
        let mut file = self.dir.clone().into_os_string();
        file.push(".json");
        file.into()
    }

    fn save(&mut self) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(std::io::Error::other);
        let saved = fs::create_dir_all(&self.dir).and(text).and_then(|text| write_atomic(&self.file(), &text));
        self.unsaved = saved.err().map(|e| format!("The records of the team's worktrees could not be saved: {e}"));
        self.unsaved.clone().map_or(Ok(()), Err)
    }

    fn find(&self, task: &Task) -> Option<usize> {
        self.workspaces.iter().position(|w| w.has(task))
    }

    fn find_key(&self, key: &Key) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| !w.cleared && w.tasks.contains(key))
    }

    fn at(&mut self, path: &Path) -> Option<&mut Workspace> {
        self.workspaces.iter_mut().find(|w| w.path == path)
    }

    /// Whether Git is to do something with the workspace at `path`, or is at it.
    fn pending(&self, path: &Path) -> bool {
        let jobs = self.queue.iter().chain(self.busy.as_ref().map(|b| &b.job));
        jobs.into_iter().any(|j| matches!(j, Job::Setup(p) | Job::Remove { path: p, .. } if p == path))
    }

    /// The branch workspace that is `w`, or that the review `w` checks.
    fn work<'a>(&'a self, w: &'a Workspace) -> Option<&'a Workspace> {
        match &w.kind {
            Kind::Work { .. } => Some(w),
            Kind::Review { of } => self.find_key(of.as_ref()?).filter(|w| matches!(w.kind, Kind::Work { .. })),
        }
    }

    /// `Workspaces::place` for the member `m`; Err when it has to wait.
    fn place(&mut self, team: &Team, m: &Member, task: &Task, list: &List) -> Result<Place, Place> {
        if let Some(why) = &self.lost {
            return Err(Place::Paused { why: why.clone(), help: Help::User });
        }
        // Handed to a member who does the other kind of job before anything was done: that takes the other kind.
        // So does one that was said only later to follow a task that has another.
        let review = checks(m, task);
        let elsewhere = |w: &Workspace| matches!(w.kind, Kind::Review { .. }) != review || !review && self.followed(task, list).is_some_and(|f| f.path != w.path);
        let other = self.find(task).filter(|i| elsewhere(&self.workspaces[*i]));
        if let Some(w) = other.filter(|_| task.status == "pending").map(|i| &mut self.workspaces[i]) {
            match w.unused() {
                None => return Err(Place::Preparing),
                Some(true) => w.keep_tasks(|id| id != task.id),
                Some(false) => {}
            }
        }
        let found = self.find(task);
        if found.is_none() && !team.worktrees {
            return Ok(Place::Off);
        }
        if found.is_none() && !self.settled(team) {
            return Err(Place::Preparing);
        }
        // Not one that was completed, or had to wait, since it was given the folder: that starts again.
        let under_way = task.in_progress() && found.is_some_and(|i| self.workspaces[i].placed.contains(&task.id));
        let builds = match self.builds_on(task, list) {
            _ if review => Vec::new(),
            Err(place) if !under_way => return Err(place),
            builds => builds.unwrap_or_default(),
        };
        let i = match found {
            Some(i) => i,
            None => self.assign(review, task, list)?,
        };
        // A check is of the latest finished work, also when it was left open while that was done again. One of what the
        // team folder was at keeps what it looks at until it is done.
        let fixed = under_way && !matches!(self.workspaces[i].kind, Kind::Review { of: Some(_) });
        if !fixed {
            self.aim(i, task, list)?;
        }
        // A check goes where the work is.
        let moved = self.work(&self.workspaces[i]).is_some_and(|w| w.state == State::TeamFolder);
        if moved && self.workspaces[i].state != State::TeamFolder {
            self.workspaces[i].state = State::TeamFolder;
            let _ = self.save();
        }
        let w = &self.workspaces[i];
        match &w.state {
            State::TeamFolder => {
                return Ok(Place::Ready(Spot::team_folder(team, w.note(task, &team.working_dir(), None, &builds, None))));
            }
            State::Failed { why, .. } => return Err(Place::Paused { why: format!("Its worktree is not set up: {why}"), help: Help::User }),
            State::Making | State::Ready => {}
        }
        // One member at a time: the one who was given the folder, else the one who is at work. Not one whose task waits for
        // another: that may be this one.
        let there = |t: &&Task| w.has(t) && !t.done() && t.owner.is_some() && !t.waits(&list.tasks) && (t.in_progress() || w.placed.contains(&t.id));
        let first = list.tasks.iter().filter(there).min_by_key(|t| (!w.placed.contains(&t.id), !t.in_progress()));
        if let Some(Task { id, owner: Some(owner), .. }) = first.filter(|t| t.id != task.id && t.owner.as_ref() != Some(&m.name)) {
            return Err(Place::Paused { why: format!("{owner} is on task #{id} in the same worktree, so this one waits until that is completed."), help: Help::Turn });
        }
        if self.pending(&w.path) {
            return Err(Place::Preparing);
        }
        // What was finished there is committed first, or it gets mixed up with this one. When Git cannot say, setting it
        // up tells why.
        if let Some(id) = w.waiting().next().filter(|_| !task.in_progress())
            && matches!(&w.seen, None | Some(Ok(Seen { head: Some(_), .. })))
        {
            return Err(w.hold().map_or(Place::Preparing, |(why, help)| Place::Paused { why: format!("Task #{id}, done in the same worktree, cannot be checked yet: {why}."), help }));
        }
        let mut setup = w.state == State::Making || !w.sound || !w.cwd().is_dir() || !under_way && !w.fresh;
        let mut commit = w.commit.clone();
        let head = self.repo.as_ref().and_then(|(_, repo)| repo.as_ref().ok()).filter(|(top, _)| *top == w.repo).map(|(_, head)| head.as_str());
        if let Kind::Review { of } = &w.kind
            && !fixed
        {
            commit = match of {
                Some(of) => self.commit_of(of, list)?,
                // Planned again once the team folder has moved on.
                None if w.state == State::Ready && head.is_some_and(|h| *h != w.commit) => String::new(),
                None => commit,
            };
            setup |= commit != w.commit;
        }
        if !setup {
            let cwd = w.cwd().display().to_string();
            let spot = Spot { note: w.note(task, &cwd, self.work(w), &builds, head), name: w.name(), cwd };
            // Without an owner it is nobody's yet: `follow` would take it out again.
            if task.owner.is_some() && self.workspaces[i].placed.insert(task.id.clone()) {
                let _ = self.save();
            }
            return Ok(Place::Ready(spot));
        }
        let path = w.path.clone();
        let w = &mut self.workspaces[i];
        (w.commit, w.state) = (commit, State::Making);
        // On record first, so that what a crash leaves behind is known to be ours.
        self.save().map_err(|why| Place::Paused { why, help: Help::User })?;
        self.queue.push_back(Job::Setup(path));
        Err(Place::Preparing)
    }

    /// Whether the team's setting is the one for its directory. Until then nothing new is made: that directory may have no
    /// repository, or be half a path.
    fn settled(&self, team: &Team) -> bool {
        !team.worktrees_auto || self.default_for.as_deref() == Some(team.directory.trim())
    }

    /// Finds or adds the workspace for a task that has none yet; Err when it has to wait.
    fn assign(&mut self, review: bool, task: &Task, list: &List) -> Result<usize, Place> {
        let mut new = Workspace { tasks: vec![key(task)], ..Workspace::default() };
        // Not independent work: it goes on where the earlier task was done, also when what it names is that task's check.
        let mut joins = self.followed(task, list);
        if review {
            let (of, here) = self.target(task, list)?;
            let earlier = task.linked("follows").and_then(|id| self.by_id(&id, list));
            joins = earlier.filter(|w| (w.state == State::TeamFolder) == here && matches!(&w.kind, Kind::Review { of: o } if of.is_none() || *o == of));
            if let Some(of) = &of
                && let Some(work) = self.find_key(of)
            {
                if !here {
                    new.commit = self.commit_of(of, list)?;
                }
                (new.repo, new.prefix) = (work.repo.clone(), work.prefix.clone());
            }
            if here {
                new.state = State::TeamFolder;
            }
            new.kind = Kind::Review { of };
        }
        let i = match joins.map(|w| w.path.clone()).and_then(|path| self.workspaces.iter().position(|w| w.path == path)) {
            Some(i) => {
                self.workspaces[i].tasks.push(key(task));
                i
            }
            None => {
                let taken = |name: &str| self.dir.join(name).exists() || self.workspaces.iter().any(|w| w.path == self.dir.join(name));
                new.path = self.dir.join(free(&format!("task-{}", slug(&task.id)), taken));
                self.workspaces.push(new);
                self.workspaces.len() - 1
            }
        };
        self.save().map_err(|why| Place::Paused { why, help: Help::User })?;
        Ok(i)
    }

    /// The workspace of the task with that id on the list.
    fn by_id(&self, id: &str, list: &List) -> Option<&Workspace> {
        list.tasks.iter().find(|t| t.id == id).and_then(|t| self.find(t)).map(|i| &self.workspaces[i])
    }

    /// Where the work was done that `task` says it follows, also when what it names is the check of that.
    fn followed(&self, task: &Task, list: &List) -> Option<&Workspace> {
        self.by_id(&task.linked("follows")?, list).and_then(|w| self.work(w))
    }

    /// The work that the task with that id on the list is, or is the check of. None when it has no worktree, unless it is a
    /// check that names its work: somebody did that in another way.
    fn piece(&self, id: &str, list: &List) -> Option<Key> {
        let on_list = |id: &str| list.tasks.iter().find(|t| t.id == id);
        let work = |task: &Task| {
            self.find(task).map(|i| match &self.workspaces[i].kind {
                Kind::Work { .. } => Some(key(task)),
                Kind::Review { of } => of.clone(),
            })
        };
        let task = on_list(id)?;
        work(task).unwrap_or_else(|| on_list(&task.linked("reviews")?).and_then(|of| work(of).unwrap_or_else(|| Some(key(of)))))
    }

    /// The pieces of work that `task` waits for.
    fn pieces(&self, task: &Task, list: &List) -> BTreeSet<Key> {
        task.blocked_by.iter().filter_map(|id| self.piece(id, list)).collect()
    }

    /// The ids of the tasks that the check `task` is of: the one it names, or else the one it follows, or else the pieces
    /// of work it waits for.
    fn named(&self, task: &Task, list: &List) -> Vec<String> {
        let one = task.linked("reviews").or_else(|| Some(self.piece(&task.linked("follows")?, list)?.0));
        one.map_or_else(|| self.pieces(task, list).into_iter().map(|(id, _)| id).collect(), |id| vec![id])
    }

    /// What the check `task` is of, None = what the team folder is at, and whether it is done in the team folder itself,
    /// where the work may not be committed. Never that instead of work that is not found: it would pass or fail code
    /// without the work.
    fn target(&self, task: &Task, list: &List) -> Result<(Option<Key>, bool), Place> {
        let unknown = |id: &str| Place::Paused {
            why: format!("There is no worktree with the work of task #{id}, which it is to check. Set the metadata `reviews` of the check to the id of one task that is on the list, or to null to check what the team folder is at."),
            help: Help::Lead,
        };
        // There was a task with that id, but under another subject.
        let other = |id: &str| self.by_id(id, list).is_none() && self.workspaces.iter().any(|w| !w.cleared && w.tasks.iter().any(|(i, _)| i == id));
        let on_list = |id: &str| list.tasks.iter().find(|t| t.id == id);
        let named = self.named(task, list);
        let id = match &named[..] {
            [id] => id,
            [] => {
                let mut here = Vec::new();
                for id in task.linked("follows").iter().chain(&task.blocked_by) {
                    if other(id) {
                        return Err(unknown(id));
                    }
                    let Some(before) = on_list(id).filter(|t| self.find(t).is_none()) else { continue };
                    if !before.done() {
                        return Err(not_completed(id));
                    }
                    here.push(key(before));
                }
                return Ok((here.first().filter(|_| here.len() == 1).cloned(), !here.is_empty()));
            }
            _ => {
                let missing = self.pieces(task, list).iter().filter_map(|of| self.missing(of, list).transpose()).collect::<Result<Vec<_>, _>>()?;
                if missing.is_empty() {
                    return Ok((None, false));
                }
                return Err(Place::Paused {
                    why: format!("A check of several tasks is of what the team folder is at, and that does not have all of their work yet. Missing: {}. Once a task has passed a check of its own, if it gets one, merge its branch into the team folder. If its changes are there in another way, such as a squash, set its metadata to {{\"merged\": \"<the commit it was finished at>\"}}. To check one task only, set `reviews`.", missing.join(", ")),
                    help: Help::Lead,
                });
            }
        };
        let Some(checked) = on_list(id) else { return Err(unknown(id)) };
        if !checked.done() {
            return Err(not_completed(id));
        }
        let of = match self.find(checked).map(|i| &self.workspaces[i]) {
            None if other(id) => return Err(unknown(id)),
            // Done without a worktree.
            None => return Ok((Some(key(checked)), true)),
            // A check of a check is of the same work.
            Some(Workspace { kind: Kind::Review { of }, state, .. }) if of.is_none() || *state == State::TeamFolder => return Ok((of.clone(), *state == State::TeamFolder)),
            Some(Workspace { kind: Kind::Review { of: Some(of) }, .. }) => of.clone(),
            Some(_) => key(checked),
        };
        match self.find_key(&of) {
            Some(Workspace { kind: Kind::Work { .. }, state, .. }) => Ok((Some(of), *state == State::TeamFolder)),
            _ => Err(unknown(&of.0)),
        }
    }

    /// Has the check in workspace `i` be of what `task` names by now: the lead can add that after creating the task.
    fn aim(&mut self, i: usize, task: &Task, list: &List) -> Result<(), Place> {
        let Kind::Review { of } = &self.workspaces[i].kind else { return Ok(()) };
        if let Some(of) = of
            && matches!(&self.named(task, list)[..], [id] if *id == of.0)
        {
            return if list.tasks.iter().any(|t| is_task(of, t) && !t.done()) { Err(not_completed(&of.0)) } else { Ok(()) };
        }
        // What it waited for may not be on the list any more.
        if of.is_some() && self.named(task, list).is_empty() && !task.blocked_by.iter().any(|id| list.tasks.iter().any(|t| t.id == *id)) {
            return Ok(());
        }
        let (target, here) = self.target(task, list)?;
        let was_here = self.workspaces[i].state == State::TeamFolder;
        if target == *of && (was_here || !here) {
            return Ok(());
        }
        let place = target.as_ref().and_then(|of| self.find_key(of)).map(|w| (w.repo.clone(), w.prefix.clone()));
        let w = &mut self.workspaces[i];
        (w.kind, w.fresh) = (Kind::Review { of: target }, false);
        if here {
            w.state = State::TeamFolder;
        } else if was_here {
            w.state = State::Making;
            w.commit.clear();
        }
        if let Some(place) = place {
            (w.repo, w.prefix) = place;
        }
        self.save().map_err(|why| Place::Paused { why, help: Help::User })
    }

    /// The workspace in which the task `of` is done on a branch of its own, and that branch.
    fn branch_of(&self, of: &Key) -> Option<(&Workspace, &str)> {
        let w = self.find_key(of).filter(|w| w.state != State::TeamFolder)?;
        if let Kind::Work { branch, .. } = &w.kind { Some((w, branch)) } else { None }
    }

    /// The finished work on other branches that `task` builds on, as it waited for it. Err while one of those tasks has no
    /// finished commit, or that failed its last check.
    fn builds_on(&self, task: &Task, list: &List) -> Result<Vec<Built>, Place> {
        // A check of several, or what was done without a worktree, stands for what it waited for itself.
        let before = |id: &String| list.tasks.iter().find(|t| t.id == *id).filter(|_| self.piece(id, list).is_none()).map_or(Vec::new(), |t| t.blocked_by.clone());
        let ids: BTreeSet<String> = task.blocked_by.iter().flat_map(|id| before(id).into_iter().chain([id.clone()])).collect();
        let works: BTreeSet<Key> = ids.iter().filter_map(|id| self.piece(id, list)).filter(|of| !is_task(of, task)).collect();
        if let Some(open) = list.tasks.iter().find(|t| !t.done() && t.id != task.id && (ids.contains(&t.id) || works.contains(&key(t)))) {
            return Err(not_completed(&open.id));
        }
        let own = self.find(task).map(|i| &self.workspaces[i]).or_else(|| self.followed(task, list));
        let mut builds = Vec::new();
        for of in works {
            // What was done in the team folder is in every branch, or cannot be brought in.
            let Some((w, branch)) = self.branch_of(&of) else { continue };
            let commit = self.commit_of(&of, list)?;
            let Kind::Work { verdicts, .. } = &w.kind else { continue };
            if verdicts.iter().rfind(|v| v.task == of.0 && v.commit == commit).is_some_and(|v| !v.pass) {
                // The one who checked it reports that, so the lead is told only when nothing comes of it.
                return Err(Place::Paused { why: format!("The work of task #{}, which it builds on, failed its check: reopen it.", of.0), help: Help::Task(of.0) });
            }
            if own.is_none_or(|o| o.path != w.path) {
                builds.push(Built { task: of.0, commit, branch: branch.into() });
            }
        }
        Ok(builds)
    }

    /// The finished work `of`, one of several that are checked together, if it is not in what the team folder is at.
    fn missing(&self, of: &Key, list: &List) -> Result<Option<String>, Place> {
        let Some((w, branch)) = self.branch_of(of) else { return Ok(None) };
        let commit = self.commit_of(of, list)?;
        // Git does not show it when the changes were brought over in another way than a merge.
        let said = list.tasks.iter().find(|t| is_task(of, t)).and_then(|t| t.linked("merged"));
        let landed = match &w.seen {
            _ if said.as_ref().is_some_and(|c| c.len() >= 7 && commit.starts_with(c.as_str())) => true,
            None => return Err(Place::Preparing),
            Some(seen) => seen.as_ref().is_ok_and(|s| s.landed.contains(&commit)),
        };
        let but = said.map_or(String::new(), |said| format!(", not at {said}"));
        Ok((!landed).then(|| format!("task #{} (branch {branch}, finished at {}{but})", of.0, short(&commit))))
    }

    /// The commit at which the task `of` was finished; Err when it has to wait.
    fn commit_of(&self, of: &Key, list: &List) -> Result<String, Place> {
        let id = &of.0;
        if list.tasks.iter().any(|t| is_task(of, t) && !t.done()) {
            return Err(not_completed(id));
        }
        let paused = |why: &str, help| Place::Paused { why: format!("There is no finished commit of task #{id}: {why}."), help };
        let Some(w) = self.find_key(of) else { return Err(paused("its worktree is not on record", Help::Lead)) };
        match w.finished(id) {
            Some(f) => Ok(f.commit.clone()),
            None if !w.made && !self.pending(&w.path) => Err(paused("its worktree was never set up", Help::Lead)),
            None => Err(w.hold().map_or(Place::Preparing, |(why, help)| paused(&why, help))),
        }
    }

    /// The finished work of the task with that id, and the commit of it, that an agent in `cwd` has there to check.
    // shortcut: when that task is done again during a check of several, the verdict counts for the new commit; note the
    // commits with the checkout if that turns out to matter.
    fn checked(&self, cwd: &str, id: &str, list: &List) -> Option<(Key, String)> {
        let w = self.workspaces.iter().find(|w| !w.cleared && Path::new(cwd).starts_with(&w.path))?;
        match &w.kind {
            Kind::Review { of: Some(of) } if of.0 == id => Some((of.clone(), w.commit.clone())),
            Kind::Review { of: None } => {
                let of = list.tasks.iter().filter(|t| w.has(t)).flat_map(|t| self.pieces(t, list)).find(|of| of.0 == id)?;
                let commit = self.find_key(&of)?.finished(id)?.commit.clone();
                Some((of, commit))
            }
            _ => None,
        }
    }

    /// Follows tasks whose subject was edited: as long as a list lasts, an id is the same task. True if there were any.
    fn rename(&mut self, team: &Team, list: &List) -> bool {
        let now = (team.task_list_id(), list.tasks.iter().map(|t| (t.id.clone(), t.subject.clone())).collect());
        let was = std::mem::replace(&mut self.subjects, now);
        let mut renamed = false;
        for task in list.tasks.iter().filter(|_| was.0 == self.subjects.0) {
            let Some(old) = was.1.get(&task.id).filter(|old| **old != task.subject) else { continue };
            for w in self.workspaces.iter_mut().filter(|w| !w.cleared) {
                let of = if let Kind::Review { of } = &mut w.kind { of.as_mut() } else { None };
                for (_, subject) in w.tasks.iter_mut().chain(of).filter(|(id, subject)| *id == task.id && subject == old) {
                    subject.clone_from(&task.subject);
                    renamed = true;
                }
            }
        }
        renamed
    }

    /// Follows the team's list: which of the tasks are completed, reopened or worked on. True if that is to be saved.
    fn follow(&mut self, team: &Team, list: &List) -> bool {
        let mut changed = self.rename(team, list);
        self.paused.retain(|id, _| list.tasks.iter().any(|t| t.id == *id && !t.done()));
        for w in &mut self.workspaces {
            let tasks: Vec<&Task> = list.tasks.iter().filter(|t| w.has(t)).collect();
            w.unlisted = tasks.is_empty();
            for task in &tasks {
                w.fresh &= task.status == "pending" || !w.placed.contains(&task.id);
                // What it waits for is done again, so it is started anew after that. Until then it holds up nothing.
                if task.done() || task.owner.is_none() || task.waits(&list.tasks) {
                    changed |= w.placed.remove(&task.id);
                }
                let new = if task.done() { w.done.insert(task.id.clone()) } else { w.done.remove(&task.id) };
                if let Kind::Work { finished, .. } = &mut w.kind
                    && new
                {
                    // Reopened, it will be finished at another commit.
                    finished.remove(&task.id);
                    w.round += u32::from(task.done());
                    self.looked = None;
                }
                changed |= new;
            }
            w.active = tasks.iter().find(|t| t.in_progress() && w.placed.contains(&t.id)).map(|t| t.id.clone());
        }
        changed
    }

    /// Takes the result of the job that ended, if one did, and starts the next. `every`: how often to look; None = not.
    fn step(&mut self, team: &Team, every: Option<Duration>, now: Instant) {
        if self.busy.as_ref().is_some_and(|b| !b.thread.is_finished()) {
            return;
        }
        self.finish();
        let Some(job) = self.next(team, every, now) else { return };
        let (was, dir) = (self.workspaces.clone(), team.directory.trim().to_string());
        let on_thread = (job.clone(), was.clone(), dir.clone());
        let thread = thread::spawn(move || run_job(&on_thread.0, &on_thread.1, Path::new(&on_thread.2)));
        self.busy = Some(Busy { job, was, dir, thread });
    }

    fn next(&mut self, team: &Team, every: Option<Duration>, now: Instant) -> Option<Job> {
        // One without a commit is planned from the team folder.
        let settled = self.settled(team);
        let held = |job: &Job| matches!(job, Job::Setup(path) if self.on_hold || !settled && self.workspaces.iter().any(|w| w.path == *path && w.commit.is_empty()));
        if let Some(i) = self.queue.iter().position(|job| !held(job)) {
            return self.queue.remove(i);
        }
        let dir = team.directory.trim();
        let every = every.filter(|_| !dir.is_empty() || !self.workspaces.is_empty())?;
        let known = self.repo.as_ref().is_some_and(|(of, _)| of == dir);
        if known && self.looked.is_some_and(|t| now.duration_since(t) < every) {
            return None;
        }
        self.looked = Some(now);
        Some(Job::Look)
    }

    /// Takes what came out of the job that was running, if there was one.
    fn finish(&mut self) {
        let Some(Busy { job, was, dir, thread }) = self.busy.take() else { return };
        let result = thread.join().unwrap_or_else(|_| Err("the thread that runs Git stopped".into()));
        match job {
            Job::Look => {
                let Ok(Done::Looked { repo, files, seen }) = result else { return };
                self.fits = Some((dir.clone(), repo.is_ok() && files));
                self.repo = Some((dir, repo));
                for (was, seen) in was.iter().zip(seen) {
                    self.look_at(was, seen);
                }
                // What was cleaned up needs no record once its task is gone too: until then, reopening it must not
                // silently start over on another branch.
                let queue = &self.queue;
                let left = |w: &Workspace| !w.nothing_left() || !(w.unlisted || w.cleared) || queue.contains(&Job::Setup(w.path.clone()));
                let before = self.workspaces.len();
                self.workspaces.retain(left);
                if self.workspaces.len() < before {
                    let _ = self.save();
                }
            }
            Job::Setup(path) => {
                if let Ok(Done::Made(repo)) = &result {
                    self.repo = Some((dir, repo.clone()));
                }
                let Some(before) = was.into_iter().find(|w| w.path == path) else { return };
                let Some(w) = self.at(&path).filter(|w| w.state == State::Making && w.commit == before.commit) else { return };
                let failed = |why: String, gone| State::Failed { why, gone };
                let planned = matches!(result, Ok(Done::Planned { .. }));
                match result {
                    Ok(Done::Planned { repo, prefix, branch: name, commit, made }) => {
                        (w.repo, w.prefix, w.commit) = (repo, prefix, commit);
                        w.made |= made;
                        if let Kind::Work { branch, .. } = &mut w.kind {
                            *branch = name;
                        }
                    }
                    Ok(Done::Made(_)) => {
                        (w.state, w.made, w.fresh, w.sound) = (State::Ready, true, true, true);
                        w.checkout.clone_from(&w.commit);
                        w.round += 1;
                    }
                    Ok(Done::Gone) => {
                        let Kind::Work { branch, last, .. } = &w.kind else { return };
                        let last = last.as_ref().map_or(String::new(), |c| format!(" Its last commit was {}.", short(c)));
                        w.state = failed(format!("Its branch {branch} is gone.{last} Try again makes a new one at the team folder's current commit, unless that branch is back by then."), true);
                    }
                    Ok(_) => return,
                    Err(why) => w.state = failed(why, false),
                }
                self.looked = None;
                match self.save() {
                    // Only what is on record is made.
                    Ok(()) if planned => self.queue.push_front(Job::Setup(path)),
                    Err(why) if planned => self.at(&path).into_iter().for_each(|w| w.state = State::Failed { why: why.clone(), gone: false }),
                    _ => {}
                }
            }
            Job::Remove { path, .. } => {
                if let Some(w) = self.at(&path) {
                    w.refused = result.err();
                }
                self.looked = None;
            }
        }
    }

    /// Takes a look at a workspace, as it `was` when the look started.
    fn look_at(&mut self, was: &Workspace, seen: Result<Seen, String>) {
        let Some(w) = self.at(&was.path) else { return };
        let waits = w.waiting().next().is_some();
        let (mut certain, mut moved) = (false, false);
        w.sound = match (&mut w.kind, &seen) {
            (_, Err(_)) => false,
            (Kind::Review { .. }, Ok(_)) => true,
            (Kind::Work { .. }, Ok(Seen { head: None, .. })) => false,
            (Kind::Work { branch, last, .. }, Ok(Seen { head: Some(head), folder, .. })) => {
                moved = w.made && last.as_ref() != Some(head);
                if moved {
                    *last = Some(head.clone());
                }
                // Else there was a commit in the middle of the look: the next one tells.
                certain = waits && was.round == w.round && folder.as_ref().is_none_or(|f| f.head == *head);
                folder.as_ref().is_none_or(|f| f.on.as_ref() == Some(branch))
            }
        };
        (w.seen, w.seen_in) = (Some(seen), was.round);
        if certain && w.hold().is_none() {
            self.take_commit(&was.path);
        } else if moved {
            let _ = self.save();
        }
    }

    /// Makes the branch's last commit the one at which the tasks that wait for that were finished.
    fn take_commit(&mut self, path: &Path) {
        let Some(w) = self.at(path) else { return };
        let ids: Vec<String> = w.waiting().cloned().collect();
        let (Kind::Work { finished, settled, .. }, Some(Ok(Seen { head: Some(head), merged, landed, .. }))) = (&mut w.kind, &mut w.seen) else { return };
        let empty = settled.replace(head.clone()).as_ref() == Some(head) || *head == w.commit;
        finished.extend(ids.into_iter().map(|id| (id, Finished { commit: head.clone(), empty })));
        if *merged {
            landed.push(head.clone());
        }
        let _ = self.save();
    }

    /// The user's "Try again".
    fn retry(&mut self, path: &Path) {
        let Some(w) = self.at(path) else { return };
        if let State::Failed { gone: true, .. } = w.state {
            w.commit.clear();
            w.made = false;
        } else if let Kind::Work { branch, .. } = &mut w.kind
            && !w.made
            && !w.path.exists()
        {
            // Nothing was made: planned again, as the name may be taken by now.
            branch.clear();
            w.commit.clear();
        }
        w.state = State::Making;
        if let Err(why) = self.save() {
            self.at(path).into_iter().for_each(|w| w.state = State::Failed { why: why.clone(), gone: false });
        } else if !self.pending(path) {
            self.queue.push_back(Job::Setup(path.into()));
        }
    }
}

fn not_completed(id: &str) -> Place {
    Place::Paused { why: format!("Task #{id} is not completed yet, so there is no finished commit of it."), help: Help::Task(id.into()) }
}

impl Workspaces {
    /// `dir` is `~/.crewdinator/worktrees`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, books: HashMap::new() }
    }

    fn book(&mut self, team: &Team) -> &mut Book {
        self.books.entry(team.id.clone()).or_insert_with(|| Book::load(self.dir.join(&team.id)))
    }

    /// Follows the task lists just read, takes what Git answered since the last refresh, and asks it more.
    pub fn refresh(&mut self, teams: &[Team], shown: usize, board: &Board, running: &Running, now: Instant) {
        for (i, team) in teams.iter().enumerate() {
            let runs = running.keys().any(|(t, _)| *t == team.name);
            // One that was displayed or ran before may still have Git at work.
            if !runs && i != shown && !self.books.contains_key(&team.id) {
                continue;
            }
            let book = self.book(team);
            if book.lost.is_some() {
                let read = Book::load(book.dir.clone());
                if read.lost.is_none() {
                    *book = read;
                }
            }
            if !runs {
                book.paused.clear();
            }
            book.on_hold = crate::on_hold(running, &team.name);
            // A default is to be right by the time the user starts the team.
            let every = if runs && !(book.workspaces.is_empty() && book.settled(team)) || !runs && i == shown && team.worktrees_auto { Some(LOOK_RUNNING) } else { (i == shown).then_some(LOOK_SHOWN) };
            if board.valid(team).is_some_and(|list| book.follow(team, list)) || book.unsaved.is_some() {
                let _ = book.save();
            }
            book.step(team, every, now);
        }
    }

    /// Turns worktrees on or off for the teams whose user did not choose: on where the team folder has committed files. While
    /// a team runs, only for another folder, and not while the user types that. Until Git has answered, the setting stays.
    pub fn follow_default(&mut self, teams: &mut [Team], running: &Running) {
        for team in teams.iter_mut().filter(|t| t.worktrees_auto) {
            let Some(book) = self.books.get_mut(&team.id) else { continue };
            let dir = team.directory.trim();
            if (team.typing || book.default_for.as_deref() == Some(dir)) && running.keys().any(|(t, _)| *t == team.name) {
                continue;
            }
            let fits = if dir.is_empty() { Some(false) } else { book.fits.as_ref().filter(|(of, _)| of == dir).map(|(_, fits)| *fits) };
            let Some(fits) = fits else { continue };
            if team.worktrees && !fits {
                // What was to be made there cannot be: those tasks are for the team folder now.
                let before = book.workspaces.len();
                book.workspaces.retain(|w| w.state != State::Making || !w.repo.as_os_str().is_empty());
                if book.workspaces.len() < before {
                    let _ = book.save();
                }
            }
            team.worktrees = fits;
            book.default_for = Some(dir.into());
        }
    }

    /// The team's list was cleared, except for the tasks in `left`.
    pub fn cleared(&mut self, team: &Team, left: &[String]) {
        let book = self.book(team);
        book.workspaces.iter_mut().for_each(|w| w.keep_tasks(|id| left.iter().any(|l| l == id)));
        if !book.workspaces.is_empty() {
            let _ = book.save();
        }
    }

    /// Where the worktrees of a deleted team are, if it has any: nothing removes them.
    pub fn left_by(&self, team: &Team) -> Option<&Path> {
        self.books.get(&team.id).filter(|b| b.workspaces.iter().any(|w| !w.nothing_left())).map(|b| b.dir.as_path())
    }

    /// What a task's card says of its workspace and of why it cannot start, with the ways out when the workspace could not
    /// be set up or the check waits.
    pub fn card(&mut self, ui: &mut egui::Ui, team: &Team, task: &Task, list: &List, running: &mut Running) {
        let Some(book) = self.books.get_mut(&team.id) else { return };
        let warn = ui.visuals().warn_fg_color;
        let w = book.find(task).map(|i| &book.workspaces[i]);
        // A setup that failed is shown below, with the ways out.
        if let Some(why) = book.paused.get(&task.id).filter(|_| !w.is_some_and(|w| matches!(w.state, State::Failed { .. }))) {
            ui.colored_label(warn, format!("Paused: {why}"));
        }
        let Some(w) = w else { return };
        let path = w.path.clone();
        let (mut retry, mut team_folder, mut anyway) = (false, false, false);
        // A verdict or a check is out of date once the work it is of was finished at another commit.
        let of = if let Kind::Review { of: Some((of, _)) } = &w.kind { of } else { &task.id };
        let now = book.work(w).and_then(|w| w.finished(of));
        let old = |commit: &str| now.is_some_and(|now| now.commit != commit);
        match &w.kind {
            _ if w.state == State::TeamFolder => {
                let earlier = w.earlier().map_or(String::new(), |(branch, last)| format!("; earlier work is on branch {branch}, last at {}", short(last)));
                ui.weak(format!("In the team folder, without a worktree{earlier}"));
            }
            Kind::Work { branch, .. } if !branch.is_empty() => _ = ui.weak(format!("Branch {branch}, from {}", short(&w.commit))),
            Kind::Review { of } if !w.commit.is_empty() => {
                let of = of.as_ref().map_or("the team folder".into(), |(id, _)| format!("#{id}"));
                ui.weak(format!("Checks commit {} of {of}{}", short(&w.commit), if old(&w.commit) { ", out of date" } else { "" }));
            }
            _ => {}
        }
        match &w.state {
            State::Making => _ = ui.weak("Its worktree is being set up…"),
            State::Ready => match &w.seen {
                Some(Ok(seen)) if seen.folder.is_none() => _ = ui.weak(if seen.head.is_some() { "Its folder was removed" } else { "Its folder is gone, and so is any branch" }),
                _ => folder_link(ui, &w.cwd()),
            },
            State::TeamFolder => {}
            State::Failed { why, .. } => {
                ui.colored_label(warn, format!("Paused, its worktree is not set up: {why}"));
                ui.horizontal_wrapped(|ui| {
                    retry = ui.button("Try again").clicked();
                    team_folder = ui.button("Use the team folder instead").on_hover_text("This task is done in the team folder, next to whatever else happens there. What was made for it stays.").clicked();
                });
            }
        }
        if let Kind::Work { verdicts, .. } = &w.kind {
            if let Some((why, _)) = w.unready(&task.id) {
                ui.colored_label(warn, format!("Not ready to be checked or merged: {why}"));
                ui.horizontal_wrapped(|ui| {
                    if let Some(owner) = &task.owner {
                        let agent = running.get_mut(&(team.name.clone(), owner.clone())).filter(|a| a.status() != Status::Exited);
                        let ask = ui.add_enabled(agent.is_some(), egui::Button::new(format!("Ask {owner} to commit"))).on_disabled_hover_text(format!("{owner} is not running"));
                        if let (true, Some(agent)) = (ask.clicked(), agent) {
                            agent.send(&commit_prompt(w, task, &why), &[]);
                        }
                    }
                    if let Some(Ok(Seen { head: Some(head), .. })) = &w.seen {
                        anyway = ui.button("Review the last commit anyway").on_hover_text(format!("The check is of commit {}, without what is not in it", short(head))).clicked();
                    }
                });
            } else if let Some(f) = w.finished(&task.id) {
                ui.weak(format!("Finished at commit {}{}", short(&f.commit), if f.empty { ", with nothing new on the branch" } else { "" }));
            }
            for v in verdicts.iter().filter(|v| v.task == task.id) {
                let (word, state) = if v.pass { ("passed", NodeState::Done) } else { ("failed", NodeState::Failed) };
                let text = format!("{}: {word} at {}", v.by, short(&v.commit));
                if old(&v.commit) {
                    ui.weak(format!("{text}, out of date"));
                } else {
                    ui.colored_label(state_color(ui, state), text);
                }
            }
            for check in list.tasks.iter().filter(|t| t.done()) {
                let (Some(by), Some(i)) = (&check.owner, book.find(check)) else { continue };
                let Workspace { kind: Kind::Review { of: Some((of, _)) }, commit, .. } = &book.workspaces[i] else { continue };
                if *of == task.id && !old(commit) && !verdicts.iter().any(|v| v.task == *of && v.by == *by && v.commit == *commit) {
                    ui.colored_label(warn, format!("Checked by {by}, no result recorded"));
                }
            }
        }
        if anyway {
            book.take_commit(&path);
        }
        if retry {
            book.retry(&path);
        }
        if let (true, Some(w)) = (team_folder, book.at(&path)) {
            w.state = State::TeamFolder;
            let _ = book.save();
        }
    }

    /// The team's setting, and below it every workspace the app made for the team, with its cleanup.
    pub fn settings(&mut self, ui: &mut egui::Ui, team: &mut Team, running: &Running, sessions: &[live::Session]) {
        let dir = team.directory.trim().to_string();
        let book = self.books.get_mut(&team.id);
        let repo = book.as_ref().and_then(|b| b.repo.as_ref()).filter(|(of, _)| *of == dir).map(|(_, repo)| repo.clone());
        let repo = if dir.is_empty() { Some(Err(NO_DIRECTORY.into())) } else { repo };
        // One that is on can always be turned off.
        let switch = ui.add_enabled_ui(team.worktrees || matches!(repo, Some(Ok(_))), |ui| theme::checkbox(ui, &mut team.worktrees, "Give each task its own Git worktree"));
        if switch.inner.changed() {
            team.worktrees_auto = false;
        }
        match repo {
            Some(Ok(_)) => {}
            Some(Err(why)) => _ = ui.colored_label(ui.visuals().warn_fg_color, format!("Not available: {why}")),
            None => _ = ui.weak("Checking the team's directory…"),
        }
        if team.typing && book.as_ref().is_some_and(|b| !b.settled(team)) && running.keys().any(|(t, _)| *t == team.name) {
            ui.weak("The new directory counts once you leave its field.");
        }
        if team.worktrees_auto {
            ui.label(theme::small(ui, "Until you change this, the app turns it on when the team's directory has files committed in Git, and off when not."));
        }
        ui.label(theme::small(ui, "Each task gets a branch and a folder of its own, so that developers do not see each other's unfinished edits; QA and reviewers check the finished commit in a separate checkout, and the lead merges. The app starts the agents on their tasks: starting the team puts them to work on every open task of theirs that waits on no other. A worktree has only what is in Git: no .env files, installed packages or files of submodules, and no .mcp.json, CLAUDE.md or .claude/settings.json that is not committed. The folders and branches stay after their tasks, to be removed with the buttons below. The MCP servers and settings of your own, .claude/settings.local.json included, apply there too."));
        let Some(book) = book else { return };
        for problem in book.lost.iter().chain(&book.unsaved) {
            ui.colored_label(ui.visuals().warn_fg_color, problem);
        }
        let agents = running.values().filter(|a| a.status() != Status::Exited).map(|a| &a.cwd);
        let there: Vec<PathBuf> = agents.chain(sessions.iter().filter(|s| s.is_live()).map(|s| &s.cwd)).map(|cwd| real(Path::new(cwd))).collect();
        let mut remove = None;
        for (i, w) in book.workspaces.iter().enumerate().filter(|(_, w)| !w.nothing_left()) {
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let tasks: Vec<String> = w.tasks.iter().map(|(id, subject)| format!("#{id} {subject}")).collect();
                ui.label(theme::bold(ui, tasks.join(", ")).size(14.0));
                theme::compact(ui);
                match &w.kind {
                    Kind::Work { branch, .. } if branch.is_empty() => {}
                    Kind::Work { branch, .. } => _ = ui.weak(format!("Branch {branch}")),
                    Kind::Review { .. } => _ = ui.weak(format!("Checkout of commit {}", short(&w.commit))),
                }
                // An agent of the app, or one in a terminal.
                let folder = real(&w.path);
                let occupied = there.iter().any(|cwd| cwd.starts_with(&folder));
                let status = w.status(occupied);
                if !status.is_empty() {
                    ui.label(status);
                }
                folder_link(ui, &w.path);
                if let Some(why) = &w.refused {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("Not removed: {why}"));
                }
                let seen = w.seen.as_ref().and_then(|s| s.as_ref().ok());
                let folder = seen.is_none_or(|s| s.folder.is_some());
                let (branch, merged) = seen.map_or((false, false), |s| (s.head.is_some(), s.merged));
                let (label, hover) = match (folder, branch, merged) {
                    (true, true, true) => ("Remove the folder and the branch", "All of the branch is in what the team folder is at."),
                    (true, true, false) => ("Remove the folder, keep the branch", "The branch is not merged: it stays, and reopening the task brings the folder back."),
                    (true, false, _) => ("Remove the folder", ""),
                    (false, _, _) => ("Delete the branch", "All of the branch is in what the team folder is at."),
                };
                let possible = !occupied && !book.pending(&w.path) && (folder || merged);
                let why = if occupied { "An agent runs there" } else if !folder && !merged { "The branch is not merged into what the team folder is at" } else { "Git is at it" };
                let files = if folder { " Git refuses if there are uncommitted changes; files it ignores, such as build output, go with the folder." } else { "" };
                let hover = format!("{hover}{files}");
                if ui.add_enabled(possible, egui::Button::new(label)).on_hover_text(hover.trim()).on_disabled_hover_text(why).clicked() {
                    remove = Some((i, Job::Remove { path: w.path.clone(), branch: merged }));
                }
            });
        }
        if let Some((i, job)) = remove {
            book.workspaces[i].refused = None;
            book.queue.push_back(job);
        }
    }
}

impl Places for Workspaces {
    /// Never waits: what has to be made first is made on a thread. Asking again is how to learn that it is ready.
    fn place(&mut self, team: &Team, member: &str, task: &Task, list: &List) -> Place {
        // The lead works in the team folder: it puts the branches together there.
        let Some(m) = team.members.iter().find(|m| m.name == member) else { return Place::Off };
        let book = self.book(team);
        let place = book.place(team, m, task, list).unwrap_or_else(|waits| waits);
        match &place {
            Place::Paused { why, .. } => _ = book.paused.insert(task.id.clone(), why.clone()),
            _ => _ = book.paused.remove(&task.id),
        }
        place
    }

    fn has(&mut self, team: &Team, task: &Task) -> bool {
        let book = self.book(team);
        // Any task may have one when the records cannot be read.
        book.lost.is_some() || book.find(task).is_some()
    }

    fn unready(&mut self, team: &Team, task: &Task) -> Option<String> {
        let book = self.book(team);
        let (why, help) = book.workspaces[book.find(task)?].unready(&task.id)?;
        (help == Help::Lead).then_some(why)
    }

    /// Only counts from a checkout of that task's work.
    fn verdict(&mut self, team: &Team, list: &List, by: &str, cwd: &str, task: &str, pass: bool) {
        let book = self.book(team);
        let Some((of, commit)) = book.checked(cwd, task, list) else { return };
        let Some(Kind::Work { verdicts, .. }) = book.workspaces.iter_mut().find(|w| !w.cleared && w.tasks.contains(&of)).map(|w| &mut w.kind) else { return };
        verdicts.retain(|v| v.task != of.0 || v.by != by);
        verdicts.push(Verdict { task: of.0, by: by.into(), pass, commit });
        let _ = book.save();
    }
}

/// `path` without symbolic links, as Git and the sessions in a terminal report it. Its folder itself may be gone.
fn real(path: &Path) -> PathBuf {
    let parent = || Some(fs::canonicalize(path.parent()?).ok()?.join(path.file_name()?));
    fs::canonicalize(path).ok().or_else(parent).unwrap_or_else(|| path.into())
}

/// The folder, to open with a click or copy with a right-click.
fn folder_link(ui: &mut egui::Ui, path: &Path) {
    let text = path.display().to_string();
    let link = ui.link(egui::RichText::new(&text).small()).on_hover_text("Click to open the folder, right-click to copy its path");
    if link.clicked() {
        crate::os::open_url(&text);
    }
    link.context_menu(|ui| {
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(text);
        }
    });
}

fn commit_prompt(w: &Workspace, task: &Task, why: &str) -> String {
    let Kind::Work { branch, .. } = &w.kind else { return String::new() };
    format!(
        "[Crewdinator] Task #{} is marked completed, but what is on its branch may not be all of the work: {why}. In {}, commit everything that belongs to the task on branch {branch}, and remove or ignore what does not. Do not touch any other folder.",
        task.id,
        w.path.display()
    )
}

/// What the lead is told when the team uses worktrees.
pub fn lead_section(team: &Team) -> String {
    if !team.worktrees {
        return String::new();
    }
    let checks = team.members.iter().any(|m| crate::presets::verifies(m.role_label()));
    let (of_check, check, passed) = if checks {
        (
            ", or for its check: then it starts on checked work",
            "- A check: one QA task for each developer task, waiting for it, with metadata {\"reviews\": \"<task id>\"}. It is of \
             the commit the developer finished, and completed whatever the result: after a failure first reopen the task \
             that failed, then its check. A check of several tasks, without `reviews`, is of the team folder once you have merged \
             them all.\n",
            "has passed its check",
        )
    } else {
        ("", "", "is completed")
    };
    let session = if team.sessions == crate::team::SessionPolicy::Persistent { "branch and folder" } else { "branch, folder and session" };
    format!(
        "\n## Git worktrees\n\
         The app starts each task's `owner` on it, on a branch and in a folder of its own, made from what is committed in the \
         team folder. So once a task has its owner, end your turn; do not message the teammate about it. A teammate gets its \
         next task once it completed the one it is on: for something urgent, message it about that one or ask the user.\n\
         - A change to finished work: reopen its task (TaskUpdate its status back to `pending` and add what to change to its \
         description). It goes on in the same {session}.\n\
         - More work on the same piece, on its branch: a new task with metadata {{\"follows\": \"<task id>\"}}, in the same \
         TaskUpdate as its owner.\n\
         - Separate work that needs it: a new task that waits for it{of_check}. The app tells the developer what to merge.\n\
         {check}\
         - You put the work together; the app never merges. Once a task {passed}, merge its branch, which the developer names \
         in the report, into the team folder. Commit there what you change yourself.\n"
    )
}

/// What the running lead is told when worktrees are turned on or off, by the user or for another directory: its prompt says
/// the other.
pub fn switched(team: &Team) -> String {
    let word = if team.worktrees { "on" } else { "off" };
    let what = if team.worktrees_auto {
        let has = if team.worktrees { "has" } else { "does not have" };
        format!("Git worktrees are now {word} for this team. That follows from the team's directory, {}, which {has} files committed in Git.", team.working_dir())
    } else {
        format!("The user turned {word} Git worktrees for this team.")
    };
    if team.worktrees {
        return format!(
            "[Crewdinator] {what} The new folders have only what is in Git. If anything is \
             not committed in the team folder, do not commit it: it can be the user's own unfinished work. Tell the user which \
             files these are and let them decide. From now on:\n{}",
            lead_section(team).trim_start()
        );
    }
    format!(
        "[Crewdinator] {what} From now on teammates do new tasks in the team folder, and \
         the app does not start them on those: message the teammate with the task id when you hand one over. Tasks that have a \
         branch and folder of their own already keep them until they are done, and you still merge those. What is under way \
         goes on by itself: do not hand it over again."
    )
}

/// What a member is told when it works with worktrees, `spot` being the folder it is started in for a task. What it is to
/// do there is in the note: that depends on the task, not on the role alone.
pub fn member_section(team: &Team, spot: Option<&Spot>) -> String {
    if !team.worktrees && spot.is_none() {
        return String::new();
    }
    let now = spot.map_or("It has not given you one yet.", |s| s.note.as_str());
    format!(
        "\n## Your folder\n\
         The app gives each task a folder of its own, a Git worktree. When it starts you on a task it tells you which \
         folder that is and what you may do there. If the folder is on the task's branch, commit everything before you mark \
         the task `completed`: only what is committed gets checked. The task you are on comes first. If you \
         are asked for something else, put it on the list, unless it is there: TaskCreate it, then TaskUpdate it with your \
         own name as `owner`. Then go on: the app starts you on it, in its own folder, once the current one is completed. As \
         long as the app has not given you a folder, do not edit anything.\n\n{now}\n"
    )
}

/// Git in `dir`, reading the user's configuration and nothing of the environment that would lead it elsewhere.
fn git(dir: &Path) -> Command {
    let mut cmd = crate::os::command("git");
    // Set when the app was started from a Git hook: they name that hook's repository.
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(var);
    }
    // Reading must not take the lock that an agent's own Git needs at that moment.
    cmd.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").arg("-C").arg(dir);
    #[cfg(test)]
    cmd.env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" }).env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

/// What the command prints, or why it failed, in Git's words. One that takes longer than `limit` is stopped.
fn run(cmd: &mut Command, limit: Duration) -> Result<String, String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // A group of its own, to stop what the user's hooks started along with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("Git did not start: {e}"))?;
    let (out, err) = (read(child.stdout.take().expect("piped")), read(child.stderr.take().expect("piped")));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < limit => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                stop(&mut child);
                return Err(format!("Git took longer than {} s and was stopped.", limit.as_secs()));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    // Not to the end of the output if it stays open: a program that a hook left running can hold it.
    let text = |of: mpsc::Receiver<Vec<u8>>| {
        let bytes: Vec<u8> = std::iter::from_fn(|| of.recv_timeout(Duration::from_millis(500)).ok()).flatten().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (out, err) = (text(out), text(err));
    if status.success() {
        return Ok(out);
    }
    let why = if err.trim().is_empty() { out.trim() } else { err.trim() };
    if why.is_empty() {
        return Err(format!("Git ended with {status}"));
    }
    // What a hook prints can be long; how it ended is last.
    let skip = why.chars().count().saturating_sub(600);
    Err(why.chars().skip(skip).collect())
}

fn read(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tell, told) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            if tell.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    told
}

fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = -(child.id() as i32);
        // SAFETY: a plain signal, to the process group that `run` made for this child, which is not reaped yet.
        unsafe { libc::kill(group, libc::SIGTERM) };
        // Git then removes what it had half made.
        for _ in 0..200 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // SAFETY: as above.
        unsafe { libc::kill(group, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
}

/// Does what `job` says, for the team in `dir`.
fn run_job(job: &Job, all: &[Workspace], dir: &Path) -> Result<Done, String> {
    let at = |path: &PathBuf| all.iter().find(|w| w.path == *path).ok_or_else(|| "It is not on record any more.".to_string());
    match job {
        Job::Look => {
            // The folders before the branches: a commit that comes in between then shows as a branch that is ahead.
            let there = |w: &Workspace| Ok(if w.path.try_exists().map_err(|e| e.to_string())? { Some(folder(&w.path)?) } else { None });
            let folders: Vec<Result<Option<Folder>, String>> = all.iter().map(there).collect();
            let mut refs = HashMap::new();
            let seen = all.iter().zip(folders).map(|(w, folder)| look(w, folder?, all, &mut refs)).collect();
            // After what is merged into it: what was, still is.
            let repo = repo(dir);
            let files = repo.is_ok() && run(git(dir).args(["ls-tree", "--name-only", "HEAD"]), READ).is_ok_and(|names| !names.is_empty());
            Ok(Done::Looked { repo, files, seen })
        }
        Job::Setup(path) => {
            let w = at(path)?;
            if w.commit.is_empty() {
                return plan(w, dir);
            }
            Ok(if make(w)? { Done::Made(repo(dir)) } else { Done::Gone })
        }
        Job::Remove { path, branch } => remove(at(path)?, *branch).map(|()| Done::Removed),
    }
}

/// The top folder of the checkout `dir` is in, the place of `dir` in it, and the commit it is at.
fn repository(dir: &Path) -> Result<(PathBuf, String, String), String> {
    // Else Git would take the folder that Crewdinator was started in.
    if dir.as_os_str().is_empty() {
        return Err(NO_DIRECTORY.into());
    }
    let text = run(git(dir).args(["rev-parse", "--show-toplevel", "--show-prefix"]), READ)?;
    let mut lines = text.lines();
    let (top, prefix) = (lines.next().unwrap_or_default(), lines.next().unwrap_or_default());
    let commit = run(git(dir).args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]), READ).map_err(|_| "the repository has no commit yet".to_string())?;
    Ok((top.into(), prefix.trim_end_matches('/').into(), commit.trim().into()))
}

fn repo(dir: &Path) -> Repo {
    repository(dir).map(|(top, _, commit)| (top, commit))
}

/// The commits of the app's branches in `repo`, by branch; also those made under its earlier name.
fn branches(repo: &Path) -> Result<HashMap<String, String>, String> {
    let text = run(git(repo).args(["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads/crewdinator/", "refs/heads/crewloom/"]), READ)?;
    Ok(text.lines().filter_map(|l| l.split_once(" refs/heads/")).map(|(commit, name)| (name.into(), commit.into())).collect())
}

/// What the worktree at `path` is at, and what is not committed there.
fn folder(path: &Path) -> Result<Folder, String> {
    // Else Git would answer for a repository further up.
    if !path.join(".git").exists() {
        return Err(format!("{} is not a Git worktree. Move or delete that folder, then try again.", path.display()));
    }
    let text = run(git(path).args(["status", "--porcelain=v2", "--branch", "--untracked-files=normal"]), READ)?;
    let header = |name: &str| text.lines().find_map(|l| l.strip_prefix("# branch.")?.strip_prefix(name)?.strip_prefix(' '));
    if header("oid") == Some("(initial)") {
        return Err(format!("The branch that {} is on is gone. Bring it back with Git, then try again.", path.display()));
    }
    let changed = || text.lines().filter(|l| !l.starts_with('#'));
    Ok(Folder {
        on: header("head").filter(|b| *b != "(detached)").map(String::from),
        head: header("oid").unwrap_or_default().into(),
        changes: changed().count(),
        tracked: changed().filter(|l| !l.starts_with('?')).count(),
    })
}

/// The branches of a repository, and the commits on them or at which tasks were finished that its HEAD does not have.
type Refs = Result<(HashMap<String, String>, HashSet<String>), String>;

/// `all`: every workspace, to ask for the commits of a repository at once.
fn look(w: &Workspace, folder: Option<Folder>, all: &[Workspace], refs: &mut HashMap<PathBuf, Refs>) -> Result<Seen, String> {
    let mut seen = Seen { head: None, merged: false, landed: Vec::new(), folder };
    let commits = |w: &Workspace| if let Kind::Work { finished, .. } = &w.kind { finished.values().map(|f| f.commit.clone()).collect() } else { Vec::new() };
    if let Kind::Work { branch, .. } = &w.kind
        && !branch.is_empty()
    {
        let read = || {
            let heads = branches(&w.repo)?;
            let finished = all.iter().filter(|o| o.repo == w.repo).flat_map(commits);
            // One that Git has thrown away was on no branch for long: there is no telling, so it does not hold up anything.
            let ahead = run(git(&w.repo).args(["rev-list", "--ignore-missing"]).args(heads.values().cloned().chain(finished)).args(["--not", "HEAD"]), READ)?;
            Ok((heads, ahead.lines().map(String::from).collect()))
        };
        let (heads, ahead) = refs.entry(w.repo.clone()).or_insert_with(read).as_ref().map_err(String::clone)?;
        seen.head = heads.get(branch).cloned();
        seen.merged = seen.head.as_ref().is_some_and(|c| !ahead.contains(c));
        seen.landed = commits(w).into_iter().filter(|c| !ahead.contains(c)).collect();
    }
    Ok(seen)
}

/// Decides where the workspace starts from, and on which branch, without making anything.
fn plan(w: &Workspace, dir: &Path) -> Result<Done, String> {
    let (repo, prefix, head) = repository(dir)?;
    let planned = |branch: String, commit, made| Ok(Done::Planned { repo: repo.clone(), prefix, branch, commit, made });
    let Kind::Work { branch, .. } = &w.kind else { return planned(String::new(), head, false) };
    let existing = branches(&repo)?;
    if branch.is_empty() {
        let (id, subject) = &w.tasks[0];
        let words = Some(slug(subject)).filter(|s| !s.is_empty()).unwrap_or("work".into());
        return planned(free(&format!("crewdinator/task-{}-{words}", slug(id)), |n| existing.contains_key(n)), head, false);
    }
    // Its branch was gone. If the user brought it back, it goes on there.
    if existing.contains_key(branch) {
        let base = run(git(&repo).args(["merge-base", branch, "HEAD"]), READ)?;
        return planned(branch.clone(), base.trim().into(), true);
    }
    planned(branch.clone(), head, false)
}

/// A worktree as its repository knows it.
struct Registered {
    head: String,
    locked: bool,
}

fn registered(repo: &Path, path: &Path) -> Result<Option<Registered>, String> {
    let path = real(path);
    let text = run(git(repo).args(["worktree", "list", "--porcelain"]), READ)?;
    for entry in text.split("\n\n") {
        let field = |name: &str| entry.lines().find_map(|l| l.strip_prefix(name));
        if field("worktree ").is_some_and(|p| real(Path::new(p)) == path) {
            return Ok(Some(Registered {
                head: field("HEAD ").unwrap_or_default().into(),
                locked: field("locked").is_some(),
            }));
        }
    }
    Ok(None)
}

/// Fails unless `commit` stays when the checkout of `w` moves off it or goes.
fn kept(w: &Workspace, commit: &str) -> Result<(), String> {
    let on = run(git(&w.repo).args(["for-each-ref", "--count=1", "--contains", commit, "refs/heads"]), READ)?;
    if on.trim().is_empty() {
        return Err(format!("{} is at commit {commit}, which is on no branch and would be lost. Make a branch for it first.", w.path.display()));
    }
    Ok(())
}

/// Has Git forget the worktree of `w`, whose folder is gone. What Git still knows of it may be all that is left of what
/// was committed there.
fn forget(w: &Workspace, known: &Registered) -> Result<(), String> {
    // All zeros when its branch is gone too.
    if known.head.contains(|c| c != '0') {
        kept(w, &known.head)?;
    }
    // Git keeps the commits made in its submodules in there, and would delete them without a word.
    let common = run(git(&w.repo).args(["rev-parse", "--git-common-dir"]), READ)?;
    let path = real(&w.path);
    for entry in fs::read_dir(w.repo.join(common.trim()).join("worktrees")).map_err(|e| e.to_string())?.flatten() {
        let folder = fs::read_to_string(entry.path().join("gitdir")).unwrap_or_default();
        let modules = entry.path().join("modules");
        if modules.exists() && entry.path().join(folder.trim()).parent().is_some_and(|p| real(p) == path) {
            return Err(format!(
                "{} is gone, but {} still has what was committed in its submodules. Push or copy what is needed, delete that folder, then try again.",
                w.path.display(),
                modules.display()
            ));
        }
    }
    run(git(&w.repo).args(["worktree", "remove", "--"]).arg(&w.path), WRITE).map(|_| ())
}

fn not_a_worktree(w: &Workspace) -> String {
    format!("{} exists, but is not a worktree of {}. Move or delete that folder, then try again.", w.path.display(), w.repo.display())
}

/// Makes the folder as planned, takes over one that is there already, or moves a review to its commit. Whatever is not
/// as the record says is left alone. False when the branch it had is gone.
fn make(w: &Workspace) -> Result<bool, String> {
    let shown = w.path.display();
    let known = registered(&w.repo, &w.path)?;
    if w.path.try_exists().map_err(|e| e.to_string())? {
        let Some(known) = known else { return Err(not_a_worktree(w)) };
        // Git locks one for as long as it is making it.
        if known.locked && !w.made {
            return Err(format!("Git has not finished making {shown}. If it is not at it any more, unlock and remove that worktree with Git."));
        }
        // Also tells whether Git works there at all.
        let at = folder(&w.path)?;
        match &w.kind {
            Kind::Work { branch, .. } if at.on.as_ref() != Some(branch) => {
                return Err(format!("{shown} is on {}, not on {branch}. Switch it back with Git, then try again.", at.on.as_deref().unwrap_or("no branch")));
            }
            Kind::Review { .. } if at.head != w.commit || at.on.is_some() => {
                if at.tracked > 0 {
                    return Err(format!("{shown} was not moved to commit {}, as that would lose changes. Commit them on a branch or undo them first; {}.", short(&w.commit), files(at.tracked)));
                }
                // On no branch any more, the developer has replaced it.
                if at.on.is_none() && at.head != w.checkout {
                    kept(w, &at.head)?;
                }
                run(git(&w.path).args(["checkout", "--detach", &w.commit, "--"]), WRITE)?;
            }
            _ => {}
        }
    } else {
        let mut add = git(&w.repo);
        add.args(["worktree", "add"]);
        match &w.kind {
            Kind::Review { .. } => add.arg("--detach").arg("--").arg(&w.path).arg(&w.commit),
            Kind::Work { branch, .. } => match branches(&w.repo)?.get(branch) {
                None if w.made => return Ok(false),
                None => add.args(["-b", branch, "--"]).arg(&w.path).arg(&w.commit),
                Some(at) if !w.made && *at != w.commit => return Err(format!("There is a branch {branch} that Crewdinator did not make.")),
                Some(_) => add.arg("--").arg(&w.path).arg(branch),
            },
        };
        // Git still has the one whose folder is gone, and would not make another in its place.
        if let Some(known) = &known {
            forget(w, known)?;
        }
        run(&mut add, WRITE)?;
    }
    // A folder without committed files is not in the checkout.
    fs::create_dir_all(w.cwd()).map_err(|e| format!("{}: {e}", w.cwd().display()))?;
    Ok(true)
}

/// Removes the folder, and the branch if `branch`. Git refuses when that would lose something.
fn remove(w: &Workspace, branch: bool) -> Result<(), String> {
    let foreign = |what: &str| Err(format!("{what} is not the one Crewdinator made."));
    let known = registered(&w.repo, &w.path)?;
    if w.path.try_exists().map_err(|e| e.to_string())? {
        // Also what is left when Git could not delete all of it.
        if known.is_none() {
            return Err(not_a_worktree(w));
        }
        let at = folder(&w.path)?;
        let planned = match &w.kind {
            Kind::Work { branch, .. } => at.on.as_ref() == Some(branch),
            Kind::Review { .. } => at.on.is_none(),
        };
        // One that was in the way of the setup.
        if !w.made && !planned {
            return foreign(&w.path.display().to_string());
        }
        kept(w, &at.head)?;
        // Whatever the user's settings hide, a file that is not in Git counts.
        run(git(&w.repo).args(["-c", "status.showUntrackedFiles=normal", "worktree", "remove", "--"]).arg(&w.path), WRITE)?;
    } else if let Some(known) = &known {
        forget(w, known)?;
    }
    if let (true, Kind::Work { branch, .. }) = (branch, &w.kind)
        && let Some(at) = branches(&w.repo)?.get(branch)
    {
        if !w.made && *at != w.commit {
            return foreign(&format!("the branch {branch}"));
        }
        run(git(&w.repo).args(["merge-base", "--is-ancestor", branch, "HEAD"]), READ).map_err(|_| format!("the branch {branch} is not merged into what the team folder is at, so it stays."))?;
        run(git(&w.repo).args(["branch", "-d", "--", branch]), READ)?;
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::runner::Agent;
    use crate::team::Role;
    use serde_json::{Value, json};

    /// A team of two developers and QA in the repository `<root>/repo`, with its worktrees in `<root>/trees`.
    struct World {
        root: PathBuf,
        team: Team,
        list: List,
        spaces: Workspaces,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        run(git(dir).args(args), READ).unwrap_or_else(|e| panic!("git {args:?}: {e}")).trim().into()
    }

    /// Commits everything in `dir`, with `text` in `file`, and returns the commit.
    fn commit(dir: &Path, file: &str, text: &str) -> String {
        fs::write(dir.join(file), text).unwrap();
        sh(dir, &["add", "--all"]);
        sh(dir, &["commit", "-m", text]);
        sh(dir, &["rev-parse", "HEAD"])
    }

    /// Does all that Git has to do, a look at every workspace included.
    fn settle(book: &mut Book, team: &Team) {
        book.looked = None;
        loop {
            book.step(team, Some(LOOK_SHOWN), Instant::now());
            if book.busy.is_none() {
                return;
            }
            book.finish();
        }
    }

    impl World {
        fn new(test: &str) -> Self {
            let root = std::env::temp_dir().join(format!("crewdinator-worktree-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let repo = root.join("repo");
            fs::create_dir_all(&repo).unwrap();
            sh(&repo, &["init", "--initial-branch=main"]);
            for (name, value) in [("user.name", "Test"), ("user.email", "test@example.com"), ("commit.gpgsign", "false"), ("core.autocrlf", "false")] {
                sh(&repo, &["config", name, value]);
            }
            commit(&repo, "f", "one");
            let mut team = Team::new("T");
            team.directory = repo.display().to_string();
            (team.worktrees, team.worktrees_auto) = (true, false);
            team.members = vec![Member::new("Dev", Role::Developer), Member::new("Ann", Role::Developer), Member::new("QA", Role::Qa)];
            Self { spaces: Workspaces::new(root.join("trees")), root, team, list: List::default() }
        }

        fn repo(&self) -> PathBuf {
            self.root.join("repo")
        }

        /// Puts the task on the list as it is now.
        fn put(&mut self, id: u32, subject: &str, status: &str, owner: &str, more: Value) {
            let mut task = json!({ "id": id.to_string(), "subject": subject, "status": status, "owner": owner });
            task.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            self.list.tasks.retain(|t| t.id != id.to_string());
            self.list.tasks.push(serde_json::from_value(task).unwrap());
        }

        fn set(&mut self, id: u32, status: &str) {
            self.list.tasks.iter_mut().find(|t| t.id == id.to_string()).unwrap().status = status.into();
        }

        fn book(&mut self) -> &mut Book {
            self.spaces.book(&self.team)
        }

        /// A refresh of the list, and all that Git then has to do.
        fn settle(&mut self) {
            let (team, list) = (self.team.clone(), self.list.clone());
            let book = self.book();
            if book.follow(&team, &list) {
                book.save().unwrap();
            }
            settle(book, &team);
        }

        fn ask(&mut self, member: &str, id: u32) -> Place {
            let task = self.list.tasks.iter().find(|t| t.id == id.to_string()).unwrap();
            self.spaces.place(&self.team, member, task, &self.list)
        }

        /// Where the member does the task, once that is known.
        fn place(&mut self, member: &str, id: u32) -> Place {
            for _ in 0..4 {
                match self.ask(member, id) {
                    Place::Preparing => self.settle(),
                    place => return place,
                }
            }
            panic!("still not ready: {:?}", self.book().workspaces)
        }

        fn folder(&mut self, member: &str, id: u32) -> PathBuf {
            match self.place(member, id) {
                Place::Ready(spot) => spot.cwd.into(),
                place => panic!("{place:?}"),
            }
        }

        fn why(&mut self, member: &str, id: u32) -> String {
            match self.place(member, id) {
                Place::Paused { why, .. } => why,
                place => panic!("{place:?}"),
            }
        }

        /// The agent in `cwd` records its verdict on the task.
        fn verdict(&mut self, by: &str, cwd: &Path, task: &str, pass: bool) {
            self.spaces.verdict(&self.team, &self.list, by, &cwd.display().to_string(), task, pass);
        }

        fn space(&mut self, id: u32) -> Workspace {
            self.book().workspaces.iter().find(|w| w.tasks.iter().any(|(t, _)| *t == id.to_string())).unwrap().clone()
        }

        fn review(&mut self, id: u32) -> Option<String> {
            self.space(id).finished(&id.to_string()).map(|f| f.commit.clone())
        }

        fn branch(&mut self, id: u32) -> String {
            if let Kind::Work { branch, .. } = self.space(id).kind { branch } else { panic!("not work") }
        }

        /// As when the app starts again.
        fn restart(&mut self) {
            self.spaces = Workspaces::new(self.root.join("trees"));
        }

        /// The worktrees Git knows, without the team folder.
        fn trees(&self) -> usize {
            sh(&self.repo(), &["worktree", "list"]).lines().count() - 1
        }

        fn clean_up(&mut self, id: u32, branch: bool) -> Option<String> {
            let path = self.space(id).path;
            self.book().queue.push_back(Job::Remove { path: path.clone(), branch });
            self.settle();
            self.book().at(&path).and_then(|w| w.refused.clone())
        }

        /// Dev does task 1, "Fix login", and commits it; returns the folder and the commit.
        fn dev_did_one(&mut self) -> (PathBuf, String) {
            self.put(1, "Fix login", "pending", "Dev", json!({}));
            let dir = self.folder("Dev", 1);
            self.set(1, "in_progress");
            self.settle();
            let done = commit(&dir, "f", "fixed");
            self.set(1, "completed");
            self.settle();
            (dir, done)
        }
    }

    #[test]
    fn two_developers_on_the_same_file_see_only_their_own_edits() {
        let mut w = World::new("apart");
        w.put(1, "Fix login: it's broken!", "pending", "Dev", json!({}));
        w.put(2, "\u{4fee}\u{590d}", "pending", "Ann", json!({}));
        let base = sh(&w.repo(), &["rev-parse", "HEAD"]);
        assert_eq!(w.ask("Dev", 1), Place::Preparing, "nothing waits for Git");
        let (dev, ann) = (w.folder("Dev", 1), w.folder("Ann", 2));
        fs::write(dev.join("f"), "Dev's").unwrap();
        commit(&ann, "f", "Ann's");
        assert_eq!([&dev, &ann, &w.repo()].map(|d| fs::read_to_string(d.join("f")).unwrap()), ["Dev's", "Ann's", "one"]);
        assert_eq!((w.branch(1), w.branch(2)), ("crewdinator/task-1-fix-login-it-s-broken".into(), "crewdinator/task-2-work".into()));
        assert_eq!(sh(&dev, &["branch", "--show-current"]), w.branch(1));
        assert_eq!((w.space(1).commit, w.space(1).path), (base.clone(), w.root.join("trees").join(&w.team.id).join("task-1")));
        let Place::Ready(Spot { note, .. }) = w.place("Dev", 1) else { panic!() };
        for part in [dev.display().to_string(), w.branch(1), short(&base).into(), "#1".into()] {
            assert!(note.contains(&part), "{note}");
        }
        assert_eq!(w.trees(), 2, "asking again makes nothing");
        // The lead stays in the team folder, to put the work together.
        assert_eq!(w.ask("T-lead", 1), Place::Off);
    }

    #[test]
    fn a_check_is_of_the_commit_the_work_was_completed_at() {
        let mut w = World::new("review");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"], "metadata": { "reviews": 1 } }));
        assert!(w.why("QA", 2).contains("#1 is not completed yet"), "nor has it a workspace");
        let dev = w.folder("Dev", 1);
        assert!(w.why("QA", 2).contains("#1 is not completed yet"));
        let first = commit(&dev, "f", "first");
        w.set(1, "completed");
        w.settle();
        let qa = w.folder("QA", 2);
        assert_eq!((sh(&qa, &["rev-parse", "HEAD"]), sh(&qa, &["branch", "--show-current"])), (first.clone(), String::new()));
        assert_ne!(qa, dev);
        let Place::Ready(Spot { note, .. }) = w.place("QA", 2) else { panic!() };
        assert!(note.contains(&first) && note.contains("#1") && note.contains(&w.branch(1)), "{note}");
        assert!(note.contains(r#"on task #1, not on your own, with this call: TaskUpdate {"taskId": "1", "metadata": {"qa": "pass"}}"#), "{note}");

        // A verdict counts from the checkout only, and with the commit that is at.
        w.set(2, "in_progress");
        w.settle();
        w.verdict("Dev", &dev, "1", true);
        w.verdict("QA", &qa, "2", true);
        w.verdict("QA", &qa, "1", false);
        w.settle();
        let verdicts = |w: &mut World| if let Kind::Work { verdicts, .. } = w.space(1).kind { verdicts.into_iter().map(|v| (v.by, v.pass, v.commit)).collect::<Vec<_>>() } else { vec![] };
        assert_eq!(verdicts(&mut w), [("QA".to_string(), false, first.clone())]);

        // Reopened: the same branch and folder. The check that was left open waits, and goes on with the next commit.
        w.set(1, "pending");
        w.settle();
        assert_eq!(w.folder("Dev", 1), dev);
        assert!(w.why("QA", 2).contains("#1 is not completed yet"));
        w.set(1, "in_progress");
        let second = commit(&dev, "f", "second");
        w.settle();
        assert_eq!(w.review(1), None);
        w.set(1, "completed");
        w.settle();
        assert_eq!(w.review(1), Some(second.clone()));
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), second.clone()));
        w.restart();
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), second.clone()));
        // Checked again: also after a restart of the app in between, and when the agent has already set the task to in
        // progress itself.
        w.set(2, "completed");
        w.settle();
        w.restart();
        w.set(2, "in_progress");
        w.settle();
        assert_eq!(w.ask("QA", 2), Place::Preparing);
        w.settle();
        w.settle();
        assert!(matches!(w.ask("QA", 2), Place::Ready(_)), "whenever it is asked for again");
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), second.clone()));
        w.verdict("QA", &qa, "1", true);
        w.settle();
        assert_eq!(verdicts(&mut w), [("QA".to_string(), true, second)], "one verdict per agent");
    }

    #[test]
    fn a_checkout_someone_moved_is_put_back_before_the_next_check() {
        let mut w = World::new("moved");
        let (_, done) = w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        let qa = w.folder("QA", 2);
        w.set(2, "completed");
        w.settle();
        sh(&qa, &["checkout", "--detach", "HEAD~1"]);
        w.set(2, "pending");
        w.settle();
        w.folder("QA", 2);
        assert_eq!(sh(&qa, &["rev-parse", "HEAD"]), done);
        // Not when that would lose an edit, or a commit that is on no branch.
        for (what, keep) in [("uncommitted", "edited"), ("on no branch", "own")] {
            w.set(2, "completed");
            w.settle();
            sh(&qa, &["checkout", "--detach", "HEAD~1"]);
            if keep == "own" {
                commit(&qa, "f", keep);
            } else {
                fs::write(qa.join("f"), keep).unwrap();
            }
            w.set(2, "pending");
            w.settle();
            let why = w.why("QA", 2);
            assert!(why.contains(what), "{why}");
            assert_eq!(fs::read_to_string(qa.join("f")).unwrap(), keep);
            sh(&qa, &["checkout", "--force", "--detach", &done]);
            let path = w.space(2).path;
            w.book().retry(&path);
            assert_eq!(w.folder("QA", 2), qa);
        }
    }

    #[test]
    fn a_check_waits_for_changes_that_are_not_committed() {
        let mut w = World::new("dirty");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        let dev = w.folder("Dev", 1);
        let last = commit(&dev, "f", "most of it");
        fs::write(dev.join("f"), "all of it").unwrap();
        fs::write(dev.join("new"), "forgotten").unwrap();
        w.settle();
        assert_eq!(w.space(1).hold(), None, "not completed");
        w.set(1, "completed");
        w.settle();
        assert_eq!((w.review(1), w.space(1).hold()), (None, Some(("uncommitted files: 2".into(), Help::Lead))));
        assert!(w.why("QA", 2).contains("uncommitted files: 2"));
        // The user takes the commit there is, or the developer commits the rest.
        let path = w.space(1).path;
        w.book().take_commit(&path);
        assert_eq!((w.review(1), w.space(1).hold()), (Some(last), None));
        w.set(1, "pending");
        w.settle();
        w.set(1, "completed");
        w.settle();
        w.restart();
        w.settle();
        assert!(w.space(1).hold().is_some(), "still waits after a restart");
        let all = commit(&dev, "more", "the rest");
        w.settle();
        assert_eq!(w.review(1), Some(all.clone()));
        let qa = w.folder("QA", 2);
        assert_eq!(sh(&qa, &["rev-parse", "HEAD"]), all);

        // On another branch, the task's own does not have the work.
        w.set(1, "pending");
        w.settle();
        sh(&dev, &["checkout", "-b", "mine"]);
        w.set(1, "completed");
        w.settle();
        assert!(w.space(1).hold().unwrap().0.contains("is on mine, not on crewdinator/task-1-fix-login"));
    }

    #[test]
    fn a_look_from_before_the_completion_does_not_settle_the_commit() {
        let mut w = World::new("early");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        let dev = w.folder("Dev", 1);
        commit(&dev, "f", "a part");
        fs::write(dev.join("f"), "the rest").unwrap();
        w.settle();
        // It looks, the last commit comes, and only then is the look's answer taken.
        let team = w.team.clone();
        w.book().looked = None;
        w.book().step(&team, Some(LOOK_SHOWN), Instant::now());
        while !w.book().busy.as_ref().unwrap().thread.is_finished() {
            thread::yield_now();
        }
        let last = commit(&dev, "f", "all");
        w.set(1, "completed");
        let list = w.list.clone();
        w.book().follow(&team, &list);
        w.book().finish();
        assert_eq!((w.review(1), w.space(1).hold()), (None, None), "neither a commit nor a problem yet");
        w.settle();
        assert_eq!(w.review(1), Some(last));
    }

    #[test]
    fn a_crash_at_any_point_leaves_one_workspace_per_task() {
        // How many of the steps (plan, make) were done, and whether their result was still taken.
        for (steps, taken) in [(0, true), (1, false), (1, true), (2, false), (2, true)] {
            let mut w = World::new(&format!("crash-{steps}-{taken}"));
            w.put(1, "Fix login", "pending", "Dev", json!({}));
            assert_eq!(w.ask("Dev", 1), Place::Preparing);
            assert_eq!(w.ask("Dev", 1), Place::Preparing);
            assert_eq!(w.book().queue.len(), 1);
            let team = w.team.clone();
            for step in 1..=steps {
                let book = w.book();
                book.step(&team, None, Instant::now());
                if step < steps || taken {
                    book.finish();
                } else {
                    let _ = book.busy.take().unwrap().thread.join();
                }
            }
            w.restart();
            let dir = w.folder("Dev", 1);
            assert_eq!(dir.file_name().unwrap(), "task-1", "{steps} {taken}");
            assert_eq!((w.trees(), w.branch(1), w.book().workspaces.len()), (1, "crewdinator/task-1-fix-login".into(), 1), "{steps} {taken}");
            assert_eq!(sh(&w.repo(), &["for-each-ref", "refs/heads"]).lines().count(), 2);
            // And it is recovered later, with the work in it.
            commit(&dir, "f", "work");
            w.restart();
            assert_eq!((w.folder("Dev", 1), w.trees()), (dir, 1));
        }
    }

    #[test]
    fn a_crash_while_git_was_at_it_is_not_taken_for_a_finished_setup() {
        let mut w = World::new("half");
        for (id, subject) in [(1, "One"), (2, "Two")] {
            w.put(id, subject, "pending", "Dev", json!({}));
            w.ask("Dev", id);
        }
        let team = w.team.clone();
        // Both planned; the first one is made, but the app ends before it knows.
        w.book().step(&team, None, Instant::now());
        w.book().finish();
        let first = w.book().queue.pop_front().unwrap();
        w.book().step(&team, None, Instant::now());
        w.book().finish();
        let (all, path) = (w.book().workspaces.clone(), w.space(1).path);
        run_job(&first, &all, &w.repo()).unwrap();
        w.restart();
        // Git keeps one locked while it makes it.
        let shown = path.display().to_string();
        sh(&w.repo(), &["worktree", "lock", &shown]);
        assert!(w.why("Dev", 1).contains("has not finished making"));
        sh(&w.repo(), &["worktree", "unlock", &shown]);
        w.book().retry(&path);
        assert_eq!(w.folder("Dev", 1), path);
        // The name that was planned is by now someone else's branch.
        let other = commit(&w.repo(), "f", "other");
        sh(&w.repo(), &["branch", "crewdinator/task-2-two", &other]);
        assert!(w.why("Dev", 2).contains("that Crewdinator did not make"));
        assert!(w.clean_up(2, true).unwrap().contains("not the one Crewdinator made"));
        assert_eq!(w.trees(), 1);
        assert_eq!(w.space(2).earlier(), None, "nor is what is on it");
        // Trying again takes another name, also when that branch is where this one was planned.
        let path = w.space(2).path;
        w.book().retry(&path);
        w.folder("Dev", 2);
        assert_eq!((w.branch(2), w.trees()), ("crewdinator/task-2-two-2".into(), 2));
        assert_eq!(sh(&w.repo(), &["rev-parse", "crewdinator/task-2-two"]), other);
    }

    #[test]
    fn two_teams_on_one_repository_do_not_share_a_branch() {
        let mut w = World::new("teams");
        w.put(1, "Fix login", "pending", "Dev", json!({}));
        w.ask("Dev", 1);
        let (mut other, team) = (w.team.clone(), w.team.clone());
        other.id = "other".into();
        // Planned at the same moment, and the other one is made first.
        w.book().step(&team, None, Instant::now());
        w.book().finish();
        w.team = other.clone();
        let theirs = w.folder("Dev", 1);
        w.team = team.clone();
        w.why("Dev", 1);
        let path = w.space(1).path;
        // Not even when they removed their folder, and have no commits yet.
        w.team = other;
        assert_eq!(w.clean_up(1, false), None);
        w.team = team;
        w.book().retry(&path);
        assert_eq!((w.folder("Dev", 1), w.branch(1)), (path, "crewdinator/task-1-fix-login-2".into()));
        assert!(!theirs.exists());
    }

    #[test]
    fn what_the_app_did_not_make_is_left_alone() {
        let mut w = World::new("foreign");
        sh(&w.repo(), &["branch", "crewdinator/task-1-fix-login"]);
        let trees = w.root.join("trees").join(&w.team.id);
        fs::create_dir_all(trees.join("task-1")).unwrap();
        w.put(1, "Fix login", "pending", "Dev", json!({}));
        assert_eq!(w.folder("Dev", 1), trees.join("task-1-2"));
        assert_eq!(w.branch(1), "crewdinator/task-1-fix-login-2");

        // In the way of one that is already on record: before it was made, and in place of one that was removed.
        w.put(2, "Two", "pending", "Ann", json!({}));
        w.ask("Ann", 2);
        fs::create_dir(trees.join("task-2")).unwrap();
        fs::write(trees.join("task-2/mine"), "").unwrap();
        assert!(w.why("Ann", 2).contains("is not a worktree of"));
        assert!(w.why("Ann", 2).contains("is not a worktree of"), "it stays paused");
        fs::remove_dir_all(trees.join("task-2")).unwrap();
        // Another worktree of the repository in its place.
        sh(&w.repo(), &["worktree", "add", "-b", "other", &trees.join("task-2").display().to_string()]);
        let path = w.space(2).path;
        w.book().retry(&path);
        assert!(w.why("Ann", 2).contains("is on other, not on crewdinator/task-2-two"));
        assert!(w.clean_up(2, true).unwrap().contains("not the one Crewdinator made"));
        assert_eq!(sh(&trees.join("task-2"), &["branch", "--show-current"]), "other");
        // Out of the way: trying again works.
        sh(&w.repo(), &["worktree", "remove", &trees.join("task-2").display().to_string()]);
        w.book().retry(&path);
        assert_eq!(w.folder("Ann", 2), trees.join("task-2"));
    }

    #[test]
    fn reopened_work_returns_to_its_branch_or_waits_for_the_user() {
        let mut w = World::new("reopened");
        let (dir, done) = w.dev_did_one();
        fs::remove_dir_all(&dir).unwrap();
        w.set(1, "pending");
        w.settle();
        assert_eq!((w.folder("Dev", 1), sh(&dir, &["rev-parse", "HEAD"])), (dir.clone(), done.clone()));

        fs::remove_dir_all(&dir).unwrap();
        sh(&w.repo(), &["worktree", "prune"]);
        sh(&w.repo(), &["branch", "-D", "crewdinator/task-1-fix-login"]);
        w.settle();
        let why = w.why("Dev", 1);
        assert!(why.contains("crewdinator/task-1-fix-login is gone") && why.contains(short(&done)), "{why}");
        assert!(!dir.exists());
        w.restart();
        assert!(w.why("Dev", 1).ends_with(&failed_before()), "still paused after a restart");
        // Brought back by the user: it goes on there.
        let path = w.space(1).path;
        sh(&w.repo(), &["branch", "crewdinator/task-1-fix-login", &done]);
        w.book().retry(&path);
        assert_eq!((w.folder("Dev", 1), sh(&dir, &["rev-parse", "HEAD"])), (dir.clone(), done));
        // Or else a new one, once the user asks for it.
        fs::remove_dir_all(&dir).unwrap();
        sh(&w.repo(), &["update-ref", "-d", "refs/heads/crewdinator/task-1-fix-login"]);
        w.why("Dev", 1);
        let head = commit(&w.repo(), "f", "merged since");
        w.book().retry(&path);
        assert_eq!((w.folder("Dev", 1), sh(&dir, &["rev-parse", "HEAD"])), (dir, head.clone()));
        assert_eq!(w.space(1).commit, head);
    }

    #[test]
    fn a_follow_up_goes_on_where_the_earlier_task_was_done() {
        let mut w = World::new("follows");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        w.put(3, "Fix logout", "pending", "Ann", json!({ "metadata": { "follows": "#1" } }));
        let dir = w.folder("Dev", 1);
        assert!(w.why("Ann", 3).contains("Dev is on task #1 in the same worktree"));
        let one = commit(&dir, "f", "one done");
        w.set(1, "completed");
        w.settle();
        let qa = w.folder("QA", 2);
        assert_eq!(w.folder("Ann", 3), dir);
        // Following the check means following the work it was of; another check goes on in the first one's checkout.
        w.put(4, "Fix what QA found", "pending", "Dev", json!({ "metadata": { "follows": "2" } }));
        w.put(5, "Test login again", "pending", "QA", json!({ "metadata": { "follows": "2" } }));
        assert!(w.why("Dev", 4).contains("Ann is on task #3 in the same worktree"), "one member at a time");
        w.set(3, "completed");
        let done = commit(&dir, "f", "three done");
        w.settle();
        // The first check stays of what #1 was finished at.
        assert_eq!((w.folder("Dev", 4), w.folder("QA", 5)), (dir.clone(), qa.clone()));
        assert_eq!((w.review(1), w.review(3), w.trees()), (Some(one.clone()), Some(done), 2));
        assert_eq!(sh(&qa, &["rev-parse", "HEAD"]), one);
        // What it follows has no workspace: work of its own.
        w.put(6, "Six", "pending", "Dev", json!({ "metadata": { "follows": "99" } }));
        assert_ne!(w.folder("Dev", 6), dir);
    }

    #[test]
    fn which_commit_a_check_is_of() {
        let mut w = World::new("which");
        w.dev_did_one();
        w.put(2, "Two", "pending", "Ann", json!({}));
        let two = w.folder("Ann", 2);
        let two = commit(&two, "g", "two");
        w.set(2, "completed");
        w.settle();
        let one = w.review(1).unwrap();
        let head = commit(&w.repo(), "h", "main");
        w.team.members.push(Member { team_role: "Security audit".into(), ..Member::new("Sam", Role::Custom) });
        for (id, member, more, of) in [
            (10, "QA", json!({ "blockedBy": ["1"] }), &one),
            (11, "QA", json!({ "blockedBy": ["1"], "metadata": { "reviews": "2" } }), &two),
            // No work of its own: what the team folder is at.
            (13, "QA", json!({}), &head),
            // Said to be a check, whatever the role is called.
            (14, "Sam", json!({ "metadata": { "reviews": "1" } }), &one),
            // What it follows is the work, or a check: then of the same work, but here it names other work.
            (15, "QA", json!({ "metadata": { "follows": "2" } }), &two),
            (16, "QA", json!({ "metadata": { "follows": "10", "reviews": "2" } }), &two),
        ] {
            w.put(id, "Check", "pending", member, more);
            let dir = w.folder(member, id);
            assert_eq!((&sh(&dir, &["rev-parse", "HEAD"]), sh(&dir, &["branch", "--show-current"]).as_str()), (of, ""), "{id}");
        }
        assert_ne!(w.space(16).path, w.space(10).path, "that checkout is of the other work");
        // A check of a finished check is of the same work.
        w.set(11, "completed");
        w.put(17, "Check", "pending", "QA", json!({ "metadata": { "reviews": "11" } }));
        assert_eq!(sh(&w.folder("QA", 17), &["rev-parse", "HEAD"]), two);
        // The one of the team folder follows it when it is done again.
        w.set(13, "completed");
        w.settle();
        let head = commit(&w.repo(), "h", "later");
        w.set(13, "pending");
        w.settle();
        assert_eq!(sh(&w.folder("QA", 13), &["rev-parse", "HEAD"]), head);
        // Also when it is ready, but has to wait until QA is done with something else.
        let head = commit(&w.repo(), "h", "last");
        w.settle();
        assert_eq!(sh(&w.folder("QA", 13), &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn work_that_builds_on_other_work_is_told_what_to_bring_in() {
        let mut w = World::new("builds");
        let (dev, one) = w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        w.put(3, "Fix logout", "pending", "Ann", json!({ "blockedBy": ["1"] }));
        w.put(4, "After the check", "pending", "Ann", json!({ "blockedBy": ["2"] }));
        w.put(5, "More of login", "pending", "Dev", json!({ "blockedBy": ["1"], "metadata": { "follows": "1" } }));
        let note = |w: &mut World, member: &str, id: u32| if let Place::Ready(spot) = w.place(member, id) { (PathBuf::from(spot.cwd), spot.note) } else { panic!("{id}") };
        let (three, text) = note(&mut w, "Ann", 3);
        assert!(text.contains(&format!("It builds on the work of task #1 (commit {} of branch {}). Before you start, run `git merge {one}` here.", short(&one), w.branch(1))), "{text}");
        sh(&three, &["merge", &one]);
        assert_eq!(fs::read_to_string(three.join("f")).unwrap(), "fixed");
        // On the same branch it is there already.
        let (five, text) = note(&mut w, "Dev", 5);
        assert!(five == dev && !text.contains("git merge"), "{text}");

        // A check stands for the work it is of, and that waits when it failed. The developer that is at work goes on.
        let qa = w.folder("QA", 2);
        w.set(3, "in_progress");
        w.verdict("QA", &qa, "1", false);
        w.set(2, "completed");
        w.settle();
        assert_eq!(w.place("Ann", 4), Place::Paused { why: "The work of task #1, which it builds on, failed its check: reopen it.".into(), help: Help::Task("1".into()) });
        assert_eq!(note(&mut w, "Ann", 3).0, three);
        w.set(1, "pending");
        w.settle();
        assert_eq!(w.place("Ann", 4), not_completed("1"));
        w.set(1, "in_progress");
        let again = commit(&dev, "f", "fixed again");
        w.set(1, "completed");
        w.settle();
        // That verdict was on an earlier commit, and the team folder has moved on since #5 follows #1 on its branch.
        assert!(note(&mut w, "Ann", 4).1.contains(&format!("run `git merge {again}` here")));
        let head = commit(&w.repo(), "h", "main");
        w.set(5, "in_progress");
        let later = commit(&dev, "g", "more");
        w.set(5, "completed");
        w.settle();
        assert_eq!((w.review(1), w.review(5)), (Some(again.clone()), Some(later)), "each at its own commit");
        let (folder, text) = note(&mut w, "Ann", 4);
        assert!(text.contains(&format!("The team folder has moved on to commit {}. Before you start, run `git merge {again}` and `git merge {head}` here.", short(&head))), "{text}");
        assert_eq!(text.matches("Before you start").count(), 1);
        for commit in [&again, &head] {
            sh(&folder, &["merge", "-m", "merge", commit]);
        }

        // Work done in the team folder needs nothing.
        w.put(6, "Six", "pending", "Dev", json!({}));
        w.folder("Dev", 6);
        let path = w.space(6).path;
        w.book().at(&path).unwrap().state = State::TeamFolder;
        w.set(6, "completed");
        w.put(7, "Seven", "pending", "Dev", json!({ "blockedBy": ["6"] }));
        assert!(!note(&mut w, "Dev", 7).1.contains("git merge"));
        // Nor is there anything to bring in from work whose commit is not certain.
        fs::write(folder.join("new"), "").unwrap();
        w.set(4, "completed");
        w.put(8, "Eight", "pending", "Dev", json!({ "blockedBy": ["4"] }));
        w.settle();
        assert_eq!(w.why("Dev", 8), "There is no finished commit of task #4: uncommitted files: 1.");
        // Asked for by hand, one that waits for a task without a worktree waits all the same.
        w.put(9, "Nine", "pending", "Dev", json!({ "blockedBy": ["8"] }));
        assert_eq!(w.place("Dev", 9), not_completed("8"));
    }

    #[test]
    fn a_branch_that_is_used_again_is_left_as_it_is() {
        let mut w = World::new("again");
        let (dir, done) = w.dev_did_one();
        sh(&w.repo(), &["merge", "--no-ff", "-m", "merge", &done]);
        let head = commit(&w.repo(), "g", "since then");
        w.set(1, "pending");
        w.settle();
        let Place::Ready(before) = w.place("Dev", 1) else { panic!() };
        assert_eq!((Path::new(&before.cwd), sh(&dir, &["rev-parse", "HEAD"])), (&*dir, done));
        assert!(before.note.contains(&format!("The team folder has moved on to commit {}. Before you start, run `git merge {head}` here.", short(&head))), "{}", before.note);
        // It moves on again: that alone starts nobody anew.
        let later = commit(&w.repo(), "g", "later");
        w.settle();
        let Place::Ready(after) = w.place("Dev", 1) else { panic!() };
        assert!(after.note.contains(&later) && (&after.cwd, &after.name) == (&before.cwd, &before.name));
        // One that was made, but waited before it was handed out.
        w.put(2, "Two", "pending", "Ann", json!({}));
        let two = w.folder("Ann", 2);
        assert_eq!((sh(&two, &["rev-parse", "HEAD"]), w.space(2).commit), (later.clone(), later));
        let Place::Ready(spot) = w.place("Ann", 2) else { panic!() };
        assert!(!spot.note.contains("git merge"), "{}", spot.note);
        let last = commit(&w.repo(), "g", "last");
        w.settle();
        let Place::Ready(spot) = w.place("Ann", 2) else { panic!() };
        assert!(spot.note.contains(&last), "{}", spot.note);
    }

    #[test]
    fn a_check_of_work_with_nothing_new_says_so() {
        let mut w = World::new("empty");
        w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "metadata": { "reviews": "1" } }));
        w.put(3, "More of login", "in_progress", "Dev", json!({ "metadata": { "follows": "1" } }));
        w.put(4, "Test that", "pending", "QA", json!({ "metadata": { "reviews": "3" } }));
        w.folder("Dev", 3);
        w.set(3, "completed");
        w.settle();
        w.restart();
        for (id, empty) in [(2, false), (4, true)] {
            let Place::Ready(spot) = w.place("QA", id) else { panic!() };
            assert_eq!(spot.note.contains("Nothing new was committed for it"), empty, "{}", spot.note);
            assert!(spot.note.contains("What other tasks change at the same time is not in it, and that is no failure of this one."), "{}", spot.note);
        }
    }

    #[test]
    fn a_check_of_several_pieces_of_work_waits_until_all_are_merged() {
        let mut w = World::new("several");
        let (_, one) = w.dev_did_one();
        w.put(2, "Two", "pending", "Ann", json!({}));
        let two = w.folder("Ann", 2);
        commit(&two, "g", "two");
        w.set(2, "completed");
        w.put(3, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        w.settle();
        w.folder("QA", 3);
        w.set(3, "completed");
        w.put(4, "Test both", "pending", "QA", json!({ "blockedBy": ["1", "2"] }));
        // All that is missing at once.
        let lacks = |w: &mut World, id: u32| format!("task #{id} (branch {}, finished at {}", w.branch(id), short(&w.review(id).unwrap()));
        let (first, second) = (lacks(&mut w, 1), lacks(&mut w, 2));
        let why = w.why("QA", 4);
        assert!(why.contains(&format!("Missing: {first}), {second}). ")) && why.contains("`reviews`"), "{why}");
        sh(&w.repo(), &["merge", "--no-ff", "-m", "merge", &w.branch(1)]);
        w.settle();
        assert!(w.why("QA", 4).contains(&format!("Missing: {second}). ")));
        sh(&w.repo(), &["merge", "--no-ff", "-m", "merge", &w.branch(2)]);
        w.settle();
        let both = w.folder("QA", 4);
        assert_eq!(sh(&both, &["rev-parse", "HEAD"]), sh(&w.repo(), &["rev-parse", "HEAD"]));

        // Its verdict is on the work it names, and what waits for it does not start on work that failed.
        w.put(7, "After both", "pending", "Dev", json!({ "blockedBy": ["4"] }));
        w.verdict("QA", &both, "3", false);
        w.verdict("QA", &both, "2", false);
        w.set(4, "completed");
        w.settle();
        let Kind::Work { verdicts, .. } = w.space(2).kind else { panic!() };
        assert!(matches!(&verdicts[..], [v] if v.task == "2" && !v.pass && Some(&v.commit) == w.review(2).as_ref()), "{verdicts:?}");
        assert_eq!(w.why("Dev", 7), "The work of task #2, which it builds on, failed its check: reopen it.");
        w.verdict("QA", &both, "2", true);
        w.folder("Dev", 7);
        // Brought over in another way than a merge, which only the lead can say.
        w.set(2, "in_progress");
        w.settle();
        let last = commit(&two, "g", "two again");
        w.set(2, "completed");
        w.put(6, "Test both again", "pending", "QA", json!({ "blockedBy": ["1", "2"] }));
        w.settle();
        let lacks = lacks(&mut w, 2);
        assert!(lacks.ends_with(short(&last)) && w.why("QA", 6).contains(&format!("Missing: {lacks}). ")) && w.why("QA", 6).contains(r#"{"merged": "#), "{}", w.why("QA", 6));
        for (merged, starts) in [(short(&one), false), (short(&last), true)] {
            w.put(2, "Two", "completed", "Ann", json!({ "metadata": { "merged": merged } }));
            assert!(starts || w.why("QA", 6).contains(&format!("Missing: {lacks}, not at {merged}). ")));
            assert_eq!(matches!(w.place("QA", 6), Place::Ready(_)), starts, "{merged}");
        }
        // The work and its check are one piece.
        w.put(5, "Test login more", "pending", "QA", json!({ "blockedBy": ["1", "3"] }));
        assert_eq!(sh(&w.folder("QA", 5), &["rev-parse", "HEAD"]), one);
        // Work that was merged before it was completed is not missing, from the moment its commit is on record.
        w.put(8, "Eight", "in_progress", "Ann", json!({}));
        let eight = w.folder("Ann", 8);
        commit(&eight, "h", "eight");
        sh(&w.repo(), &["merge", "--no-ff", "-m", "merge", &w.branch(8)]);
        w.set(8, "completed");
        w.settle();
        assert!(w.review(8).is_some());
        w.put(9, "Test it all", "pending", "QA", json!({ "blockedBy": ["1", "8"] }));
        assert_eq!(w.ask("QA", 9), Place::Preparing);
    }

    #[test]
    fn a_check_that_got_no_worktree_stands_for_the_work_it_names() {
        // Somebody closed it, or did it in the team folder unasked.
        let mut w = World::new("closed-check");
        w.put(2, "Test login", "completed", "QA", json!({ "metadata": { "reviews": "1" } }));
        w.put(3, "Fix logout", "pending", "Ann", json!({ "blockedBy": ["2"] }));
        w.put(1, "Fix login", "pending", "Dev", json!({}));
        assert_eq!(w.place("Ann", 3), not_completed("1"), "it has no worktree yet");
        let (_, one) = w.dev_did_one();
        w.set(1, "in_progress");
        w.settle();
        assert_eq!(w.place("Ann", 3), not_completed("1"));
        w.set(1, "completed");
        w.settle();
        let Place::Ready(spot) = w.place("Ann", 3) else { panic!() };
        assert!(spot.note.contains(&format!("run `git merge {one}` here")), "{}", spot.note);
        // So does one of several, for each that it waits for.
        w.put(7, "Seven", "pending", "Dev", json!({}));
        w.put(8, "Test both", "completed", "QA", json!({ "blockedBy": ["1", "7"] }));
        w.put(9, "Nine", "pending", "Ann", json!({ "blockedBy": ["8"] }));
        assert_eq!(w.place("Ann", 9), not_completed("7"));
        w.set(7, "completed");
        let Place::Ready(spot) = w.place("Ann", 9) else { panic!() };
        assert!(spot.note.contains(&format!("run `git merge {one}` here")), "{}", spot.note);
        // Work does not wait for itself.
        w.put(10, "Ten", "pending", "Ann", json!({ "blockedBy": ["11", "12"] }));
        w.put(11, "Test ten", "completed", "QA", json!({ "metadata": { "reviews": "10" } }));
        w.put(12, "Test that", "completed", "QA", json!({ "blockedBy": ["1", "10"] }));
        w.folder("Ann", 10);
        assert!(matches!(w.place("Ann", 10), Place::Ready(_)), "also once it has a worktree");
        // Two that name each other are nothing to go round in.
        w.put(4, "Four", "completed", "QA", json!({ "metadata": { "reviews": "5" } }));
        w.put(5, "Five", "completed", "QA", json!({ "metadata": { "reviews": "4" }, "blockedBy": ["4"] }));
        w.put(6, "Six", "pending", "Ann", json!({ "blockedBy": ["5"] }));
        w.settle();
        w.folder("Ann", 6);
    }

    #[test]
    fn a_check_moves_on_from_a_commit_that_the_developer_replaced() {
        let mut w = World::new("amended");
        let (dev, one) = w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "metadata": { "reviews": "1" } }));
        let qa = w.folder("QA", 2);
        let again = |w: &mut World, how: &[&str]| {
            w.set(1, "in_progress");
            w.settle();
            sh(&dev, how);
            w.set(1, "completed");
            w.settle();
            sh(&dev, &["rev-parse", "HEAD"])
        };
        let two = again(&mut w, &["commit", "--amend", "-m", "better"]);
        assert_ne!(two, one);
        w.restart();
        w.settle();
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), two));
        // What was committed in the checkout itself is on no branch either, and stays.
        let own = commit(&qa, "g", "QA's own");
        again(&mut w, &["commit", "--amend", "-m", "best"]);
        assert!(w.why("QA", 2).contains(&format!("is at commit {own}, which is on no branch")));
    }

    #[test]
    fn work_done_in_the_team_folder_is_checked_there() {
        let mut w = World::new("there");
        w.put(1, "Before worktrees", "in_progress", "Dev", json!({}));
        w.put(2, "Test it", "pending", "QA", json!({ "metadata": { "reviews": "1" } }));
        w.put(3, "Test it too", "pending", "QA", json!({ "metadata": { "follows": "1" } }));
        for id in [2, 3] {
            assert!(w.why("QA", id).contains("#1 is not completed yet"));
        }
        w.set(1, "completed");
        w.put(4, "Test it as well", "pending", "QA", json!({ "blockedBy": ["1"] }));
        for id in [2, 3, 4] {
            let Place::Ready(Spot { cwd, note, .. }) = w.place("QA", id) else { panic!() };
            assert!(cwd == w.team.directory && note.contains("Record your verdict on task #1"), "{note}");
        }
        // Done again, and checked again: also by a check that was left open.
        w.set(2, "in_progress");
        w.set(1, "pending");
        assert!(w.why("QA", 2).contains("#1 is not completed yet"));
        w.set(1, "completed");
        assert_eq!(w.folder("QA", 2), w.repo());
        // The lead names other work after all, which has a branch.
        w.put(5, "Five", "pending", "Dev", json!({}));
        let done = commit(&w.folder("Dev", 5), "f", "five");
        w.set(5, "completed");
        w.put(4, "Test it as well", "pending", "QA", json!({ "blockedBy": ["1"], "metadata": { "reviews": "5" } }));
        w.settle();
        assert_eq!(sh(&w.folder("QA", 4), &["rev-parse", "HEAD"]), done);
    }

    #[test]
    fn a_task_that_is_said_to_follow_another_later_moves_to_its_branch() {
        let mut w = World::new("follows-later");
        let (dir, _) = w.dev_did_one();
        w.put(2, "More of login", "pending", "Ann", json!({}));
        let own = w.folder("Ann", 2);
        let follows = json!({ "metadata": { "follows": "1" } });
        w.put(2, "More of login", "pending", "Ann", follows.clone());
        w.settle();
        assert_eq!((w.folder("Ann", 2), w.folder("Ann", 2)), (dir.clone(), dir));
        // Not away from what was done.
        w.put(3, "Even more", "pending", "Ann", json!({}));
        let own_too = w.folder("Ann", 3);
        assert_ne!(own_too, own);
        fs::write(own_too.join("f"), "edited").unwrap();
        w.put(3, "Even more", "pending", "Ann", follows);
        w.settle();
        assert_eq!(w.folder("Ann", 3), own_too);
    }

    #[test]
    fn a_task_without_an_owner_is_not_put_on_record_again_and_again() {
        let mut w = World::new("ownerless");
        w.dev_did_one();
        w.set(1, "pending");
        w.list.tasks[0].owner = None;
        w.settle();
        w.folder("Dev", 1);
        let (file, team, list) = (w.book().file(), w.team.clone(), w.list.clone());
        fs::remove_file(&file).unwrap();
        for _ in 0..3 {
            assert!(matches!(w.ask("Dev", 1), Place::Ready(_)));
            assert!(!w.book().follow(&team, &list));
        }
        assert!(!file.exists());
    }

    #[test]
    fn a_task_can_be_done_in_the_team_folder_instead() {
        let mut w = World::new("instead");
        w.put(1, "Fix login", "pending", "Dev", json!({}));
        w.folder("Dev", 1);
        let path = w.space(1).path;
        w.book().at(&path).unwrap().state = State::TeamFolder;
        w.book().save().unwrap();
        w.restart();
        let Place::Ready(Spot { cwd, note, .. }) = w.place("Dev", 1) else { panic!() };
        assert!(cwd == w.team.directory && note.contains("in the team folder itself"));
        // Its check goes where the work is.
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        w.set(1, "completed");
        w.settle();
        assert_eq!(w.folder("QA", 2), w.repo());
        assert!(path.exists(), "what was made stays");
    }

    #[test]
    fn turned_off_only_tasks_that_have_one_keep_it() {
        let mut w = World::new("off");
        w.put(1, "One", "pending", "Dev", json!({}));
        w.put(2, "Two", "pending", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        w.team.worktrees = false;
        assert_eq!((w.folder("Dev", 1), w.ask("Dev", 2)), (dir, Place::Off));
        assert_eq!(w.trees(), 1);
        // Cleared from the list: one that looks the same is another task.
        w.team.worktrees = true;
        let team = w.team.clone();
        w.spaces.cleared(&team, &["2".into()]);
        w.restart();
        assert!(w.folder("Dev", 1).ends_with("task-1-2"));
        assert_eq!(w.branch(1), "crewdinator/task-1-one", "the old one is still listed");
    }

    #[test]
    fn a_team_below_the_top_of_the_repository_works_in_the_same_place() {
        let mut w = World::new("below");
        for dir in ["app/ui", "app/empty"] {
            fs::create_dir_all(w.repo().join(dir)).unwrap();
        }
        commit(&w.repo(), "app/ui/f", "ui");
        for (id, dir) in [(1, "app/ui"), (2, "app/empty")] {
            w.team.directory = w.repo().join(dir).display().to_string();
            w.put(id, "Work", "pending", "Dev", json!({}));
            let cwd = w.folder("Dev", id);
            assert_eq!(cwd, w.space(id).path.join(dir));
            assert!(cwd.is_dir());
        }
        assert!(w.space(1).cwd().join("f").exists());
    }

    #[test]
    fn cleanup_keeps_whatever_is_not_safe_elsewhere() {
        let mut w = World::new("cleanup");
        let (dir, done) = w.dev_did_one();
        let branch = w.branch(1);
        // Not even when the user's settings hide such files from Git.
        sh(&w.repo(), &["config", "status.showUntrackedFiles", "no"]);
        fs::write(dir.join("new"), "").unwrap();
        assert!(w.clean_up(1, true).unwrap().contains("modified or untracked files"));
        assert!(dir.join("new").exists());
        assert!(w.space(1).status(true).starts_with("running, uncommitted files: 1, not merged"), "{}", w.space(1).status(true));
        fs::remove_file(dir.join("new")).unwrap();
        // Not merged: the branch stays, also when the button that was clicked said otherwise.
        assert!(w.clean_up(1, true).unwrap().contains("is not merged"));
        assert!(!dir.exists());
        assert_eq!((sh(&w.repo(), &["rev-parse", &branch]), w.space(1).status(false).as_str()), (done, "folder removed, not merged"));
        // Kept on record while there is something of it, whether its task is on the list or not.
        w.list.tasks.clear();
        w.settle();
        assert_eq!(w.book().workspaces.len(), 1);
        sh(&w.repo(), &["merge", "--no-ff", "-m", "merge", &branch]);
        w.settle();
        assert_eq!(w.space(1).status(false), "folder removed, merged");
        assert_eq!((w.clean_up(1, false), w.book().workspaces.len()), (None, 1), "the button did not say that the branch goes");
        assert_eq!(w.clean_up(1, true), None);
        assert!(run(git(&w.repo()).args(["rev-parse", "--verify", "--quiet", &branch]), READ).is_err());
        assert!(w.book().workspaces.is_empty());
        w.restart();
        assert!(w.book().workspaces.is_empty());
    }

    #[test]
    fn cleanup_of_a_checkout_keeps_commits_that_are_on_no_branch() {
        let mut w = World::new("detached");
        w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        let qa = w.folder("QA", 2);
        let own = commit(&qa, "note", "QA's own");
        assert!(w.clean_up(2, false).unwrap().contains("on no branch"));
        assert!(qa.exists());
        sh(&w.repo(), &["branch", "kept", &own]);
        assert_eq!(w.clean_up(2, false), None);
        assert!(!qa.exists() && w.space(1).path.exists());
        // Needed again: made again, at the commit to check.
        assert_eq!(sh(&w.folder("QA", 2), &["rev-parse", "HEAD"]), w.review(1).unwrap());
    }

    #[test]
    fn a_merged_task_that_was_cleaned_up_does_not_start_over_silently() {
        let mut w = World::new("cleaned");
        w.dev_did_one();
        let branch = w.branch(1);
        sh(&w.repo(), &["merge", &branch]);
        w.settle();
        assert_eq!(w.space(1).status(false), "merged");
        assert_eq!(w.clean_up(1, true), None);
        assert!(w.space(1).nothing_left());
        w.set(1, "pending");
        w.settle();
        assert!(w.why("Dev", 1).contains("is gone"));
    }

    #[test]
    fn records_that_cannot_be_read_pause_the_team_and_are_kept() {
        let mut w = World::new("records");
        w.put(1, "One", "pending", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        let file = w.book().file();
        let good = fs::read_to_string(&file).unwrap();
        assert!(!good.contains("not looked") && good.contains("task-1"));
        fs::write(&file, &good[..good.len() / 2]).unwrap();
        w.restart();
        assert!(w.why("Dev", 1).contains("cannot be read"));
        let lists = crate::tasks::tests::Lists::new("worktree-records");
        let (board, running, teams) = (lists.board(), Running::new(), [w.team.clone()]);
        w.spaces.refresh(&teams, 1, &board, &running, Instant::now());
        assert_eq!(fs::read_to_string(&file).unwrap(), good[..good.len() / 2]);
        // Repaired: they are picked up without a restart.
        fs::write(&file, &good).unwrap();
        w.spaces.refresh(&teams, 1, &board, &running, Instant::now());
        assert_eq!((w.folder("Dev", 1), w.trees()), (dir, 1));
        // Nothing is made that is not on record.
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        fs::create_dir(file.join("in the way")).unwrap();
        w.put(2, "Two", "pending", "Dev", json!({}));
        assert!(w.why("Dev", 2).contains("could not be saved"));
        assert_eq!(w.trees(), 1);
    }

    #[test]
    fn worktrees_are_offered_for_a_repository_with_a_commit() {
        let mut w = World::new("offered");
        let mut check = |dir: PathBuf| {
            w.team.directory = dir.display().to_string();
            w.settle();
            w.book().repo.clone().unwrap().1.map(|_| ())
        };
        let root = std::env::temp_dir().join(format!("crewdinator-worktree-offered-{}", std::process::id()));
        assert_eq!(check(root.join("repo")), Ok(()));
        fs::create_dir(root.join("plain")).unwrap();
        assert!(check(root.join("plain")).unwrap_err().contains("not a git repository"));
        fs::create_dir(root.join("new")).unwrap();
        sh(&root.join("new"), &["init"]);
        assert!(check(root.join("new")).unwrap_err().contains("no commit yet"));
        assert!(check(root.join("missing")).is_err());
        // Without one, Git would take the folder the app was started in: neither offered nor used.
        w.team.directory.clear();
        w.put(1, "One", "pending", "Dev", json!({}));
        assert!(w.why("Dev", 1).contains(NO_DIRECTORY));
        assert_eq!(w.book().repo.clone().unwrap().1, Err(NO_DIRECTORY.into()));
    }

    #[test]
    fn a_new_team_has_worktrees_where_its_directory_has_committed_files_until_the_user_chooses() {
        let mut w = World::new("default");
        (w.team.worktrees, w.team.worktrees_auto) = (false, true);
        let (repo, root) = (w.repo(), w.root.clone());
        for dir in [root.join("plain"), root.join("new"), repo.join("app"), repo.join("ignored")] {
            fs::create_dir_all(dir).unwrap();
        }
        sh(&root.join("new"), &["init"]);
        commit(&repo, "app/f", "app");
        let idle = Running::new();
        let runs = Running::from([(("T".to_string(), "Dev".to_string()), Agent::fake(73, "Dev"))]);
        let follow = |w: &mut World, running: &Running| {
            w.spaces.follow_default(std::slice::from_mut(&mut w.team), running);
            w.team.worktrees
        };
        w.put(1, "One", "pending", "Dev", json!({}));
        // The directory is picked after the team was made, and picked again.
        let none = PathBuf::new();
        for (dir, on) in [(&none, false), (&repo, true), (&root.join("plain"), false), (&repo.join("app"), true), (&root.join("new"), false), (&repo, true), (&repo.join("ignored"), false), (&root.join("missing"), false), (&repo, true), (&none, false)] {
            w.team.directory = dir.display().to_string();
            let before = w.team.worktrees;
            assert_eq!(follow(&mut w, &idle), before && dir != &none, "not before Git answered: {dir:?}");
            w.settle();
            assert_eq!(follow(&mut w, &idle), on, "{dir:?}");
            // Without worktrees the tasks are done in the team folder: nothing is paused.
            assert_eq!(matches!(w.ask("Dev", 1), Place::Off), !on, "{dir:?}");
            w.book().workspaces.clear();
        }

        // A repository that is made later counts from the next start on.
        w.team.directory = root.join("plain").display().to_string();
        w.settle();
        assert!(!follow(&mut w, &runs));
        sh(&root.join("plain"), &["init"]);
        sh(&root.join("plain"), &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "--allow-empty", "-m", "nothing"]);
        w.settle();
        assert!(!follow(&mut w, &idle), "a worktree would be empty");
        fs::write(root.join("plain/f"), "").unwrap();
        sh(&root.join("plain"), &["add", "f"]);
        sh(&root.join("plain"), &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-m", "f"]);
        w.settle();
        assert!(!follow(&mut w, &runs), "not in the middle of a run");
        assert!(follow(&mut w, &idle));
        // Another directory does in a run: the tasks would be paused there.
        w.team.directory = root.join("missing").display().to_string();
        assert!(follow(&mut w, &runs), "not before Git answered");
        w.settle();
        assert!(!follow(&mut w, &runs));

        // What is saved holds until Git answers after a start of the app.
        w.team.directory = repo.display().to_string();
        w.settle();
        assert!(follow(&mut w, &idle));
        w.restart();
        w.book();
        assert!(follow(&mut w, &idle));

        // The user's choice stays, whichever it is.
        let ctx = egui::Context::default();
        w.settle();
        for on in [false, true] {
            let mut team = w.team.clone();
            draw(&ctx, 324.0, Some("Give each task its own Git worktree"), |ui| w.spaces.settings(ui, &mut team, &idle, &[]));
            w.team = team;
            assert_eq!((w.team.worktrees, w.team.worktrees_auto), (on, false));
            for dir in [root.join("missing"), repo.clone()] {
                w.team.directory = dir.display().to_string();
                w.settle();
                assert_eq!(follow(&mut w, &idle), on);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_that_fails_is_a_failed_setup_and_git_is_not_waited_for_forever() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = World::new("hook");
        let hook = w.repo().join(".git/hooks/post-checkout");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\necho no network >&2\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        w.put(1, "One", "pending", "Dev", json!({}));
        assert!(w.why("Dev", 1).contains("no network"));
        w.restart();
        assert!(w.why("Dev", 1).ends_with(&failed_before()), "what a hook prints is not saved");
        let path = w.space(1).path;
        w.book().retry(&path);
        assert_eq!((w.folder("Dev", 1), w.trees()), (path, 1));
        // A program that a hook leaves running keeps the output open.
        assert_eq!(run(Command::new("sh").args(["-c", "echo done; sleep 3 &"]), READ).unwrap(), "done\n");
        assert!(run(Command::new("sleep").arg("60"), Duration::ZERO).unwrap_err().contains("took longer"));
        assert!(run(&mut Command::new("crewdinator-no-such-program"), READ).unwrap_err().contains("did not start"));
    }

    #[test]
    fn one_member_at_a_time_works_in_a_shared_worktree() {
        let mut w = World::new("turns");
        let (dir, _) = w.dev_did_one();
        w.put(3, "Three", "pending", "Ann", json!({ "metadata": { "follows": "1" } }));
        w.put(4, "Four", "pending", "Dev", json!({ "metadata": { "follows": "1" } }));
        assert_eq!(w.folder("Ann", 3), dir);
        assert!(w.why("Dev", 4).contains("Ann is on task #3"));
        // The earlier task too, whatever the agent set it to itself; and also after a restart of the app.
        w.set(1, "in_progress");
        w.settle();
        w.restart();
        w.settle();
        assert!(w.why("Dev", 1).contains("Ann is on task #3"));
        assert_eq!(w.folder("Ann", 3), dir);
        // One that waits for another task does not keep it from being done, nor does one that is given back.
        w.put(3, "Three", "pending", "Ann", json!({ "blockedBy": ["1"], "metadata": { "follows": "1" } }));
        assert_eq!(w.folder("Dev", 1), dir);
        w.set(1, "completed");
        w.settle();
        assert_eq!(w.folder("Ann", 3), dir);
        w.list.tasks.iter_mut().find(|t| t.id == "3").unwrap().owner = None;
        w.settle();
        assert_eq!(w.folder("Dev", 4), dir);
        w.put(4, "Four", "pending", "Dev", json!({ "metadata": { "follows": "1" } }));
        w.list.tasks.iter_mut().find(|t| t.id == "3").unwrap().owner = Some("Ann".into());
        w.settle();
        assert!(w.why("Ann", 3).contains("Dev is on task #4"));
    }

    #[test]
    fn unfinished_work_of_a_follow_up_is_not_what_the_earlier_task_is_checked_for() {
        let mut w = World::new("mixed");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        commit(&dir, "f", "most of one");
        fs::write(dir.join("f"), "all of one").unwrap();
        w.set(1, "completed");
        w.settle();
        w.put(3, "Three", "pending", "Dev", json!({ "metadata": { "follows": "1" } }));
        let why = w.why("Dev", 3);
        assert!(why.contains("Task #1, done in the same worktree") && why.contains("uncommitted files: 1"), "{why}");
        // The agent starts it all the same.
        w.set(3, "in_progress");
        w.settle();
        assert_eq!(w.folder("Dev", 3), dir);
        commit(&dir, "g", "half of three");
        w.settle();
        assert_eq!(w.review(1), None);
        assert_eq!(w.space(1).hold(), Some(("task #3 is being worked on in its worktree".into(), Help::Task("3".into()))));
        let all = commit(&dir, "g", "all of three");
        w.set(3, "completed");
        w.settle();
        assert_eq!(w.review(1), Some(all));
        // Its own unfinished work does not keep a reopened task from going on.
        fs::write(dir.join("g"), "more of three").unwrap();
        w.set(3, "in_progress");
        w.settle();
        w.set(3, "completed");
        w.settle();
        assert_eq!(w.space(1).hold(), Some(("uncommitted files: 1".into(), Help::Lead)));
        w.set(3, "pending");
        w.settle();
        assert_eq!(w.folder("Dev", 3), dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_during_a_look_is_not_missed() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = World::new("during");
        for (id, member) in [(1, "Dev"), (2, "Ann"), (3, "Dev")] {
            w.put(id, "Work", "pending", member, json!({}));
            w.folder(member, id);
        }
        let dir = w.space(3).path;
        commit(&dir, "f", "a part");
        fs::write(dir.join("f"), "all").unwrap();
        w.set(3, "completed");
        w.settle();
        assert_eq!(w.space(3).hold().unwrap().0, "uncommitted files: 1");
        // The rest is committed while Git looks at the folder before it.
        let script = w.root.join("monitor");
        let text = format!("#!/bin/sh\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX\ncase \"$PWD\" in */task-2) git -C {0} -c core.fsmonitor=false commit -am all && : > {0}-ran;; esac >&2\nexit 1\n", dir.display());
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        sh(&w.repo(), &["config", "core.fsmonitor", &script.display().to_string()]);
        w.settle();
        sh(&w.repo(), &["config", "--unset", "core.fsmonitor"]);
        assert!(dir.with_file_name("task-3-ran").exists());
        assert_eq!(w.review(3), Some(sh(&dir, &["rev-parse", "HEAD"])));

        // Or after Git looked at the folder, but before it looked at the branches: not certain yet.
        let was = w.space(3);
        let Kind::Work { finished, .. } = &mut w.book().workspaces[2].kind else { panic!() };
        finished.clear();
        let Some(Ok(mut seen)) = was.seen.clone() else { panic!() };
        seen.head = Some("later".into());
        w.book().look_at(&was, Ok(seen));
        assert_eq!((w.review(3), w.space(3).waiting().count()), (None, 1));
    }

    #[test]
    fn a_task_completed_before_its_worktree_was_there_can_be_checked() {
        // Git was still making it; or that failed, and was tried again; or the app ended in between.
        for how in ["during", "failed", "restart"] {
            let mut w = World::new(&format!("before-{how}"));
            w.put(1, "Fix login", "pending", "Dev", json!({}));
            w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
            w.ask("Dev", 1);
            let path = w.space(1).path;
            if how == "failed" {
                fs::create_dir(&path).unwrap();
                w.why("Dev", 1);
            }
            w.set(1, "completed");
            let (team, list) = (w.team.clone(), w.list.clone());
            w.book().follow(&team, &list);
            w.book().save().unwrap();
            match how {
                "failed" => {
                    fs::remove_dir(&path).unwrap();
                    w.book().retry(&path);
                }
                "restart" => w.restart(),
                _ => assert_eq!(w.ask("QA", 2), Place::Preparing),
            }
            w.settle();
            w.settle();
            assert_eq!(w.review(1), Some(sh(&path, &["rev-parse", "HEAD"])), "{how}");
            w.folder("QA", 2);
        }
    }

    #[test]
    fn a_check_of_work_that_is_not_known_waits() {
        let mut w = World::new("unknown");
        let (_, done) = w.dev_did_one();
        for (id, reviews) in [(10, "task 1"), (11, "1, 2"), (12, "99")] {
            w.put(id, "Check", "pending", "QA", json!({ "blockedBy": ["1"], "metadata": { "reviews": reviews } }));
            let why = w.why("QA", id);
            assert!(why.contains(&format!("no worktree with the work of task #{reviews}, which it is to check")), "{why}");
        }
        assert_eq!(w.trees(), 1);
        w.put(10, "Check", "pending", "QA", json!({ "blockedBy": ["1"], "metadata": { "reviews": null } }));
        assert_eq!(sh(&w.folder("QA", 10), &["rev-parse", "HEAD"]), done);

        // Another subject for the same id: the same task when that was seen to change, else no one knows.
        w.put(1, "Fix login and logout", "completed", "Dev", json!({}));
        w.put(13, "Check", "pending", "QA", json!({ "metadata": { "reviews": "1" } }));
        w.settle();
        assert_eq!(sh(&w.folder("QA", 13), &["rev-parse", "HEAD"]), done);
        w.set(10, "completed");
        w.settle();
        w.set(10, "pending");
        assert!(w.space(10).path.exists() && w.folder("QA", 10) == w.space(10).path, "its check still knows it");
        w.restart();
        w.put(1, "Something else", "completed", "Dev", json!({}));
        for (id, more) in [(14, json!({ "blockedBy": ["1"] })), (15, json!({ "metadata": { "follows": "1" } })), (16, json!({ "metadata": { "reviews": "1" } }))] {
            w.put(id, "Check", "pending", "QA", more);
            w.settle();
            assert!(w.why("QA", id).contains("no worktree with the work of task #1"));
        }
        // A team that is renamed has another list, where the same id is another task.
        w.put(1, "Fix login and logout", "completed", "Dev", json!({}));
        w.settle();
        w.team.name = "Renamed".into();
        w.put(1, "Of the other list", "pending", "Dev", json!({}));
        w.settle();
        assert!(w.space(1).tasks[0].1 == "Fix login and logout");
    }

    #[test]
    fn what_a_check_is_of_can_be_said_after_it_was_created() {
        let mut w = World::new("later");
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        w.put(2, "Test login", "pending", "QA", json!({}));
        w.put(3, "Test more", "pending", "QA", json!({}));
        let qa = w.folder("QA", 2);
        // For the other one, nothing was done yet when the lead says it.
        assert_eq!(w.ask("QA", 3), Place::Preparing);
        w.book().queue.clear();
        for id in [2, 3] {
            w.put(id, "Test login", "pending", "QA", json!({ "metadata": { "reviews": "1" } }));
            w.settle();
            assert!(w.why("QA", id).contains("#1 is not completed yet"));
        }
        let done = commit(&dir, "f", "fixed");
        w.set(1, "completed");
        w.settle();
        w.restart();
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), done.clone()));
        assert_eq!(sh(&w.folder("QA", 3), &["rev-parse", "HEAD"]), done);
        w.verdict("QA", &qa, "1", true);
        w.settle();
        assert!(matches!(w.space(1).kind, Kind::Work { verdicts, .. } if verdicts.len() == 1));
        // Of another check, which was of what the team folder is at.
        w.put(4, "Test all", "pending", "QA", json!({}));
        w.folder("QA", 4);
        w.set(4, "completed");
        w.put(2, "Test login", "pending", "QA", json!({ "metadata": { "reviews": "4" } }));
        w.settle();
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), sh(&w.repo(), &["rev-parse", "HEAD"])));
        // Also in the middle of the check, but one of what the team folder was at stays on that.
        w.put(2, "Test login", "in_progress", "QA", json!({ "metadata": { "reviews": "1" } }));
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), sh(&w.repo(), &["rev-parse", "HEAD"])));
        w.set(2, "pending");
        assert_eq!((w.folder("QA", 2), sh(&qa, &["rev-parse", "HEAD"])), (qa.clone(), done));
        w.put(2, "Test login", "in_progress", "QA", json!({ "metadata": { "reviews": "99" } }));
        assert!(w.why("QA", 2).contains("no worktree with the work of task #99"));
    }

    #[test]
    fn a_folder_git_does_not_work_in_is_not_handed_out() {
        let mut w = World::new("broken");
        let (dir, done) = w.dev_did_one();
        w.set(1, "pending");
        w.settle();
        // Left over after Git let go of it, as when it could not delete all of it.
        let records = w.repo().join(".git/worktrees/task-1");
        let aside = w.root.join("aside");
        fs::rename(&records, &aside).unwrap();
        w.settle();
        assert!(w.why("Dev", 1).contains("is not a worktree of"));
        assert!(w.clean_up(1, false).unwrap().contains("is not a worktree of"));
        fs::rename(&aside, &records).unwrap();
        let path = w.space(1).path;
        let again = |w: &mut World| {
            w.book().retry(&path);
            assert_eq!(w.folder("Dev", 1), dir);
        };
        again(&mut w);
        // Without Git's own file in it; right after the app started, so not looked at yet.
        fs::rename(dir.join(".git"), &aside).unwrap();
        w.restart();
        assert!(w.why("Dev", 1).contains("is not a Git worktree"));
        fs::rename(&aside, dir.join(".git")).unwrap();
        again(&mut w);
        // On another branch, or on one that is gone.
        sh(&dir, &["checkout", "-b", "mine"]);
        w.settle();
        assert!(w.why("Dev", 1).contains("is on mine, not on crewdinator/task-1-fix-login"));
        sh(&dir, &["checkout", "crewdinator/task-1-fix-login"]);
        again(&mut w);
        sh(&w.repo(), &["update-ref", "-d", "refs/heads/crewdinator/task-1-fix-login"]);
        w.settle();
        assert!(w.why("Dev", 1).contains("is on is gone"));
        sh(&w.repo(), &["update-ref", "refs/heads/crewdinator/task-1-fix-login", &done]);
        again(&mut w);
        // The repository was moved.
        fs::rename(w.repo(), &aside).unwrap();
        w.settle();
        assert!(matches!(w.place("Dev", 1), Place::Paused { .. }));
        fs::rename(&aside, w.repo()).unwrap();
        again(&mut w);
    }

    #[test]
    fn what_was_committed_in_a_folder_that_was_deleted_is_kept() {
        let mut w = World::new("deleted");
        let (dir, _) = w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        let qa = w.folder("QA", 2);
        // On no branch, in the checkout of a check and in the folder of a task.
        sh(&dir, &["checkout", "--detach"]);
        for (id, member, folder) in [(1, "Dev", dir.clone()), (2, "QA", qa)] {
            let own = commit(&folder, "note", member);
            fs::remove_dir_all(&folder).unwrap();
            assert!(w.clean_up(id, false).unwrap().contains(&own));
            if id == 1 {
                w.set(1, "pending");
                w.settle();
            }
            assert!(w.why(member, id).contains(&own));
            sh(&w.repo(), &["branch", &format!("kept-{id}"), &own]);
            let path = w.space(id).path;
            w.book().retry(&path);
            assert_eq!(w.folder(member, id), folder);
            if id == 1 {
                w.set(1, "completed");
                w.settle();
            }
        }
    }

    #[test]
    fn what_was_committed_in_a_submodule_is_kept() {
        let mut w = World::new("submodule");
        let lib = w.root.join("lib");
        fs::create_dir(&lib).unwrap();
        sh(&lib, &["init", "--initial-branch=main"]);
        for (name, value) in [("user.name", "Test"), ("user.email", "test@example.com"), ("commit.gpgsign", "false")] {
            sh(&lib, &["config", name, value]);
        }
        commit(&lib, "f", "lib");
        let add = |dir: &Path, args: &[&str]| sh(dir, &[&["-c", "protocol.file.allow=always", "submodule"], args].concat());
        add(&w.repo(), &["add", &lib.display().to_string(), "lib"]);
        commit(&w.repo(), "g", "with lib");
        w.put(1, "Fix lib", "in_progress", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        add(&dir, &["update", "--init"]);
        let records = w.repo().join(".git/worktrees/task-1/modules");
        assert!(records.exists());
        assert!(w.clean_up(1, false).unwrap().contains("submodules"), "Git refuses that itself");
        fs::remove_dir_all(&dir).unwrap();
        w.settle();
        assert!(w.clean_up(1, false).unwrap().contains(&records.display().to_string()));
        assert!(w.why("Dev", 1).contains("what was committed in its submodules"));
        assert!(records.exists());
        fs::remove_dir_all(&records).unwrap();
        let path = w.space(1).path;
        w.book().retry(&path);
        assert_eq!(w.folder("Dev", 1), dir);
    }

    #[test]
    fn a_task_handed_to_another_role_gets_the_other_kind_of_folder() {
        let mut w = World::new("role");
        w.put(1, "One", "pending", "QA", json!({}));
        let check = w.folder("QA", 1);
        w.put(1, "One", "pending", "Dev", json!({}));
        w.settle();
        let dir = w.folder("Dev", 1);
        assert_ne!(dir, check);
        assert_eq!(sh(&dir, &["branch", "--show-current"]), "crewdinator/task-1-one");
        // The other way too, but not away from work that is there.
        w.put(1, "One", "pending", "QA", json!({}));
        fs::write(dir.join("f"), "edited").unwrap();
        w.settle();
        assert_eq!(w.folder("QA", 1), dir);
        let done = commit(&dir, "f", "edited");
        w.settle();
        assert_eq!(w.folder("QA", 1), dir);
        sh(&dir, &["reset", "--hard", "HEAD~1"]);
        w.settle();
        let check = w.folder("QA", 1);
        assert_eq!((sh(&check, &["branch", "--show-current"]), w.book().workspaces.len(), w.trees()), (String::new(), 3, 3), "the others stay on record");
        assert_ne!(sh(&check, &["rev-parse", "HEAD"]), done);
    }

    #[test]
    fn looking_leaves_the_index_of_an_agent_alone() {
        let mut w = World::new("index");
        let (dir, _) = w.dev_did_one();
        // As new to Git, which would note that down in the index.
        let old = std::time::SystemTime::now() - Duration::from_secs(1000);
        fs::File::options().write(true).open(dir.join("f")).unwrap().set_modified(old).unwrap();
        let index = w.repo().join(".git/worktrees/task-1/index");
        let before = fs::read(&index).unwrap();
        w.settle();
        assert_eq!(w.space(1).status(false), "not merged");
        assert!(fs::read(&index).unwrap() == before);
        sh(&dir, &["update-index", "--refresh"]);
        assert!(fs::read(&index).unwrap() != before, "or this shows nothing");
    }

    #[test]
    fn prompts_mention_worktrees_only_when_the_team_uses_them() {
        let mut team = Team::new("T");
        team.members = vec![Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa), Member { team_role: "Code review".into(), ..Member::new("Rob", Role::Custom) }];
        let prompts = |team: &Team| -> Vec<String> { std::iter::once(crate::prompt::render_lead(team, "")).chain(team.members.iter().map(|m| crate::prompt::render_member(team, m, "", None))).collect() };
        assert!(prompts(&team).iter().all(|p| !p.contains("worktree")));
        team.worktrees = true;
        let with = prompts(&team);
        assert!(with[0].contains(r#"{"reviews": "<task id>"}"#) && with[0].contains(r#"{"follows": "<task id>"}"#) && with[0].contains("never merges"));
        // Whether to commit there, and where the verdict goes, depends on the task: the note of its folder says it.
        assert!(with[1..].iter().all(|p| p.contains("commit everything before") && !p.contains("qa\"")));
        // Saved before the setting existed.
        let mut old = serde_json::to_value(&team).unwrap();
        old.as_object_mut().unwrap().remove("worktrees");
        assert!(!serde_json::from_value::<Team>(old).unwrap().worktrees);
    }

    #[test]
    fn the_prompts_agree_with_each_other_in_every_combination_of_the_settings() {
        use crate::team::SessionPolicy::{Adaptive, Fresh, Persistent};
        let mut w = World::new("combinations");
        w.dev_did_one();
        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        w.put(3, "Look around", "in_progress", "QA", json!({}));
        let ready = |place: Place| if let Place::Ready(spot) = place { Some(spot) } else { panic!("{place:?}") };
        let (work, check) = (ready(w.place("Dev", 1)), ready(w.place("QA", 2)));
        let begun = Some(Spot::begun(&w.team, &w.team.members[2], &w.list.tasks[2]));
        let verdict = r#"{"qa": "pass"}"#;
        for (policy, escalate_to, worktrees) in [Fresh, Persistent, Adaptive].into_iter().flat_map(|p| ["", "opus"].into_iter().flat_map(move |e| [false, true].map(|w| (p, e, w)))) {
            let mut team = w.team.clone();
            (team.sessions, team.escalate_to, team.worktrees) = (policy, escalate_to.into(), worktrees);
            let how = format!("{policy:?} {escalate_to:?} {worktrees}");
            let lead = crate::prompt::render_lead(&team, "");
            // One way to hand over work, whether it is new or reopened.
            assert_eq!(lead.contains("then message the teammate"), !worktrees, "{how}: {lead}");
            let hand_over = ["Give the teammate the task id when you hand it over", "message the teammate, with the task id, in a later step"];
            assert_eq!(hand_over.map(|t| lead.contains(t)), [!worktrees && policy != Adaptive, !worktrees && policy == Adaptive], "{how}: {lead}");
            // TaskCreate drops an owner and what a task waits for, and links are metadata of one TaskUpdate too.
            assert!(lead.contains("one TaskUpdate of it: `owner`") && lead.contains("`addBlockedBy`") && !lead.contains("`blockedBy`") && !lead.contains("with TaskCreate"), "{how}: {lead}");
            assert_eq!((lead.contains("`metadata`, an object"), lead.matches("follows\": \"<").count()), (worktrees || policy != Fresh, usize::from(worktrees || policy != Fresh)), "{how}: {lead}");
            assert_eq!((lead.contains("do not message the teammate about it"), lead.contains("worktree")), (worktrees, worktrees), "{how}");
            // One place for what to do with a change to finished work, and none for what a message of the app explains.
            assert!(lead.matches("status back to `pending`").count() == 1 && lead.matches("call ListAgents").count() == 1 && !lead.contains("merged\":"), "{how}: {lead}");
            // Nobody is asked for a check that nobody does.
            team.members.pop();
            let alone = crate::prompt::render_lead(&team, "");
            let of_checks = ["one QA task", "for its check", "has passed its check"];
            assert!(of_checks.iter().all(|t| lead.contains(t) == worktrees && !alone.contains(t)), "{how}: {alone}");
            team.members.clone_from(&w.team.members);
            assert_eq!(lead.contains("remembers nothing"), policy == Adaptive, "{how}");
            // One place for the verdict, and one text on when to give none.
            for (member, spot, verdicts) in [(0, None, 0), (0, work.as_ref(), 0), (2, None, 0), (2, check.as_ref(), 1), (2, begun.as_ref(), 1)] {
                let text = crate::prompt::render_member(&team, &team.members[member], "", spot);
                let apart = worktrees || spot.is_some();
                let judged = policy == Adaptive || !escalate_to.is_empty();
                assert_eq!(text.matches(verdict).count(), if apart { verdicts } else { usize::from(judged) }, "{how}: {text}");
                assert_eq!(text.matches("record nothing").count(), usize::from(apart || judged), "{how}: {text}");
                assert_eq!((text.contains("Check TaskList"), text.contains("## Your folder")), (!apart, apart), "{how}: {text}");
                assert_eq!(text.contains("It has not given you one yet"), apart && spot.is_none(), "{how}");
            }
        }
    }

    #[test]
    fn the_app_follows_its_teams_and_looks_only_now_and_then() {
        let mut w = World::new("app");
        let lists = crate::tasks::tests::Lists::new("worktree-app");
        let records = crate::ledger::tests::Records::new("worktree-app");
        let team = w.team.clone();
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        let dir = w.folder("Dev", 1);
        let done = commit(&dir, "f", "done");
        let store = crate::team::Store { teams: vec![team.clone(), Team::new("Other")], ..Default::default() };
        let mut f = crate::Factory::of(store, lists.board(), records.ledger(), std::mem::replace(&mut w.spaces, Workspaces::new(PathBuf::new())));
        lists.put(&team, 1, "Fix login", "completed", Some("Dev-ab12"));
        f.refresh_teams();
        f.workspaces.book(&team).finish();
        let book = f.workspaces.book(&team);
        assert!(matches!(&book.workspaces[0].kind, Kind::Work { finished, .. } if finished["1"].commit == done), "{:?}", book.workspaces);

        // How long after a look the next one comes, for the displayed team, a running one, and one that is neither.
        let board = lists.board();
        let after = |spaces: &mut Workspaces, shown: usize, running: &Running, seconds: u64| {
            let start = Instant::now();
            spaces.book(&team).looked = Some(start);
            spaces.refresh(std::slice::from_ref(&team), shown, &board, running, start + Duration::from_secs(seconds));
            let looks = spaces.book(&team).busy.is_some();
            spaces.book(&team).finish();
            looks
        };
        let (none, running) = (Running::new(), Running::from([(("T".to_string(), "Dev".to_string()), Agent::fake(73, "Dev"))]));
        assert_eq!([4, 6].map(|s| after(&mut f.workspaces, 1, &running, s)), [false, true]);
        assert_eq!([6, 31].map(|s| after(&mut f.workspaces, 0, &none, s)), [false, true]);
        assert!(!after(&mut f.workspaces, 1, &none, 99));

        f.clear_tasks();
        assert!(f.workspaces.book(&team).workspaces[0].cleared);
        assert_eq!(f.workspaces.left_by(&team), Some(w.root.join("trees").join(&team.id).as_path()));
    }

    /// The whole app on the team of a `World`, with agents that do only what the test has them do.
    struct App {
        w: World,
        lists: crate::tasks::tests::Lists,
        records: crate::ledger::tests::Records,
        f: crate::Factory,
    }

    impl App {
        fn new(test: &str) -> Self {
            crate::runner::STARTED.set(Some(Vec::new()));
            let w = World::new(test);
            let (lists, records) = (crate::tasks::tests::Lists::new(&format!("worktree-{test}")), crate::ledger::tests::Records::new(&format!("worktree-{test}")));
            let store = crate::team::Store { teams: vec![w.team.clone()], ..Default::default() };
            let f = crate::Factory::of(store, lists.board(), records.ledger(), Workspaces::new(w.root.join("trees")));
            Self { w, lists, records, f }
        }

        /// As when the app is started again, with what it saved, and then the team.
        fn restart(&mut self) {
            let store = serde_json::from_value(serde_json::to_value(&self.f.store).unwrap()).unwrap();
            self.f = crate::Factory::of(store, self.lists.board(), self.records.ledger(), Workspaces::new(self.w.root.join("trees")));
            self.start();
        }

        /// Starts the team: all of it in the team folder, on new sessions.
        fn start(&mut self) {
            crate::start_team(&self.f.store.teams[0], &mut self.f.running, &mut self.f.tags, &self.f.planner);
            let repo = self.w.repo().display().to_string();
            assert!(self.f.running.len() == 4 && self.f.running.values().all(|a| a.cwd == repo && a.conversation().is_none()));
            crate::runner::STARTED.set(Some(Vec::new()));
        }

        fn put(&self, id: u32, status: &str, owner: &str, more: Value) {
            let mut task = json!({ "id": id.to_string(), "subject": format!("Task {id}"), "status": status, "owner": owner });
            task.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            self.lists.write(&self.w.team, id, &task.to_string());
        }

        /// The agents started since the last call and in the ten refreshes from now, as (name, folder, session it is on).
        fn started(&mut self) -> Vec<(String, PathBuf, String)> {
            for _ in 0..10 {
                self.f.refresh_teams();
                settle(self.f.workspaces.book(&self.w.team), &self.w.team);
            }
            let all = crate::runner::STARTED.with_borrow_mut(|s| std::mem::take(s.as_mut().unwrap()));
            let start = |args: Vec<String>| {
                let flag = |flag: &str| args.iter().position(|a| a == flag).map_or(String::new(), |i| args[i + 1].clone());
                let name = crate::history::untag(&flag("--name")).to_string();
                let agent = self.agent(&name);
                // It is told in its system prompt what that folder is.
                let note = agent.spot.as_ref().map_or("", |s| &s.note);
                assert!(flag("--append-system-prompt").contains(note), "{name}: {note}");
                (name, PathBuf::from(&agent.cwd), flag("--resume"))
            };
            all.into_iter().map(start).collect()
        }

        fn agent(&self, name: &str) -> &Agent {
            &self.f.running[&("T".to_string(), name.to_string())]
        }

        /// The agent begins a turn that the app did not ask for.
        fn begin(&self, name: &str) {
            self.agent(name).replay(Some(r#"{"type":"command_lifecycle","state":"started"}"#));
        }

        /// The agent ends a turn in `session`.
        fn turn(&self, name: &str, session: &str) {
            for event in [
                json!({ "type": "assistant", "session_id": session, "message": { "model": "claude-sonnet-5-6", "usage": { "input_tokens": 5 }, "content": [] } }),
                json!({ "type": "result", "subtype": "success", "session_id": session }),
            ] {
                self.agent(name).replay(Some(&event.to_string()));
            }
        }

        fn verdict(&self, name: &str, task: u32, verdict: &str) {
            for event in [
                json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "id": verdict, "name": "TaskUpdate", "input": { "taskId": task.to_string(), "metadata": { "qa": verdict } } }] } }),
                json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": verdict, "content": "Updated" }] } }),
            ] {
                self.agent(name).replay(Some(&event.to_string()));
            }
        }

        /// What the app told the agent, over all its sessions.
        fn told(&self, name: &str) -> Vec<String> {
            self.agent(name).log(|log| log.iter().filter_map(|e| if let crate::runner::Entry::User(text) = e { Some(text.clone()) } else { None }).collect())
        }

        fn card(&mut self, id: u32) -> String {
            let team = self.w.team.clone();
            let task = self.f.board.list(&team).unwrap().tasks.iter().find(|t| t.id == id.to_string()).unwrap().clone();
            text(&draw(&egui::Context::default(), 400.0, None, |ui| self.f.workspaces.card(ui, &team, &task, &self.w.list, &mut self.f.running)))
        }

        fn tree(&self, id: u32) -> PathBuf {
            self.w.root.join("trees").join(&self.w.team.id).join(format!("task-{id}"))
        }
    }

    fn start(name: &str, folder: &Path, session: &str) -> (String, PathBuf, String) {
        (name.into(), folder.into(), session.into())
    }

    #[test]
    fn the_app_takes_a_task_from_its_first_edit_over_a_failed_check_to_the_next_one() {
        let mut a = App::new("whole");
        let (repo, dev, ann) = (a.w.repo(), a.tree(1), a.tree(2));
        a.put(1, "pending", "Dev", json!({}));
        a.put(2, "pending", "Ann", json!({}));
        let check = json!({ "blockedBy": ["1"], "metadata": { "reviews": "1" } });
        a.put(3, "pending", "QA", check.clone());
        // More work, on what QA has checked.
        a.put(4, "pending", "Dev", json!({ "blockedBy": ["3"] }));
        a.start();
        assert_eq!(a.started(), [start("Dev", &dev, ""), start("Ann", &ann, "")]);
        assert!(a.told("Dev").len() == 1 && a.told("Dev")[0].contains("#1") && a.told("Ann")[0].contains("#2") && a.told("QA").is_empty());

        // Both edit the same file.
        a.put(1, "in_progress", "Dev", json!({}));
        a.put(2, "in_progress", "Ann", json!({}));
        fs::write(ann.join("f"), "Ann's").unwrap();
        let first = commit(&dev, "f", "Dev's");
        a.turn("Ann", "a1");
        assert_eq!(a.started(), []);
        assert_eq!([&dev, &ann, &repo].map(|d| fs::read_to_string(d.join("f")).unwrap()), ["Dev's", "Ann's", "one"]);

        // QA gets the commit that Dev finished.
        a.put(1, "completed", "Dev", json!({}));
        a.turn("Dev", "d1");
        let started = a.started();
        let qa = PathBuf::from(&a.agent("QA").cwd);
        assert_eq!(started, [start("Dev", &repo, ""), start("QA", &qa, "")]);
        assert!(qa != repo && qa != dev && sh(&qa, &["rev-parse", "HEAD"]) == first);
        a.put(3, "in_progress", "QA", check.clone());
        a.verdict("QA", 1, "fail");
        a.put(3, "completed", "QA", check.clone());
        // It reports that to the lead.
        a.begin("T-lead");
        a.turn("QA", "q1");
        assert_eq!(a.started(), [start("QA", &repo, "")]);
        assert!(a.card(1).contains(&format!("QA: failed at {}", short(&first))) && !a.card(1).contains("out of date"), "{}", a.card(1));

        // Reopened: the same folder, branch and session, with the first commit in it.
        let branch = sh(&dev, &["branch", "--show-current"]);
        a.put(1, "pending", "Dev", json!({}));
        a.put(3, "pending", "QA", check.clone());
        a.turn("T-lead", "l1");
        assert_eq!(a.started(), [start("Dev", &dev, "d1")]);
        assert!(a.told("Dev").last().unwrap().contains("Task #1, which you completed in this session, was reopened"));
        assert_eq!((sh(&dev, &["branch", "--show-current"]), sh(&dev, &["rev-parse", "HEAD"])), (branch, first.clone()));
        a.put(1, "in_progress", "Dev", json!({}));
        assert_eq!(a.started(), []);
        let second = commit(&dev, "f", "Dev's, again");
        a.put(1, "completed", "Dev", json!({}));
        a.turn("Dev", "d1");
        assert_eq!(a.started(), [start("Dev", &repo, ""), start("QA", &qa, "q1")]);
        assert_eq!(sh(&qa, &["rev-parse", "HEAD"]), second);
        assert!(a.card(1).contains(&format!("QA: failed at {}, out of date", short(&first))), "{}", a.card(1));
        a.verdict("QA", 1, "pass");
        assert_eq!(a.started(), []);
        assert!(a.card(1).contains(&format!("QA: passed at {}", short(&second))) && a.card(3).contains(short(&second)), "{}", a.card(1));
        assert_eq!(a.told("T-lead"), Vec::<String>::new());

        // The app is closed while Ann and QA are at it. They go on where their work is, QA in the session that completed its
        // task before. Dev is done.
        a.restart();
        assert_eq!(a.started(), [start("Ann", &ann, ""), start("QA", &qa, "q1")]);
        assert_eq!((fs::read_to_string(ann.join("f")).unwrap().as_str(), sh(&qa, &["rev-parse", "HEAD"])), ("Ann's", second));
        assert!(a.told("Ann")[0].contains("#2"));
        assert_eq!(a.w.trees(), 3);
    }

    #[test]
    fn what_was_begun_on_work_that_is_done_again_waits_and_holds_nothing_up() {
        for policy in crate::team::SessionPolicy::ALL {
            let mut a = App::new(&format!("again-{}", policy.label()));
            a.f.store.teams[0].sessions = policy;
            let (dev, ann) = (a.tree(1), a.tree(3));
            let check = json!({ "blockedBy": ["1"], "metadata": { "reviews": "1" } });
            // One on another branch, and one on the same.
            let (after, follows) = (json!({ "blockedBy": ["1"] }), json!({ "blockedBy": ["1"], "metadata": { "follows": "1" } }));
            a.put(1, "pending", "Dev", json!({}));
            a.start();
            a.started();
            a.put(1, "in_progress", "Dev", json!({}));
            let first = commit(&dev, "f", "first");
            a.put(1, "completed", "Dev", json!({}));
            a.turn("Dev", "d1");
            a.put(2, "pending", "QA", check.clone());
            a.put(3, "pending", "Ann", after.clone());
            a.put(5, "pending", "Dev", follows.clone());
            a.started();
            let note = |a: &App, name: &str| a.told(name).pop().unwrap() + a.agent(name).spot.as_ref().map_or("", |s| &s.note);
            assert!(note(&a, "Ann").contains(&format!("git merge {first}")) && note(&a, "Dev").contains("task is #5"), "{policy:?}");
            // Both begin, and end their turns before they are done.
            a.put(3, "in_progress", "Ann", after.clone());
            a.put(5, "in_progress", "Dev", follows.clone());
            a.put(2, "in_progress", "QA", check.clone());
            assert_eq!(a.started(), []);
            a.turn("Ann", "a1");
            let session = a.agent("Dev").session_id().unwrap_or("d2".into());
            a.turn("Dev", &session);
            assert_eq!(a.started(), []);
            a.verdict("QA", 1, "fail");
            a.put(2, "completed", "QA", check.clone());
            a.begin("T-lead");
            a.turn("QA", "q1");
            a.started();
            a.put(1, "pending", "Dev", json!({}));
            a.put(2, "pending", "QA", check.clone());
            a.turn("T-lead", "l1");
            a.started();
            let told = a.told("Dev").pop().unwrap();
            assert!(numbers(&told)[0] == 1 && a.agent("Dev").status() == Status::Working && a.agent("Dev").cwd == dev.display().to_string(), "{policy:?}: {told}");
            a.put(1, "in_progress", "Dev", json!({}));
            let second = commit(&dev, "f", "second");
            a.put(1, "completed", "Dev", json!({}));
            let session = a.agent("Dev").session_id().unwrap_or("d3".into());
            a.turn("Dev", &session);
            a.started();
            // The check is of the new commit, whatever became of #5, and Ann is told to bring that in.
            let qa = PathBuf::from(&a.agent("QA").cwd);
            assert!(a.agent("QA").status() == Status::Working && sh(&qa, &["rev-parse", "HEAD"]) == second, "{policy:?}");
            assert!(a.agent("Ann").cwd == ann.display().to_string() && note(&a, "Ann").contains(&format!("git merge {second}")), "{policy:?}: {}", note(&a, "Ann"));
            assert!(numbers(&a.told("Dev").pop().unwrap())[0] == 5 && a.told("T-lead").is_empty(), "{policy:?}: {:?}", a.told("T-lead"));
        }
    }

    #[test]
    fn a_failed_setup_is_reported_once_and_the_task_starts_when_it_is_put_right() {
        let mut a = App::new("failed-setup");
        a.put(1, "pending", "Dev", json!({}));
        a.start();
        a.f.refresh_teams();
        // In the way of the worktree, which Git has not been asked for yet.
        fs::create_dir(a.tree(1)).unwrap();
        assert_eq!(a.started(), []);
        let said = std::mem::take(&mut a.f.planner.alerts);
        assert!(said.len() == 1 && said[0].1.contains("task #1 of Dev") && said[0].1.contains("is not a worktree"), "{said:?}");
        let lead = a.told("T-lead");
        assert!(lead.len() == 1 && lead[0].contains("Not started: task #1 of Dev") && a.told("Dev").is_empty(), "{lead:?}");
        assert!(a.card(1).contains("Paused, its worktree is not set up"), "{}", a.card(1));
        // An agent's own notification can begin like that one.
        let own = ("T".to_string(), "Not started: the nightly build".to_string(), false);
        a.f.notifications = vec![(said[0].0.clone(), said[0].1.clone(), true), own.clone()];
        a.f.refresh_teams();
        assert_eq!(a.f.notifications.len(), 2);

        // It does not hold up another task.
        a.put(2, "pending", "Dev", json!({}));
        let other = a.tree(2);
        assert_eq!(a.started(), [start("Dev", &other, "")]);
        let tree = a.tree(1);
        fs::remove_dir(&tree).unwrap();
        a.f.workspaces.book(&a.w.team).retry(&tree);
        a.put(2, "completed", "Dev", json!({}));
        a.turn("Dev", "d2");
        assert_eq!(a.started(), [start("Dev", &tree, "")]);
        assert!(a.f.planner.alerts.is_empty() && a.told("T-lead").len() == 1);
        assert_eq!(a.f.notifications, [own], "that pause is over");

        // Nor is it lost when the agent is restarted for that other task at the same time.
        let mut a = App::new("failed-setup-restart");
        a.put(1, "pending", "Dev", json!({}));
        a.put(2, "pending", "Dev", json!({}));
        a.start();
        a.f.refresh_teams();
        fs::create_dir(a.tree(1)).unwrap();
        assert_eq!(a.started(), [start("Dev", &a.tree(2), "")]);
        assert_eq!(a.f.planner.alerts.len(), 1, "for the user, whatever becomes of the agent");
    }

    #[test]
    fn turning_worktrees_on_or_off_leaves_the_work_under_way_where_it_is() {
        let mut a = App::new("switched");
        let (repo, tree) = (a.w.repo(), a.tree(2));
        a.f.store.teams[0].worktrees = false;
        a.put(1, "pending", "Dev", json!({}));
        a.start();
        assert_eq!(a.started(), []);
        a.begin("Dev");
        a.put(1, "in_progress", "Dev", json!({}));
        assert_eq!(a.started(), []);
        a.turn("Dev", "d1");
        assert_eq!(a.started(), []);

        a.f.store.teams[0].worktrees = true;
        a.put(2, "pending", "Dev", json!({}));
        // Those with nothing to do are told by a restart, for which they do not have to answer.
        assert_eq!(a.started(), [start("Ann", &repo, ""), start("QA", &repo, "")]);
        assert!(a.told("Ann").is_empty());
        let lead = a.told("T-lead");
        assert!(lead.len() == 1 && lead[0].contains("turned on Git worktrees") && lead[0].contains("do not commit it") && a.w.trees() == 0, "{lead:?}");
        a.turn("T-lead", "l1");
        a.put(1, "completed", "Dev", json!({}));
        a.turn("Dev", "d1");
        assert_eq!(a.started(), [start("Dev", &tree, "")]);

        a.put(2, "in_progress", "Dev", json!({}));
        a.f.store.teams[0].worktrees = false;
        a.turn("Dev", "d2");
        assert_eq!(a.started(), [start("Ann", &repo, ""), start("QA", &repo, "")]);
        let lead = a.told("T-lead");
        assert!(lead.len() == 2 && lead[1].contains("turned off Git worktrees") && lead[1].contains("do not hand it over again"), "{lead:?}");
        // The next one is done as without worktrees, and the last one goes on in its own when it is reopened.
        a.put(3, "pending", "Dev", json!({}));
        a.put(2, "completed", "Dev", json!({}));
        a.turn("Dev", "d2");
        assert_eq!(a.started(), [start("Dev", &repo, "")]);
        a.put(3, "completed", "Dev", json!({}));
        a.turn("Dev", "d3");
        assert_eq!(a.started(), [start("Dev", &repo, "")]);
        a.put(2, "pending", "Dev", json!({}));
        assert_eq!(a.started(), [start("Dev", &tree, "d2")]);
        assert_eq!(a.w.trees(), 1);
    }

    #[test]
    fn another_directory_changes_a_running_team_once_and_only_when_git_has_answered() {
        let mut a = App::new("other-directory");
        let (plain, other) = (a.w.root.join("plain"), a.w.root.join("other"));
        fs::create_dir(&plain).unwrap();
        sh(&a.w.root, &["clone", "repo", "other"]);
        let go = |a: &mut App, dir: &Path, typing| {
            for team in [&mut a.f.store.teams[0], &mut a.w.team] {
                (team.directory, team.worktrees_auto, team.typing) = (dir.display().to_string(), true, typing);
            }
        };
        let repo = a.w.repo();
        go(&mut a, &repo, false);
        a.start();
        assert_eq!(a.started(), []);

        // On the way to the other repository the path is one of a folder without any, and then empty.
        a.put(1, "pending", "Dev", json!({}));
        for dir in [&plain, &PathBuf::new()] {
            go(&mut a, dir, true);
            assert_eq!(a.started(), []);
            assert!(a.f.store.teams[0].worktrees && a.f.workspaces.book(&a.w.team).workspaces.is_empty());
        }
        // Then Git takes its time.
        go(&mut a, &other, false);
        let (answer, wait) = mpsc::channel::<()>();
        let dir = other.clone();
        let thread = thread::spawn(move || {
            let _ = wait.recv();
            run_job(&Job::Look, &[], &dir)
        });
        a.f.workspaces.book(&a.w.team).busy = Some(Busy { job: Job::Look, was: Vec::new(), dir: other.display().to_string(), thread });
        for _ in 0..10 {
            a.f.refresh_teams();
        }
        assert!(crate::runner::STARTED.with_borrow(|s| s.as_ref().unwrap().is_empty()));
        assert!(a.f.store.teams[0].worktrees && a.f.workspaces.book(&a.w.team).workspaces.is_empty());
        answer.send(()).unwrap();
        // Nobody hears of it, and the task that waited is done in the other repository.
        let tree = a.tree(1);
        assert_eq!(a.started(), [start("Dev", &tree, "")]);
        assert_eq!((a.f.workspaces.book(&a.w.team).workspaces[0].repo.clone(), a.w.trees()), (real(&other), 0));
        assert!(a.told("T-lead").is_empty(), "{:?}", a.told("T-lead"));

        // A real change is told once, and not as the user's.
        for (dir, says) in [(&plain, "are now off"), (&other, "are now on")] {
            go(&mut a, dir, false);
            assert_eq!(a.started(), [start("Ann", dir, ""), start("QA", dir, "")]);
            assert_eq!(a.started(), []);
            let lead = a.told("T-lead");
            let last = lead.last().unwrap();
            assert!(last.contains(says) && last.contains(&dir.display().to_string()) && !last.contains("The user turned"), "{lead:?}");
            a.turn("T-lead", "l1");
        }
        assert_eq!(a.told("T-lead").len(), 2);
    }

    #[test]
    fn a_paused_team_starts_no_agent_and_makes_no_worktree_when_its_directory_changes() {
        let mut a = App::new("paused-directory");
        let (repo, plain, other) = (a.w.repo(), a.w.root.join("plain"), a.w.root.join("other"));
        fs::create_dir(&plain).unwrap();
        sh(&a.w.root, &["clone", "repo", "other"]);
        let go = |a: &mut App, dir: &Path| {
            for team in [&mut a.f.store.teams[0], &mut a.w.team] {
                (team.directory, team.worktrees_auto) = (dir.display().to_string(), true);
            }
        };
        go(&mut a, &repo);
        a.start();
        assert_eq!(a.started(), []);
        // One worktree is asked for just before the pause, and another task comes during it.
        a.put(1, "pending", "Dev", json!({}));
        a.f.refresh_teams();
        assert_eq!(a.f.workspaces.book(&a.w.team).queue.len(), 1);
        a.begin("T-lead");
        a.agent("T-lead").pause();
        a.turn("T-lead", "l1");
        assert!(a.agent("T-lead").paused());
        a.put(2, "pending", "Ann", json!({}));
        for (dir, on) in [(&repo, true), (&plain, false), (&other, true)] {
            go(&mut a, dir);
            assert_eq!(a.started(), [], "{dir:?}");
            assert_eq!(a.f.store.teams[0].worktrees, on, "the setting follows: {dir:?}");
            assert!(!a.tree(1).exists() && !a.tree(2).exists(), "{dir:?}");
            assert!(["T-lead", "Dev", "Ann", "QA"].iter().all(|n| a.told(n).is_empty()), "{dir:?}");
        }
        // The user goes on: the work starts in the new directory's repository, and nobody hears of the way there.
        a.f.running.get_mut(&("T".to_string(), "T-lead".to_string())).unwrap().send("Go on", &[]);
        a.turn("T-lead", "l1");
        let (dev, ann) = (a.tree(1), a.tree(2));
        let mut started = a.started();
        started.sort();
        assert_eq!(started, [start("Ann", &ann, ""), start("Dev", &dev, "")]);
        assert!(a.f.workspaces.book(&a.w.team).workspaces.iter().all(|w| w.repo == real(&other)));
        assert_eq!((a.w.trees(), a.told("T-lead")), (0, vec!["Go on".to_string()]));
    }

    #[test]
    fn a_task_whose_worktree_was_not_planned_yet_goes_to_the_team_folder_when_the_new_directory_has_no_repository() {
        let mut w = World::new("unplanned");
        w.team.worktrees_auto = true;
        let runs = Running::from([(("T".to_string(), "Dev".to_string()), Agent::fake(74, "Dev"))]);
        w.settle();
        w.spaces.follow_default(std::slice::from_mut(&mut w.team), &runs);
        w.put(1, "One", "pending", "Dev", json!({}));
        assert_eq!((w.ask("Dev", 1), w.ask("Dev", 1)), (Place::Preparing, Place::Preparing));
        assert_eq!(w.book().queue.len(), 1);
        w.team.directory = w.root.display().to_string();
        w.settle();
        assert!(w.book().workspaces[0].commit.is_empty(), "held back");
        w.spaces.follow_default(std::slice::from_mut(&mut w.team), &runs);
        assert_eq!((w.team.worktrees, w.ask("Dev", 1)), (false, Place::Off));
        w.settle();
        assert_eq!(w.trees(), 0);
    }

    /// Draws `add` in a panel of `width`, clicks the text `click` if given, and returns the texts and where they are.
    pub fn draw(ctx: &egui::Context, width: f32, click: Option<&str>, mut add: impl FnMut(&mut egui::Ui)) -> Vec<(egui::Rect, String)> {
        let mut frame = |events| {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 1000.0));
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                let panel = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 1000.0));
                add(&mut ui.new_child(egui::UiBuilder::new().max_rect(panel)));
            });
            let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some((t.visual_bounding_rect(), t.galley.text().to_string())) } else { None });
            let texts: Vec<_> = texts.collect();
            output.drop_without_applying_deltas();
            texts
        };
        frame(vec![]);
        let texts = frame(vec![]);
        let Some(click) = click else { return texts };
        let at = texts.iter().find(|(_, t)| t == click).unwrap_or_else(|| panic!("no {click:?} in {texts:?}")).0.center();
        frame(vec![egui::Event::PointerMoved(at)]);
        let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        frame(vec![button(true)]);
        frame(vec![button(false)]);
        frame(vec![])
    }

    fn text(texts: &[(egui::Rect, String)]) -> String {
        texts.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn a_task_card_shows_its_workspace_and_the_ways_out() {
        let ctx = egui::Context::default();
        theme::set_up(&ctx);
        let mut w = World::new("card");
        let team = w.team.clone();
        let mut running = Running::from([(("T".to_string(), "Dev".to_string()), Agent::fake(71, "Dev"))]);
        let mut card = |w: &mut World, id: u32, click: Option<&str>| {
            let task = w.list.tasks.iter().find(|t| t.id == id.to_string()).unwrap().clone();
            // The card in the tasks panel at its narrowest, less its margins.
            let texts = draw(&ctx, 158.0, click, |ui| {
                theme::compact(ui);
                w.spaces.card(ui, &team, &task, &w.list, &mut running)
            });
            // Glyphs are rounded out to whole pixels.
            assert!(texts.iter().all(|(rect, _)| rect.right() <= 159.5), "too wide: {texts:?}");
            (text(&texts), running.values().next().unwrap().log(|l| l.iter().count()))
        };
        w.put(1, "Fix login", "in_progress", "Dev", json!({}));
        assert_eq!(card(&mut w, 1, None).0, "", "no workspace, nothing to say");
        w.ask("Dev", 1);
        assert!(card(&mut w, 1, None).0.contains("being set up"));
        let dev = w.folder("Dev", 1);
        let base = w.space(1).commit;
        let shown = card(&mut w, 1, None).0;
        assert!(shown.contains(&w.branch(1)) && shown.contains(short(&base)) && shown.contains(&dev.display().to_string()), "{shown}");

        // The check waits: ask for a commit, or take the last one.
        let first = commit(&dev, "f", "first");
        fs::write(dev.join("f"), "more").unwrap();
        w.set(1, "completed");
        w.settle();
        let (shown, sent) = card(&mut w, 1, Some("Ask Dev to commit"));
        assert!(shown.contains("Not ready to be checked or merged: uncommitted files: 1") && sent == 1, "{shown}");
        let shown = card(&mut w, 1, Some("Review the last commit anyway")).0;
        assert!(shown.contains(&format!("Finished at commit {}", short(&first))), "{shown}");

        w.put(2, "Test login", "pending", "QA", json!({ "blockedBy": ["1"] }));
        let qa = w.folder("QA", 2);
        w.verdict("QA", &qa, "1", true);
        w.settle();
        let verdict = format!("QA: passed at {}", short(&first));
        // Done, but without a verdict; also when somebody else recorded one.
        let kind = w.book().workspaces[0].kind.clone();
        w.set(2, "completed");
        w.settle();
        if let Kind::Work { verdicts, .. } = &mut w.book().workspaces[0].kind {
            verdicts[0].by = "Ann".into();
        }
        assert!(card(&mut w, 1, None).0.contains("Checked by QA, no result recorded"));
        // Not of what is out of date by now.
        if let Kind::Work { finished, .. } = &mut w.book().workspaces[0].kind {
            finished.get_mut("1").unwrap().commit = base;
        }
        assert!(!card(&mut w, 1, None).0.contains("Checked by"));
        w.book().workspaces[0].kind = kind;
        assert!(!card(&mut w, 1, None).0.contains("Checked by"));
        let shown = (card(&mut w, 1, None).0, card(&mut w, 2, None).0);
        assert!(shown.0.contains(&verdict) && shown.1.contains(&format!("Checks commit {} of #1", short(&first))) && !(shown.0.clone() + &shown.1).contains("out of date"), "{shown:?}");
        // Finished again, at a later commit.
        w.set(1, "in_progress");
        w.settle();
        commit(&dev, "f", "second");
        w.set(1, "completed");
        w.settle();
        let shown = (card(&mut w, 1, None).0, card(&mut w, 2, None).0);
        let stale = format!("{verdict}, out of date");
        assert!(shown.0.contains(&stale) && shown.1.contains("of #1, out of date"), "{shown:?}");
        // It stays so before the first look after a restart, and once the branch is merged and removed.
        w.restart();
        w.book();
        assert!(card(&mut w, 1, None).0.contains(&stale));
        sh(&w.repo(), &["merge", &w.branch(1)]);
        w.settle();
        assert_eq!(w.clean_up(1, true), None);
        let shown = card(&mut w, 1, None).0;
        assert!(shown.contains("gone, and so is any branch") && shown.contains(&stale), "{shown}");
        // Done again in the team folder: the agent and the user are told where the earlier work is.
        w.set(1, "pending");
        w.settle();
        w.why("Dev", 1);
        let shown = card(&mut w, 1, Some("Use the team folder instead")).0;
        let last = sh(&w.repo(), &["rev-parse", "HEAD"]);
        assert!(shown.contains(&format!("earlier work is on branch {}, last at {}", w.branch(1), short(&last))), "{shown}");
        let Place::Ready(Spot { note, .. }) = w.place("Dev", 1) else { panic!() };
        assert!(note.contains(&w.branch(1)) && note.contains(short(&last)), "{note}");

        // One that waits before it has a workspace, until it can start.
        w.put(4, "Check nothing", "pending", "QA", json!({ "metadata": { "reviews": "99" } }));
        let why = w.why("QA", 4);
        let shown = card(&mut w, 4, None).0;
        assert!(why.contains("99") && shown == format!("Paused: {why}"), "{shown}");
        w.put(4, "Check nothing", "pending", "QA", json!({}));
        w.folder("QA", 4);
        assert!(!card(&mut w, 4, None).0.contains("Paused"));

        // A setup that failed.
        w.put(3, "Three", "pending", "Dev", json!({}));
        w.ask("Dev", 3);
        let path = w.space(3).path;
        fs::create_dir(&path).unwrap();
        w.why("Dev", 3);
        let shown = card(&mut w, 3, Some("Try again")).0;
        assert!(shown.contains("being set up"), "{shown}");
        assert!(w.why("Dev", 3).contains("is not a worktree"));
        let shown = card(&mut w, 3, Some("Use the team folder instead")).0;
        assert!(shown.contains("In the team folder") && !shown.contains("earlier work"), "{shown}");
        assert_eq!(w.folder("Dev", 3), w.repo());
    }

    #[test]
    fn the_settings_list_every_workspace_and_clean_up_on_a_click_only() {
        let ctx = egui::Context::default();
        let mut w = World::new("settings");
        // The home folder can be behind a link, while a session in a terminal reports the real folder.
        #[cfg(unix)]
        {
            fs::create_dir(w.root.join("trees")).unwrap();
            std::os::unix::fs::symlink(w.root.join("trees"), w.root.join("link")).unwrap();
            w.spaces = Workspaces::new(w.root.join("link"));
        }
        let (dir, _) = w.dev_did_one();
        let mut agent = Agent::fake(72, "Dev");
        agent.cwd = dir.display().to_string();
        let mut running = Running::from([(("T".to_string(), "Dev".to_string()), agent)]);
        let mut sessions = Vec::new();
        let settings = |w: &mut World, running: &Running, sessions: &[live::Session], click: Option<&str>| {
            let mut team = w.team.clone();
            let texts = draw(&ctx, 324.0, click, |ui| w.spaces.settings(ui, &mut team, running, sessions));
            assert!(texts.iter().all(|(rect, _)| rect.right() <= 324.5), "too wide: {texts:?}");
            w.team = team;
            text(&texts)
        };
        // Its task has left the list.
        w.list.tasks.clear();
        w.settle();
        let button = "Remove the folder, keep the branch";
        let shown = settings(&mut w, &running, &sessions, Some(button));
        assert!(shown.contains("#1 Fix login") && shown.contains("running, not merged") && shown.contains(&dir.display().to_string()), "{shown}");
        assert!(w.book().queue.is_empty(), "an agent runs there");
        running.values().for_each(|a| a.replay(None));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        sessions.push(live::Session { cwd: fs::canonicalize(&dir).unwrap().display().to_string(), updated_at: now, ended: false, agents: Vec::new() });
        let shown = settings(&mut w, &running, &sessions, Some(button));
        assert!(shown.contains("running, not merged") && w.book().queue.is_empty(), "one in a terminal: {shown}");
        // One that ended does not count.
        sessions[0].ended = true;
        settings(&mut w, &running, &sessions, Some(button));
        assert_eq!(w.book().queue.len(), 1);
        w.settle();
        assert!(!dir.exists());
        let shown = settings(&mut w, &running, &sessions, Some("Delete the branch"));
        assert!(shown.contains("folder removed, not merged") && w.book().queue.is_empty(), "{shown}");
        running.clear();

        // The switch: off at any time, on only where it can work.
        let switch = "Give each task its own Git worktree";
        settings(&mut w, &running, &sessions, Some(switch));
        assert!(!w.team.worktrees);
        w.team.directory = w.root.join("trees").display().to_string();
        assert!(settings(&mut w, &running, &sessions, None).contains("Checking"));
        w.settle();
        let shown = settings(&mut w, &running, &sessions, Some(switch));
        assert!(shown.contains("Not available: fatal: not a git repository") && !w.team.worktrees, "{shown}");
        w.team.directory = String::new();
        assert!(settings(&mut w, &running, &sessions, None).contains("the team has no directory"));
    }

    /// A task of a random run as it really is, whatever the app believes.
    #[derive(Clone, Debug, Default)]
    struct Real {
        status: &'static str,
        owner: Option<&'static str>,
        after: Vec<u32>,
        follows: Option<u32>,
        /// What it checks; empty for work.
        of: Vec<u32>,
        /// The commit it was last finished at; None also while it was completed with changes that are not committed.
        finished: Option<String>,
        /// What QA said last, and of which commit.
        verdict: Option<(String, bool)>,
        /// How often it is still going to fail; for a check of several, how often one of them does although it is fine by
        /// itself.
        fails: usize,
        /// The commit whose changes the lead brought over without a merge, and the one it said that of.
        squashed: Option<String>,
        merged: Option<String>,
        /// A check that the lead marked completed though nobody did it.
        closed: bool,
    }

    /// What the lead is going to do.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Act {
        Own(u32),
        Reopen(u32),
        Merge(u32),
        /// Merges it, or says that its changes are there already.
        Land(u32),
        Tidy(u32),
    }

    const MEMBERS: [&str; 3] = ["Dev", "Ann", "QA"];

    /// A random run: a lead, two developers and QA that do as their prompts and the app's messages say, one step at a time,
    /// between the refreshes of the whole app.
    struct Office {
        a: App,
        rng: crate::sessions::tests::Rng,
        tasks: BTreeMap<u32, Real>,
        /// The task each member is on in its turn, how far it is, and what has to be in its folder once it has merged.
        doing: BTreeMap<&'static str, (u32, usize, Vec<String>)>,
        /// The same for those that ended their turn before they were done, and in which folder: until somebody answers, or
        /// the app starts them on something.
        asks: BTreeMap<&'static str, (String, (u32, usize, Vec<String>))>,
        todo: VecDeque<Act>,
        /// How many of the app's messages the lead has read, and how many there were of tasks that are not started.
        read: usize,
        news: usize,
        /// The most of those that there can be.
        reasons: usize,
        /// The files that are not committed.
        files: BTreeMap<PathBuf, String>,
        commits: Vec<String>,
        /// How many requests of the user are still to come.
        requests: usize,
        counter: usize,
    }

    /// The numbers of the tasks a text names, in its order.
    fn numbers(text: &str) -> Vec<u32> {
        text.split('#').skip(1).filter_map(|t| t.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()).collect()
    }

    fn has_commit(dir: &Path, commit: &str) -> bool {
        run(git(dir).args(["merge-base", "--is-ancestor", commit, "HEAD"]), READ).is_ok()
    }

    impl Office {
        fn new(seed: u64) -> Self {
            let mut a = App::new(&format!("office-{seed}"));
            let mut rng = crate::sessions::tests::Rng(seed);
            let team = &mut a.f.store.teams[0];
            team.sessions = crate::team::SessionPolicy::ALL[seed as usize % 3];
            team.escalate_to = ["", "opus"][rng.below(2)].into();
            a.w.team = team.clone();
            a.start();
            let requests = 3 + rng.below(3);
            Self { a, rng, requests, tasks: BTreeMap::new(), doing: BTreeMap::new(), asks: BTreeMap::new(), todo: VecDeque::new(), read: 0, news: 0, reasons: 0, files: BTreeMap::new(), commits: Vec::new(), counter: 0 }
        }

        fn write(&self, id: u32) {
            let t = &self.tasks[&id];
            let ids = |ids: &[u32]| ids.iter().map(u32::to_string).collect::<Vec<_>>();
            let mut links = serde_json::Map::new();
            if let [of] = t.of[..] {
                links.insert("reviews".into(), of.to_string().into());
            }
            links.extend(t.follows.map(|id| ("follows".to_string(), id.to_string().into())));
            links.extend(t.merged.clone().map(|c| ("merged".to_string(), c.into())));
            let owner = t.owner.map(|o| crate::prompt::tagged(o, &self.a.f.tags["T"]));
            self.a.put(id, t.status, "", json!({ "owner": owner, "blockedBy": ids(&t.after), "metadata": links }));
        }

        fn set(&mut self, id: u32, status: &'static str) {
            self.tasks.get_mut(&id).unwrap().status = status;
            self.write(id);
        }

        /// Puts a task on the list as TaskCreate does, without what it takes a TaskUpdate for.
        fn create(&mut self, task: Real) -> u32 {
            let id = self.tasks.len() as u32 + 1;
            self.reasons += 1;
            self.tasks.insert(id, Real { status: "pending", ..Real::default() });
            self.write(id);
            self.tasks.insert(id, Real { status: "pending", ..task });
            id
        }

        fn works(&self) -> Vec<u32> {
            self.tasks.iter().filter(|(_, t)| t.of.is_empty()).map(|(id, _)| *id).collect()
        }

        fn checks(&self, of: u32) -> impl Iterator<Item = u32> {
            self.tasks.iter().filter(|(_, t)| t.of == [of]).map(|(id, _)| *id).collect::<Vec<_>>().into_iter()
        }

        /// The work that the task is, or is the check of.
        fn pieces(&self, id: u32) -> Vec<u32> {
            if self.tasks[&id].of.is_empty() { vec![id] } else { self.tasks[&id].of.clone() }
        }

        /// One that is on the list already, so no two wait for each other.
        fn plan(&mut self) {
            self.requests -= 1;
            let all: Vec<u32> = self.tasks.keys().copied().collect();
            let after = (0..self.rng.below(3)).filter_map(|_| self.rng.pick(&all)).collect();
            let follows = self.rng.pick(&self.works()).filter(|_| self.rng.below(4) == 0);
            let (owner, fails) = (Some(MEMBERS[self.rng.below(2)]), self.rng.below(4).saturating_sub(1));
            let work = self.create(Real { owner, after, follows, fails, ..Real::default() });
            self.todo.push_back(Act::Own(work));
            if self.rng.below(3) > 0 {
                let check = self.create(Real { owner: Some("QA"), after: vec![work], of: vec![work], ..Real::default() });
                self.todo.push_back(Act::Own(check));
            } else {
                self.tasks.get_mut(&work).unwrap().fails = 0;
            }
            let works = self.works();
            if works.len() > 1 && self.rng.below(3) == 0 {
                let of = vec![work, works[self.rng.below(works.len() - 1)]];
                let fails = self.rng.below(4).saturating_sub(2);
                let check = self.create(Real { owner: Some("QA"), after: of.clone(), of, fails, ..Real::default() });
                self.todo.push_back(Act::Own(check));
            }
        }

        fn working(&self, name: &str) -> bool {
            self.a.agent(name).status() == crate::runner::Status::Working
        }

        /// The agent is in a session from here on: that of before, or a new one.
        fn turn_begins(&mut self, name: &str) {
            self.counter += 1;
            let agent = self.a.agent(name);
            let session = agent.session_id().unwrap_or_else(|| format!("{name}-{}", self.counter));
            agent.replay(Some(&json!({ "type": "system", "session_id": session }).to_string()));
        }

        fn turn_ends(&mut self, name: &str) {
            let session = self.a.agent(name).session_id().unwrap();
            self.a.turn(name, &session);
        }

        fn tree(&mut self, id: u32) -> PathBuf {
            let id = id.to_string();
            self.a.f.workspaces.book(&self.a.w.team).workspaces.iter().find(|w| !w.cleared && w.tasks.iter().any(|(t, _)| *t == id)).unwrap().path.clone()
        }

        fn commit_all(&mut self, dir: &Path) {
            // One that went on with the same branch while this one waited can have committed it.
            if !self.files.keys().any(|f| f.starts_with(dir)) {
                return;
            }
            sh(dir, &["add", "--all"]);
            sh(dir, &["commit", "-m", "work"]);
            self.commits.push(sh(dir, &["rev-parse", "HEAD"]));
            self.files.retain(|file, _| !file.starts_with(dir));
        }

        /// A refresh of the app, and what has to hold after it.
        fn refresh(&mut self) {
            let team = self.a.w.team.clone();
            // Time passes for the app as the seed has it, not as the machine does.
            self.a.f.workspaces.book(&team).looked = Some(Instant::now()).filter(|_| self.rng.below(4) > 0);
            self.a.f.refresh_teams();
            while self.a.f.workspaces.book(&team).busy.as_ref().is_some_and(|b| !b.thread.is_finished()) {
                thread::yield_now();
            }
            assert_eq!(self.a.f.planner.alerts, [], "nothing is for the user to put right");
            for (file, text) in &self.files {
                assert_eq!(fs::read_to_string(file).ok().as_ref(), Some(text), "{}", file.display());
            }
            let repo = self.a.w.repo();
            for name in MEMBERS {
                if !self.working(name) || self.doing.contains_key(name) {
                    continue;
                }
                let id = numbers(self.a.told(name).last().unwrap())[0];
                let (task, cwd) = (self.tasks[&id].clone(), PathBuf::from(&self.a.agent(name).cwd));
                assert!(task.owner == Some(name) && task.status != "completed" && cwd != repo, "{name} is started on #{id} in {}: {task:?}", cwd.display());
                let mut brings = Vec::new();
                let first = task.status == "pending";
                for before in &task.after {
                    assert!(!first || self.tasks[before].status == "completed", "#{id} is started before #{before} is done");
                }
                if task.of.is_empty() {
                    for piece in task.after.iter().filter(|_| first).flat_map(|id| self.pieces(*id)) {
                        let of = &self.tasks[&piece];
                        let commit = of.finished.clone().filter(|_| of.status == "completed").expect("it is started on work that is finished");
                        assert_ne!(of.verdict, Some((commit.clone(), false)), "#{id} is started on #{piece}, which failed");
                        brings.push(commit);
                    }
                    // What was done for it before is there.
                    brings.extend(task.finished);
                } else {
                    let head = sh(&cwd, &["rev-parse", "HEAD"]);
                    for of in &task.of {
                        let of = &self.tasks[of];
                        let commit = of.finished.as_ref().unwrap();
                        let landed = task.of.len() > 1 && (of.squashed.as_ref() == Some(commit) || has_commit(&cwd, commit));
                        assert!(head == *commit || landed, "#{id} checks {head}, not {commit}: {of:?}");
                    }
                }
                self.doing.insert(name, (id, 0, brings));
                self.asks.remove(name);
            }
            let mut folders: Vec<&String> = MEMBERS.iter().filter(|m| self.working(m)).map(|m| &self.a.agent(m).cwd).collect();
            folders.sort();
            assert!(folders.windows(2).all(|two| two[0] != two[1]), "two agents are at work in one folder: {folders:?}");
        }

        /// Somebody answers the member, if its task can go on where it was.
        fn answer(&mut self, name: &'static str) {
            let Some((cwd, (id, ..))) = self.asks.get(name).cloned() else { return };
            // What was finished on the same branch gets the commit that the app sees first.
            let seen = self.a.f.workspaces.book(&self.a.w.team).workspaces.iter().filter(|w| w.path == Path::new(&cwd)).all(|w| match &w.kind {
                Kind::Work { finished, .. } => w.tasks.iter().map(|(id, _)| (id, &self.tasks[&id.parse().unwrap()])).all(|(id, t)| t.status != "completed" || finished.get(id).map(|f| &f.commit) == t.finished.as_ref()),
                Kind::Review { .. } => true,
            });
            let free = seen && self.tasks[&id].after.iter().all(|id| self.tasks[id].status == "completed") && !MEMBERS.iter().any(|m| self.working(m) && self.a.agent(m).cwd == cwd);
            if free && self.a.agent(name).cwd == cwd && self.rng.below(4) == 0 {
                self.a.begin(name);
                self.turn_begins(name);
                self.doing.extend(self.asks.remove(name).map(|(_, was)| (name, was)));
            }
        }

        /// The next thing the member does in its turn.
        fn member(&mut self, name: &'static str) {
            let Some((id, step, brings)) = self.doing.get(name).cloned() else { return self.answer(name) };
            let cwd = PathBuf::from(&self.a.agent(name).cwd);
            if (1..4).contains(&step) && self.rng.below(12) == 0 {
                self.turn_ends(name);
                self.asks.extend(self.doing.remove(name).map(|was| (name, (cwd.display().to_string(), was))));
                return;
            }
            let work = self.tasks[&id].of.is_empty();
            let mut next = step + 1;
            match step {
                0 => {
                    self.turn_begins(name);
                    self.set(id, "in_progress");
                }
                1 if work => {
                    let agent = self.a.agent(name);
                    let note = agent.spot.as_ref().unwrap().note.clone() + self.a.told(name).last().unwrap();
                    let mut merges: Vec<&str> = note.split("`git merge ").skip(1).map(|t| t.split('`').next().unwrap()).collect();
                    merges.dedup();
                    for commit in merges {
                        // Each task has a file of its own. Where two versions of one meet, that of the work itself is the newer.
                        let side = if has_commit(&self.a.w.repo(), commit) { "ours" } else { "theirs" };
                        sh(&cwd, &["merge", "-X", side, "-m", "merge", commit]);
                    }
                    for commit in brings {
                        assert!(has_commit(&cwd, &commit), "{name} cannot get {commit} for #{id}: {note}");
                    }
                    self.commits.push(sh(&cwd, &["rev-parse", "HEAD"]));
                }
                2 if work => {
                    self.counter += 1;
                    let (file, text) = (cwd.join(format!("task-{id}")), format!("{}", self.counter));
                    fs::write(&file, &text).unwrap();
                    self.files.insert(file, text);
                    // The user or a teammate asks for something else: it goes on the list.
                    if self.requests > 0 && self.rng.below(8) == 0 {
                        self.requests -= 1;
                        let asked = self.create(Real { owner: Some(name), ..Real::default() });
                        self.write(asked);
                    }
                }
                3 if work => match self.rng.below(6) {
                    // It forgets to.
                    0 => {}
                    1 | 2 => {
                        self.commit_all(&cwd);
                        next = 2;
                    }
                    _ => self.commit_all(&cwd),
                },
                1 => {
                    let (head, check) = (sh(&cwd, &["rev-parse", "HEAD"]), self.tasks[&id].clone());
                    let bad = self.rng.pick(&check.of).filter(|_| check.fails > 0);
                    for of in check.of.iter().copied() {
                        let work = self.tasks.get_mut(&of).unwrap();
                        let there = |c: &String| work.status == "completed" && (has_commit(&cwd, c) || work.squashed.as_ref() == Some(c));
                        // One of several can have been done again since they were merged.
                        let Some(commit) = (if check.of.len() == 1 { Some(head.clone()) } else { work.finished.clone().filter(there) }) else { continue };
                        let pass = work.fails == 0 && bad != Some(of);
                        work.fails = work.fails.saturating_sub(1);
                        work.verdict = Some((commit, pass));
                        self.a.verdict(name, of, if pass { "pass" } else { "fail" });
                    }
                    self.tasks.get_mut(&id).unwrap().fails = check.fails.saturating_sub(1);
                    next = 4;
                }
                4 => {
                    if work {
                        let clean = !self.files.keys().any(|f| f.starts_with(&cwd));
                        self.tasks.get_mut(&id).unwrap().finished = clean.then(|| sh(&cwd, &["rev-parse", "HEAD"]));
                        self.reasons += 1;
                    }
                    self.set(id, "completed");
                }
                _ => {
                    self.turn_ends(name);
                    self.doing.remove(name);
                    self.report(id);
                    return;
                }
            }
            self.doing.get_mut(name).unwrap().1 = next;
        }

        /// The lead reads that a task was completed.
        fn report(&mut self, id: u32) {
            let task = self.tasks[&id].clone();
            let failed: Vec<Act> = task.of.iter().filter(|of| self.tasks[of].verdict.as_ref().is_some_and(|(_, pass)| !pass)).map(|of| Act::Reopen(*of)).collect();
            match task.of[..] {
                _ if !failed.is_empty() => self.todo.extend(failed.into_iter().chain([Act::Reopen(id)])),
                // The work was done again during the check, or still is.
                [of] if self.tasks[&of].status != "completed" || self.tasks[&of].verdict.as_ref().map(|(c, _)| c) != self.tasks[&of].finished.as_ref() => self.todo.push_back(Act::Reopen(id)),
                // It merges what passed at once, or when it is told that it has to.
                [of] if self.rng.below(3) > 0 => self.todo.push_back(Act::Merge(of)),
                [] if self.rng.below(3) == 0 => self.todo.push_back(Act::Merge(id)),
                _ => {}
            }
            // The user wants something else after all.
            if self.rng.below(12) == 0 {
                let works = self.pieces(id);
                let checks: Vec<u32> = works.iter().flat_map(|of| self.checks(*of)).collect();
                self.todo.extend(works.into_iter().chain(checks).map(Act::Reopen));
            }
        }

        fn lead(&mut self) {
            let name = "T-lead";
            if self.a.agent(name).status() == crate::runner::Status::Exited {
                // The user starts it again.
                if self.rng.below(5) == 0 {
                    let (team, f) = (self.a.w.team.clone(), &mut self.a.f);
                    let agent = &f.running[&("T".to_string(), name.to_string())];
                    let r = crate::sessions::Restart { team: "T".into(), agent: name.into(), resume: agent.conversation(), ..Default::default() };
                    crate::sessions::restart_by_hand(&team, r, None, &mut f.running, &mut f.tags, &mut f.planner, &mut f.ledger, &f.board, &mut f.workspaces);
                    // It is told again of what it has to do something about.
                    self.reasons += self.tasks.len();
                }
                return;
            }
            if !self.working(name) {
                if !self.todo.is_empty() || self.requests > 0 && self.rng.below(4) == 0 {
                    self.a.begin(name);
                    self.turn_begins(name);
                }
                return;
            }
            self.turn_begins(name);
            let told = self.a.told(name);
            for text in &told[self.read..] {
                // It waits for a member that waits for an answer.
                if text.contains("is not completed yet") || text.contains("is being worked on") || text.contains("in the same worktree, so") {
                    continue;
                }
                self.news += 1;
                if text.contains("not ready to be checked or merged") {
                    self.todo.extend(numbers(text).first().copied().map(Act::Tidy));
                    continue;
                }
                let (what, why) = text.lines().next().unwrap().split_once(". ").unwrap();
                let id = numbers(why).first().copied();
                self.todo.extend(match id {
                    _ if why.starts_with("It has no owner") => numbers(what).into_iter().map(Act::Own).collect(),
                    Some(id) if why.contains("failed its check: reopen it") => [Act::Reopen(id)].into_iter().chain(self.checks(id).map(Act::Reopen)).collect(),
                    Some(id) if why.contains("uncommitted files") => vec![Act::Tidy(id)],
                    Some(_) if why.contains("merge its branch") => numbers(why).into_iter().map(Act::Land).collect(),
                    _ => panic!("the lead does not know what to do: {text}"),
                });
            }
            self.read = told.len();
            match self.todo.pop_front() {
                Some(act) => self.act(act),
                None if self.requests > 0 && self.rng.below(2) == 0 => self.plan(),
                None => self.turn_ends(name),
            }
        }

        fn act(&mut self, act: Act) {
            let repo = self.a.w.repo();
            match act {
                // Sometimes it ends its turn before that, as when the user interrupts it.
                Act::Own(_) if self.rng.below(12) == 0 => {}
                Act::Own(id) if !self.tasks[&id].of.is_empty() && self.rng.below(10) == 0 => {
                    self.tasks.get_mut(&id).unwrap().closed = true;
                    self.set(id, "completed");
                }
                Act::Own(id) => self.write(id),
                Act::Reopen(id) if self.tasks[&id].status == "completed" => {
                    if self.tasks[&id].of.is_empty() && self.rng.below(5) == 0 {
                        self.tasks.get_mut(&id).unwrap().owner = Some(MEMBERS[self.rng.below(2)]);
                    }
                    self.reasons += 1;
                    self.tasks.get_mut(&id).unwrap().closed = false;
                    self.set(id, "pending");
                }
                Act::Reopen(_) => {}
                Act::Tidy(id) => {
                    // It has the developer do that, who is not at work there.
                    let dir = self.tree(id);
                    if MEMBERS.iter().any(|m| self.working(m) && Path::new(&self.a.agent(m).cwd) == dir) {
                        self.todo.push_back(act);
                    } else if self.files.keys().any(|f| f.starts_with(&dir)) {
                        self.commit_all(&dir);
                        let head = sh(&dir, &["rev-parse", "HEAD"]);
                        for id in self.works() {
                            if self.tasks[&id].status == "completed" && self.tasks[&id].finished.is_none() && self.tree(id) == dir {
                                self.tasks.get_mut(&id).unwrap().finished = Some(head.clone());
                            }
                        }
                    }
                }
                Act::Merge(id) | Act::Land(id) => {
                    let task = self.tasks.get_mut(&id).unwrap();
                    let Some(commit) = task.finished.clone().filter(|_| task.status == "completed") else { return };
                    if matches!(act, Act::Land(_)) && task.squashed.as_ref() == Some(&commit) {
                        task.merged = Some(short(&commit).into());
                        return self.write(id);
                    }
                    if self.rng.below(3) == 0 {
                        task.squashed = Some(commit.clone());
                        sh(&repo, &["merge", "--squash", "-X", "theirs", &commit]);
                        let _ = run(git(&repo).args(["commit", "-m", "squash"]), READ);
                    } else {
                        sh(&repo, &["merge", "-X", "theirs", "-m", "merge", &commit]);
                    }
                }
            }
        }

        fn done(&self) -> bool {
            self.requests == 0 && self.todo.is_empty() && self.doing.is_empty() && self.tasks.values().all(|t| t.status == "completed")
        }

        fn run(&mut self) {
            for _ in 0..3000 {
                self.refresh();
                if self.done() {
                    break;
                }
                for name in MEMBERS {
                    (0..self.rng.below(3)).for_each(|_| self.member(name));
                }
                (0..self.rng.below(3)).for_each(|_| self.lead());
                match self.rng.below(150) {
                    0 => self.a.agent("T-lead").replay(None),
                    1 => {
                        // What was seen last is saved when the app is closed.
                        self.a.f.stop(None);
                        self.a.restart();
                        // The new lead reads on the list what nobody reports any more.
                        self.asks.clear();
                        for (id, ..) in std::mem::take(&mut self.doing).into_values().filter(|(_, step, _)| *step > 4) {
                            self.report(id);
                        }
                        self.read = 0;
                        self.tasks.keys().for_each(|id| self.write(*id));
                        self.reasons += self.tasks.len();
                    }
                    _ => {}
                }
            }
            assert!(self.done(), "not done: {:#?}\n{:?}\n{:?}", self.tasks, self.doing, self.a.told("T-lead"));
            for (id, task) in self.tasks.iter().filter(|(_, t)| t.of.len() == 1 && !t.closed) {
                let of = &self.tasks[&task.of[0]];
                assert!(of.finished.is_none() || of.verdict == of.finished.clone().map(|c| (c, true)), "#{id} did not end with the check of what was done last: {of:?}");
            }
            let kept = sh(&self.a.w.repo(), &["rev-list", "--branches"]);
            assert!(self.commits.iter().all(|c| kept.contains(c)), "a commit is on no branch");
            assert!(self.news <= self.reasons, "{} messages to the lead, with {} reasons to send one", self.news, self.reasons);
        }
    }

    /// More runs: `CREWDINATOR_RUNS=300 cargo test whole_teams`, and one again: `CREWDINATOR_RUN=17`.
    #[test]
    fn whole_teams_get_everything_done_and_lose_nothing() {
        let number = |name| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
        let runs = number("CREWDINATOR_RUN").map_or(0..number("CREWDINATOR_RUNS").unwrap_or(9), |n| n..n + 1);
        let (next, end) = (std::sync::atomic::AtomicU64::new(runs.start), runs.end);
        thread::scope(|scope| {
            for _ in 0..thread::available_parallelism().map_or(2, |n| n.get().min(9)) {
                scope.spawn(|| {
                    while let Some(seed) = Some(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).filter(|s| *s < end) {
                        let run = std::panic::catch_unwind(|| Office::new(seed).run());
                        assert!(run.is_ok(), "in run {seed}");
                    }
                });
            }
        });
    }
}
