//! What each team's agents used, across all their sessions: the only place that turns the cumulative counters Claude
//! reports into increases. Kept in `~/.crewdinator/usage/<team id>.json`, which holds ids, names and numbers only: never
//! what an agent said, nor a task's subject.
use crate::handoff::READY_TIMEOUT;
use crate::runner::{Agent, Report, Status, Usage};
use crate::sessions::Raise;
use crate::tasks::{Board, List, Task};
use crate::team::{Team, write_atomic};
use crate::{Running, history};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, io};

/// How often a run is saved while nothing but time passes, so a crash leaves it with about the right end.
const SAVE_EVERY: Duration = Duration::from_secs(60);

/// A task, told apart from an earlier one that had the same id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskKey {
    /// The list's generation when the task came on it.
    pub list: u32,
    pub id: String,
}

/// What one agent used on one task, in one role and with one model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spent {
    /// None = shared: the lead's, or not clearly one task's.
    pub task: Option<TaskKey>,
    pub agent: String,
    pub role: String,
    /// The session's own model; what its subagents used is in here too.
    pub model: String,
    pub usage: Usage,
    /// Which task it was for is still to be told: shared until the team's list can be read.
    #[serde(skip)]
    pending: bool,
}

/// Why a run may have used more than its numbers say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    /// The agent resumed a session the ledger did not know.
    Untracked,
    /// The agent's process ended during a turn.
    CutOff,
    /// Claude ended a turn without saying what it used.
    Unreported,
    /// The counters may have started over when the session was resumed: what no report had by then may be lost, or
    /// counted short. No later report tells.
    StartedOver,
}

/// Seconds an agent could not work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Wait {
    /// At rest, with nothing left to do but tasks that wait on others.
    pub blocked: f64,
    /// From its restart until teammates could message it again.
    pub restarting: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    UnderWay,
    Stopped,
    /// The app ended without stopping the team.
    Crashed,
}

/// A task that went on with the team's stronger model after QA failures.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Escalation {
    pub task: TaskKey,
    pub agent: String,
    /// Empty when it was not known.
    pub from: String,
    pub to: String,
    pub failures: u32,
    /// Unix seconds.
    pub at: i64,
    /// What the task had used on model `to` until then, with another agent that runs on it.
    #[serde(default)]
    pub before: Usage,
}

/// From Start team to Stop team, or to the app's exit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    /// Unix seconds.
    pub started: i64,
    /// The last time it was known to be under way: its end, once it has one.
    pub updated: i64,
    pub end: End,
    pub spent: Vec<Spent>,
    /// The tasks completed during the run and not reopened since.
    pub completed: BTreeSet<TaskKey>,
    /// By agent.
    pub waits: BTreeMap<String, Wait>,
    /// By session and agent.
    pub gaps: BTreeSet<(String, String, Gap)>,
    #[serde(default)]
    pub escalations: Vec<Escalation>,
    /// The tasks that were already complete when it started. None until the list is read whole.
    #[serde(skip)]
    before: Option<BTreeSet<TaskKey>>,
}

/// What is known of one session's counters.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Session {
    /// As last reported.
    last: Usage,
    /// Where each earlier process left them: the next one goes on from one of these, or from zero.
    earlier: Vec<Usage>,
    /// All the session used, also when the counters started over.
    total: Usage,
    /// The process `last` is from; 0 = one of an earlier run of the app.
    #[serde(skip)]
    launch: u32,
}

/// One team's records.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    sessions: BTreeMap<String, Session>,
    /// The generation of each task now on the team's list, by id.
    tasks: BTreeMap<String, u32>,
    /// Goes up when a task leaves the list, so its id starts over when it comes back.
    generation: u32,
    /// Oldest first; only the last one can be under way.
    pub runs: Vec<Run>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    saved: Option<Instant>,
    /// Why the records of before are not here, and why the ones here are not saved.
    #[serde(skip)]
    pub lost: Option<String>,
    #[serde(skip)]
    pub unsaved: Option<String>,
    /// The file still is the one that could not be read: saving would replace it.
    #[serde(skip)]
    in_the_way: bool,
}

/// How the counters of a report relate to those known before it.
#[derive(Debug, PartialEq)]
enum Base {
    /// They went on from the last ones and beyond this turn, so nothing is missing in between.
    Last,
    /// What was used since the last ones is not in them, or that is not certain.
    Earlier,
    /// They went on from known ones, or from lower ones and the turn's subagents make up the difference.
    Guess,
    Unknown,
}

/// A running agent, between two refreshes.
struct Seat {
    /// The id of its team, which can be renamed meanwhile.
    book: String,
    role: String,
    lead: bool,
    /// Not in the book yet.
    reports: Vec<Report>,
    /// Its process ended during a turn.
    cut_off: bool,
    /// Its team's list could not be read whole at the last refresh.
    stale: bool,
    /// The tasks it had in progress, or completed, since its last report.
    touched: BTreeSet<TaskKey>,
    /// Those it had completed at its last report. None until its team's list is read whole.
    done: Option<BTreeSet<TaskKey>>,
    /// How long ago it was restarted, in seconds; None once it is ready.
    restarting: Option<f64>,
}

pub struct Ledger {
    dir: PathBuf,
    /// By team id.
    books: HashMap<String, Book>,
    /// By (team, agent), as in `Running`.
    seats: HashMap<(String, String), Seat>,
    refreshed: Option<Instant>,
}

impl Usage {
    /// Whether these counters can have grown from `o`.
    fn covers(&self, o: &Usage) -> bool {
        self.input >= o.input
            && self.output >= o.output
            && self.cache_read >= o.cache_read
            && self.cache_write >= o.cache_write
            && self.cost_usd >= o.cost_usd - 1e-9
    }

    fn since(&self, o: &Usage) -> Usage {
        Usage {
            input: self.input - o.input,
            output: self.output - o.output,
            cache_read: self.cache_read - o.cache_read,
            cache_write: self.cache_write - o.cache_write,
            cost_usd: (self.cost_usd - o.cost_usd).max(0.0),
        }
    }

    fn plus(mut self, o: Usage) -> Usage {
        self += o;
        self
    }

    /// The share of what the model read that came from the cache; None when it read nothing.
    pub fn cache_share(&self) -> Option<f64> {
        let read = self.input + self.cache_read + self.cache_write;
        (read > 0).then(|| self.cache_read as f64 / read as f64)
    }
}

impl Run {
    fn new() -> Self {
        let now = history::now();
        Self {
            started: now,
            updated: now,
            end: End::UnderWay,
            spent: Vec::new(),
            completed: BTreeSet::new(),
            waits: BTreeMap::new(),
            gaps: BTreeSet::new(),
            escalations: Vec::new(),
            before: None,
        }
    }

    /// Whether nothing happened in it that is worth a record.
    fn is_empty(&self) -> bool {
        self.spent.is_empty() && self.completed.is_empty() && self.gaps.is_empty() && self.escalations.is_empty()
    }

    pub fn total(&self) -> Usage {
        self.spent.iter().fold(Usage::default(), |sum, s| sum.plus(s.usage))
    }

    /// What was used per `key`, the most expensive first. The parts always add up to `total`.
    pub fn by<K: Ord>(&self, key: impl Fn(&Spent) -> K) -> Vec<(K, Usage)> {
        let mut parts: BTreeMap<K, Usage> = BTreeMap::new();
        self.spent.iter().for_each(|s| *parts.entry(key(s)).or_default() += s.usage);
        let mut parts: Vec<_> = parts.into_iter().collect();
        parts.sort_by(|a, b| b.1.cost_usd.total_cmp(&a.1.cost_usd));
        parts
    }

    /// Everything the run cost, retries and shared work included, per task it completed; None when it completed none.
    pub fn cost_per_task(&self) -> Option<f64> {
        (!self.completed.is_empty()).then(|| self.total().cost_usd / self.completed.len() as f64)
    }

    /// What the escalated task has used on the stronger model since, whoever it was given to.
    pub fn since(&self, e: &Escalation) -> Usage {
        self.on(&e.task, &e.to).since(&e.before)
    }

    fn on(&self, task: &TaskKey, model: &str) -> Usage {
        // Claude reports the full id of the model.
        let spent = self.spent.iter().filter(|s| s.task.as_ref() == Some(task) && s.model.contains(model));
        spent.fold(Usage::default(), |sum, s| sum.plus(s.usage))
    }

    /// Follows which tasks were completed during the run; true if that changed.
    fn note(&mut self, tasks: &BTreeMap<String, u32>, list: &[Task]) -> bool {
        let (done, open): (Vec<&Task>, Vec<&Task>) = list.iter().partition(|t| t.done());
        let keys = |of: Vec<&Task>| of.into_iter().filter_map(|t| key_of(tasks, t)).collect::<BTreeSet<_>>();
        let (done, open) = (keys(done), keys(open));
        let before = self.before.get_or_insert_with(|| done.clone());
        // Reopened: completing it again is this run's work. One that left the list stays what it last was.
        before.retain(|k| !open.contains(k));
        let mut completed = self.completed.clone();
        completed.retain(|k| !open.contains(k));
        completed.extend(done.difference(before).cloned());
        let changed = completed != self.completed;
        self.completed = completed;
        changed
    }
}

fn key_of(tasks: &BTreeMap<String, u32>, task: &Task) -> Option<TaskKey> {
    tasks.get(&task.id).map(|list| TaskKey { list: *list, id: task.id.clone() })
}

impl Book {
    /// The run under way.
    pub fn current(&self) -> Option<&Run> {
        self.runs.last().filter(|r| r.end == End::UnderWay)
    }

    /// The run under way, started if there is none.
    fn run(&mut self) -> &mut Run {
        if self.current().is_none() {
            self.runs.push(Run::new());
            self.dirty = true;
        }
        self.runs.last_mut().expect("just pushed")
    }

    /// All that a session used, as far as known.
    pub fn session(&self, id: &str) -> Usage {
        self.sessions.get(id).map_or(Usage::default(), |s| s.total)
    }

    /// The task `key` stands for, while it is on the team's list.
    pub fn task<'a>(&self, key: &TaskKey, list: &'a List) -> Option<&'a Task> {
        list.tasks.iter().find(|t| key_of(&self.tasks, t).as_ref() == Some(key))
    }

    /// What agents used on the task alone, over all runs.
    pub fn cost_of(&self, task: &Task) -> f64 {
        let Some(key) = key_of(&self.tasks, task) else { return 0.0 };
        self.runs.iter().flat_map(|r| &r.spent).filter(|s| s.task.as_ref() == Some(&key)).map(|s| s.usage.cost_usd).sum()
    }

    /// Takes the ids now on the team's list, or some of them if not `all` are known. One that left it, by Clear or
    /// otherwise, is another task if it returns.
    fn relist<'a>(&mut self, ids: impl Iterator<Item = &'a str>, all: bool) {
        let ids: BTreeSet<&str> = ids.collect();
        let before = self.tasks.len();
        self.tasks.retain(|id, _| !all || ids.contains(id.as_str()));
        if self.tasks.len() < before {
            self.generation += 1;
            self.dirty = true;
        }
        for id in ids {
            if !self.tasks.contains_key(id) {
                self.tasks.insert(id.into(), self.generation);
                self.dirty = true;
            }
        }
    }

    /// Follows the team's list: the tasks on it, and those that the run under way completes. A task that can be read
    /// counts even if others cannot.
    fn follow(&mut self, list: &List) {
        let whole = list.stale.is_none();
        let tasks = if whole { &list.tasks } else { &list.partial };
        self.relist(tasks.iter().map(|t| t.id.as_str()), whole);
        if let Some(run) = self.runs.last_mut().filter(|r| r.end == End::UnderWay && (whole || r.before.is_some())) {
            self.dirty |= run.note(&self.tasks, tasks);
        }
    }

    /// Where the sessions that process `launch` reported on have their counters.
    fn left_by(&self, launch: u32) -> impl Iterator<Item = Usage> {
        self.sessions.values().filter(move |s| s.launch == launch).map(|s| s.last)
    }

    /// Adds a session that began in this app, before anything is reported of it: if its process is cut off, what the
    /// next one reports is known to be all this app's.
    fn begin(&mut self, id: &str, (launch, resumed): (u32, bool)) {
        if self.sessions.contains_key(id) {
            return;
        }
        // A process that goes on under another id, as after /clear, may keep its counters.
        let earlier: Vec<Usage> = self.left_by(launch).collect();
        if !resumed || !earlier.is_empty() {
            self.sessions.insert(id.into(), Session { earlier, ..Session::default() });
            self.dirty = true;
        }
    }

    /// What `total`, the counters of report `r`, adds to what is known; None for a report seen before or an older one.
    fn count(&mut self, r: &Report, total: Usage) -> Option<(Usage, Base)> {
        self.begin(&r.session, (r.launch, r.resumed));
        let (increase, base) = match self.sessions.get(&r.session) {
            Some(s) if s.launch == r.launch => {
                if total == s.last || !total.covers(&s.last) {
                    return None;
                }
                (total.since(&s.last), Base::Last)
            }
            Some(s) => {
                let bases = s.earlier.iter().copied().chain([s.last]).chain(self.left_by(r.launch));
                let from = bases.filter(|b| total.covers(&b.plus(r.turn))).max_by(|a, b| a.cost_usd.total_cmp(&b.cost_usd)).unwrap_or_default();
                // shortcut: after a kill, a first turn back with enough subagents looks like going on from `from`, and
                // comes out that much short; the `cost-state` line Claude writes in the transcript when a process
                // ends would tell, if the runs this flags are too many.
                let base = if r.subagents && from != Usage::default() {
                    Base::Guess
                } else if from == s.last && !r.subagents && total.tokens() > from.plus(r.turn).tokens() {
                    Base::Last
                } else {
                    Base::Earlier
                };
                (total.since(&from), base)
            }
            // Its earlier use came with it, unless the counters hold this turn and nothing else.
            None => (if total.tokens() == r.turn.tokens() { total } else { r.turn }, Base::Unknown),
        };
        let s = self.sessions.entry(r.session.clone()).or_default();
        if s.launch != r.launch && s.last != Usage::default() {
            s.earlier.push(s.last);
        }
        s.total = if base == Base::Unknown { total } else { s.total.plus(increase) };
        (s.last, s.launch) = (total, r.launch);
        self.dirty = true;
        Some((increase, base))
    }

    /// Books what a report adds, on no task until `place`.
    fn add(&mut self, r: &Report, agent: &str, role: &str) {
        let Some(total) = r.total else { return self.gap(&r.session, agent, Gap::Unreported) };
        let Some((increase, base)) = self.count(r, total) else { return };
        // What was missing is in these counters, or never will be.
        let gaps = &mut self.run().gaps;
        let before = gaps.len();
        gaps.retain(|(s, _, gap)| *s != r.session || !matches!(gap, Gap::CutOff | Gap::Unreported));
        let missing = gaps.len() < before;
        match base {
            Base::Unknown => self.gap(&r.session, agent, Gap::Untracked),
            Base::Guess => self.gap(&r.session, agent, Gap::StartedOver),
            Base::Earlier if missing => self.gap(&r.session, agent, Gap::StartedOver),
            Base::Earlier | Base::Last => {}
        }
        if increase != Usage::default() {
            self.spend(Spent { task: None, agent: agent.into(), role: role.into(), model: r.model.clone(), usage: increase, pending: true });
        }
    }

    fn spend(&mut self, new: Spent) {
        let spent = &mut self.run().spent;
        let same = |s: &&mut Spent| s.pending == new.pending && s.task == new.task && s.agent == new.agent && s.role == new.role && s.model == new.model;
        match spent.iter_mut().find(same) {
            Some(s) => s.usage += new.usage,
            None => spent.push(new),
        }
    }

    /// Puts what `agent` used since the last time on `task`; false if that is nothing.
    fn place(&mut self, agent: &str, task: Option<&TaskKey>) -> bool {
        let new: Vec<Spent> = self.run().spent.extract_if(.., |s| s.pending && s.agent == agent).collect();
        let any = !new.is_empty();
        new.into_iter().for_each(|s| self.spend(Spent { task: task.cloned(), pending: false, ..s }));
        self.dirty |= any;
        any
    }

    fn gap(&mut self, session: &str, agent: &str, gap: Gap) {
        let new = self.run().gaps.insert((session.into(), agent.into(), gap));
        self.dirty |= new;
    }
}

impl Seat {
    fn new(team: &Team, name: &str, restarting: Option<f64>) -> Self {
        let member = team.members.iter().find(|m| m.name == name);
        Self {
            book: team.id.clone(),
            role: member.map_or("Team lead", |m| m.role_label()).into(),
            lead: member.is_none(),
            reports: Vec::new(),
            cut_off: false,
            stale: false,
            touched: BTreeSet::new(),
            done: None,
            restarting,
        }
    }

    /// Notes which tasks the agent works on or has completed, and returns the completed ones.
    fn note(&mut self, name: &str, tasks: &BTreeMap<String, u32>, list: &List) -> BTreeSet<TaskKey> {
        let own = |status: fn(&Task) -> bool| list.tasks.iter().filter(move |t| t.owner.as_deref() == Some(name) && status(t)).filter_map(|t| key_of(tasks, t));
        let done: BTreeSet<TaskKey> = own(Task::done).collect();
        self.touched.extend(own(Task::in_progress));
        self.touched.extend(done.difference(self.done.get_or_insert_with(|| done.clone())).cloned());
        done
    }

    /// Puts its reports in the book, and its session before it has any.
    fn settle(&mut self, name: &str, agent: &Agent, book: &mut Book) {
        self.reports.drain(..).for_each(|r| book.add(&r, name, &self.role));
        let session = agent.session_id();
        if let Some(id) = &session {
            book.begin(id, agent.launch());
        }
        if self.cut_off {
            book.gap(&session.unwrap_or_default(), name, Gap::CutOff);
        }
    }

    /// Puts what it used since the last time on the task it was for, if that is clear; false if it used nothing.
    fn place(&mut self, name: &str, book: &mut Book) -> bool {
        // A task that cannot be read may be its own too.
        let clear = !self.lead && !self.stale && self.touched.len() == 1;
        let placed = book.place(name, self.touched.first().filter(|_| clear));
        if placed {
            self.touched.clear();
        }
        placed
    }
}

/// Whether all that is left to do for `agent` are tasks that wait on others.
fn blocked(agent: &str, list: &List) -> bool {
    let waits = |t: &Task| t.status == "pending" && t.waits(&list.tasks);
    let mut open = list.tasks.iter().filter(|t| !t.done() && t.owner.as_deref() == Some(agent)).peekable();
    open.peek().is_some() && open.all(waits)
}

impl Ledger {
    /// `dir` is `~/.crewdinator/usage`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, books: HashMap::new(), seats: HashMap::new(), refreshed: None }
    }

    /// The team's records; None until the first refresh that shows or runs it.
    pub fn book(&self, team: &Team) -> Option<&Book> {
        self.books.get(&team.id)
    }

    /// Takes what the agents reported. Before the task lists are read, so what an agent did in a turn is on them.
    pub fn collect(&mut self, teams: &[Team], running: &Running) {
        for (key, agent) in running {
            let seat = match self.seats.entry(key.clone()) {
                hash_map::Entry::Occupied(seat) => seat.into_mut(),
                hash_map::Entry::Vacant(free) => match teams.iter().find(|t| t.name == key.0) {
                    Some(team) => free.insert(Seat::new(team, &key.1, None)),
                    None => continue,
                },
            };
            // Before the reports: nothing comes after its end.
            let exited = agent.status() == Status::Exited;
            let (reports, unreported) = agent.take_reports();
            seat.reports.extend(reports);
            seat.cut_off = exited && unreported;
        }
    }

    /// Books what was collected, by the task lists just read. While a team's list is stale it is on no task, since that
    /// may be one that cannot be read.
    pub fn refresh(&mut self, teams: &[Team], shown: usize, board: &Board, running: &Running, now: Instant, ready: impl Fn(&Agent) -> bool) {
        let passed = self.refreshed.replace(now).map_or(0.0, |last| now.duration_since(last).as_secs_f64());
        self.seats.retain(|key, _| running.contains_key(key));
        let runs: BTreeSet<&str> = self.seats.values().map(|s| s.book.as_str()).collect();
        for id in runs.iter().copied().chain(teams.get(shown).map(|t| t.id.as_str())) {
            self.books.entry(id.into()).or_insert_with(|| load(&self.dir, id));
        }
        for id in runs {
            self.books.get_mut(id).expect("just loaded").run();
        }
        for team in teams {
            let (Some(book), Some(list)) = (self.books.get_mut(&team.id), board.list(team)) else { continue };
            // Renamed while it runs: its agents still work from the list of the old name.
            let renamed = self.seats.iter().any(|(key, s)| s.book == team.id && key.0 != team.name);
            // A team that never ran needs no file.
            if !renamed && !book.runs.is_empty() {
                book.follow(list);
            }
        }
        for (key, seat) in &mut self.seats {
            let (name, agent) = (&key.1, &running[key]);
            let book = self.books.get_mut(&seat.book).expect("just loaded");
            let mut wait = Wait::default();
            if let Some(waited) = seat.restarting {
                wait.restarting = passed;
                // A turn done shows it is back, even if it never registers.
                let away = agent.status() != Status::Exited && seat.reports.is_empty() && !ready(agent);
                seat.restarting = Some(waited + passed).filter(|w| away && *w < READY_TIMEOUT.as_secs_f64());
            }
            seat.settle(name, agent, book);
            // None for a team renamed while it runs, as above.
            let list = teams.iter().find(|t| t.id == seat.book && t.name == key.0).and_then(|t| board.list(t));
            seat.stale = list.is_some_and(|l| l.stale.is_some());
            if !seat.stale {
                let done = list.map(|l| seat.note(name, &book.tasks, l));
                if seat.place(name, book) {
                    seat.done = done;
                }
                if wait.restarting == 0.0 && list.is_some_and(|l| blocked(name, l)) && agent.at_rest() {
                    wait.blocked = passed;
                }
            }
            if wait != Wait::default() {
                let sum = book.run().waits.entry(name.clone()).or_default();
                sum.blocked += wait.blocked;
                sum.restarting += wait.restarting;
            }
        }
        self.close_runs();
    }

    /// Books the last of an agent that is about to be dropped.
    pub fn leave(&mut self, key: &(String, String), agent: &Agent) {
        let Some(mut seat) = self.seats.remove(key) else { return };
        // A seat gets its book at the refresh that first sees it.
        let Some(book) = self.books.get_mut(&seat.book) else { return };
        let (reports, unreported) = agent.take_reports();
        seat.reports.extend(reports);
        seat.cut_off = unreported;
        seat.settle(&key.1, agent, book);
        seat.place(&key.1, book);
    }

    /// Puts a move to the stronger model in the run under way.
    pub fn escalated(&mut self, r: Raise) {
        let Some(book) = self.books.get_mut(&r.team) else { return };
        let Some(&list) = book.tasks.get(&r.task) else { return };
        let task = TaskKey { list, id: r.task };
        let run = book.run();
        let before = run.on(&task, &r.to);
        run.escalations.push(Escalation { task, agent: r.agent, from: r.from, to: r.to, failures: r.failures, at: history::now(), before });
        book.dirty = true;
    }

    /// Counts the time until the agent just restarted is ready as waiting.
    pub fn restarted(&mut self, team: &Team, name: &str) {
        self.seats.insert((team.name.clone(), name.into()), Seat::new(team, name, Some(0.0)));
    }

    /// Stops the agents of the team called `team`, or all of them, and ends the run. The only way a team is stopped.
    /// The tasks they completed are those of the last refresh.
    pub fn stop(&mut self, team: Option<&str>, running: &mut Running) {
        for (key, agent) in running.extract_if(|(t, _), _| team.is_none_or(|name| t == name)) {
            self.leave(&key, &agent);
        }
        self.close_runs();
    }

    /// The team's list was cleared, except for the tasks in `left`.
    pub fn cleared(&mut self, team: &Team, left: &[String]) {
        if let Some(book) = self.books.get_mut(&team.id) {
            book.relist(left.iter().map(String::as_str), true);
        }
    }

    /// Ends the runs that have no agent left, and saves what changed.
    fn close_runs(&mut self) {
        for (id, book) in &mut self.books {
            let mut under_way = false;
            if let Some(run) = book.runs.last_mut().filter(|r| r.end == End::UnderWay) {
                run.updated = history::now();
                under_way = self.seats.values().any(|s| s.book == *id);
                if !under_way {
                    run.end = End::Stopped;
                    book.runs.pop_if(|r| r.is_empty());
                    book.dirty = true;
                }
            }
            if book.dirty || (under_way && book.saved.is_none_or(|t| t.elapsed() >= SAVE_EVERY)) {
                book.unsaved = save(&self.dir, id, book).err().map(|e| e.to_string());
                book.dirty = book.unsaved.is_some();
                book.saved = Some(Instant::now());
            }
        }
    }
}

fn save(dir: &std::path::Path, id: &str, book: &mut Book) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{id}.json"));
    if book.in_the_way {
        let aside = dir.join(format!("{id}.{}.unreadable", history::now()));
        match fs::rename(&path, &aside) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => book.in_the_way = false,
        }
        book.lost = book.lost.take().map(|l| l.replacen(&path.display().to_string(), &aside.display().to_string(), 1));
    }
    write_atomic(&path, &serde_json::to_string(book)?)
}

/// The records of team `id`. A run still under way in them was cut short with the app.
fn load(dir: &std::path::Path, id: &str) -> Book {
    let path = dir.join(format!("{id}.json"));
    let read = match fs::read_to_string(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Book::default(),
        read => read.and_then(|text| Ok(serde_json::from_str::<Book>(&text)?)),
    };
    let mut book = read.unwrap_or_else(|e| Book { lost: Some(format!("{} ({e})", path.display())), in_the_way: true, dirty: true, ..Book::default() });
    for run in book.runs.iter_mut().filter(|r| r.end == End::UnderWay) {
        run.end = End::Crashed;
        book.dirty = true;
    }
    book
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::tasks::tests::Lists;
    use crate::team::{Member, Role};
    use serde_json::{Value, json};

    /// A folder for usage records, removed at the end of the test.
    pub struct Records(pub PathBuf);

    impl Records {
        pub fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("crewdinator-usage-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }

        pub fn ledger(&self) -> Ledger {
            Ledger::new(self.0.clone())
        }

        /// The team's records as the next start of the app reads them.
        pub fn read(&self, team: &Team) -> Book {
            load(&self.0, &team.id)
        }
    }

    impl Drop for Records {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Counters that cost `cost`: twice the cost, twice the tokens.
    fn used(cost: f64) -> Usage {
        let k = (cost * 1e5).round() as u64;
        Usage { input: k, output: 2 * k, cache_read: 30 * k, cache_write: 4 * k, cost_usd: cost }
    }

    /// A result of `session` in process `launch` with the counters at `total`, after a turn that cost `turn`.
    fn report(session: &str, launch: u32, total: f64, turn: f64) -> Report {
        let turn = Usage { cost_usd: 0.0, ..used(turn) };
        Report { session: session.into(), launch, resumed: false, model: "opus".into(), total: Some(used(total)), turn, subagents: false }
    }

    /// The JSON line of a `result` event.
    pub fn result(session: &str, total: f64, turn: f64) -> String {
        let (t, u) = (used(total), used(turn));
        json!({ "type": "result", "subtype": "success", "session_id": session, "total_cost_usd": total,
            "modelUsage": { "claude-opus-5-6": { "inputTokens": t.input, "outputTokens": t.output, "cacheReadInputTokens": t.cache_read, "cacheCreationInputTokens": t.cache_write } },
            "usage": { "input_tokens": u.input, "output_tokens": u.output, "cache_read_input_tokens": u.cache_read, "cache_creation_input_tokens": u.cache_write } })
        .to_string()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn costs(book: &mut Book, reports: &[Report]) -> f64 {
        reports.iter().for_each(|r| book.add(r, "Dev", "Developer"));
        book.runs.iter().map(|r| r.total().cost_usd).sum()
    }

    #[test]
    fn a_session_that_comes_back_adds_only_what_is_new() {
        let records = Records::new("prd");
        let mut book = Book::default();
        assert!(near(costs(&mut book, &[report("a", 1, 0.5, 0.5), report("a", 1, 0.5, 0.5), report("b", 2, 0.2, 0.2)]), 0.7));
        // The app restarts in between: the run is history, the counters are still known.
        save(&records.0, "t", &mut book).unwrap();
        let mut book = load(&records.0, "t");
        assert!(near(costs(&mut book, &[Report { resumed: true, ..report("a", 3, 0.65, 0.15) }]), 0.85));
        save(&records.0, "t", &mut book).unwrap();
        let mut book = load(&records.0, "t");
        assert!(near(costs(&mut book, &[]), 0.85));
        assert!(near(book.session("a").cost_usd, 0.65) && near(book.session("b").cost_usd, 0.2));
        assert!(book.runs.iter().all(|r| r.gaps.is_empty()));
        // In one run, without a restart of the app.
        let reports = [report("a", 1, 0.5, 0.5), report("a", 1, 0.5, 0.5), report("b", 2, 0.2, 0.2), report("a", 3, 0.65, 0.15)];
        assert!(near(costs(&mut Book::default(), &reports), 0.85));
    }

    #[test]
    fn duplicate_and_older_reports_add_nothing() {
        let mut book = Book::default();
        assert!(near(costs(&mut book, &[report("a", 1, 0.2, 0.2), report("a", 1, 0.5, 0.3)]), 0.5));
        assert!(near(costs(&mut book, &[report("a", 1, 0.2, 0.2), report("a", 1, 0.5, 0.3)]), 0.5));
        // An older one does not lower what the next is compared to either.
        assert!(near(costs(&mut book, &[report("a", 1, 0.6, 0.1)]), 0.6));
    }

    #[test]
    fn counters_that_started_over_are_counted_whole() {
        let mut book = Book::default();
        // Killed, so the next process starts from zero.
        assert!(near(costs(&mut book, &[report("a", 1, 0.33, 0.33), report("a", 2, 0.01, 0.01), report("a", 2, 0.05, 0.04)]), 0.38));
        assert!(near(book.session("a").cost_usd, 0.38));
        // Process 2 ended by itself and 3 was killed: 4 goes on from where 2 was.
        assert!(near(costs(&mut book, &[report("a", 3, 0.25, 0.2), report("a", 4, 0.06, 0.01)]), 0.59));
        assert!(near(book.session("a").cost_usd, 0.59));
        // /clear goes on under another id, with the counters of the process.
        assert!(near(costs(&mut book, &[report("b", 4, 0.16, 0.1)]), 0.69));
        assert!(near(book.session("b").cost_usd, 0.1));
        // Or from zero.
        assert!(near(costs(&mut book, &[report("c", 4, 0.02, 0.02)]), 0.71));
    }

    #[test]
    fn what_may_be_missing_after_the_counters_started_over_stays_flagged() {
        let with_subagents = |launch, total, turn| Report { resumed: true, subagents: true, ..report("a", launch, total, turn) };
        let flagged = |gap| BTreeSet::from([("a".to_string(), "Dev".to_string(), gap)]);
        // $0.10 and subagents that cost another $0.10 after $0.50, or $0.60 after a kill: nothing tells which.
        let mut book = Book::default();
        assert!(near(costs(&mut book, &[report("a", 1, 0.5, 0.5), with_subagents(2, 0.7, 0.1)]), 0.7));
        assert_eq!(book.runs[0].gaps, flagged(Gap::StartedOver));
        assert!(near(costs(&mut book, &[report("a", 2, 0.8, 0.1), report("a", 3, 0.9, 0.1)]), 0.9));
        assert_eq!(book.runs[0].gaps, flagged(Gap::StartedOver), "no later report tells");
        // Too low to go on from $0.50, so it is known to be from zero.
        let mut book = Book::default();
        assert!(near(costs(&mut book, &[report("a", 1, 0.5, 0.5), with_subagents(2, 0.3, 0.1)]), 0.8));
        assert!(book.runs[0].gaps.is_empty());
        // Cut off in a turn and killed: what that turn used is in no counter, however many follow.
        for (last, back) in [(0.5, 0.1), (0.0, 0.1), (0.05, 0.15)] {
            let mut book = Book::default();
            costs(&mut book, &[report("a", 1, last, last)]);
            book.gap("a", "Dev", Gap::CutOff);
            assert!(near(costs(&mut book, &[report("a", 2, back, 0.1), report("a", 2, 0.3, 0.3 - back)]), if last < 0.1 { 0.3 } else { 0.8 }));
            assert_eq!(book.runs[0].gaps, flagged(Gap::StartedOver), "after {last}");
        }
    }

    #[test]
    fn a_resumed_session_nobody_tracked_is_a_baseline() {
        let resumed = |total, turn| Report { resumed: true, ..report("old", 1, total, turn) };
        let mut book = Book::default();
        // The $2 of before are not this run's; the turn's tokens are, its cost is not known.
        assert_eq!(costs(&mut book, &[resumed(2.1, 0.1)]), 0.0);
        assert_eq!(book.runs[0].total().tokens(), used(0.1).tokens());
        assert_eq!(book.runs[0].gaps, BTreeSet::from([("old".into(), "Dev".into(), Gap::Untracked)]));
        assert!(near(book.session("old").cost_usd, 2.1));
        assert!(near(costs(&mut book, &[resumed(2.4, 0.3)]), 0.3));
        assert_eq!(book.runs[0].gaps.len(), 1, "still missing");
        // Counters that hold the first turn only are all new.
        let mut book = Book::default();
        assert!(near(costs(&mut book, &[resumed(0.1, 0.1)]), 0.1));
        assert_eq!(book.runs[0].gaps.len(), 1);
    }

    #[test]
    fn a_turn_without_usage_is_flagged_until_the_next_report() {
        let mut book = Book::default();
        costs(&mut book, &[report("a", 1, 0.2, 0.2), Report { total: None, ..report("a", 1, 0.0, 0.0) }]);
        assert_eq!(book.runs[0].gaps, BTreeSet::from([("a".into(), "Dev".into(), Gap::Unreported)]));
        assert!(near(costs(&mut book, &[report("a", 1, 0.5, 0.1)]), 0.5));
        assert!(book.runs[0].gaps.is_empty());
    }

    /// Random numbers that are the same at every run of the test.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn usage(&mut self, size: u64) -> Usage {
            let mut n = |max: u64| max / 2 + self.below(max);
            let mut u = Usage { input: n(size), output: n(size * 2), cache_read: n(size * 40), cache_write: n(size * 5), cost_usd: 0.0 };
            u.cost_usd = (5 * u.input + 25 * u.output) as f64 / 1e6 + (0.5 * u.cache_read as f64 + 6.25 * u.cache_write as f64) / 1e6;
            u
        }
    }

    #[test]
    fn a_replay_of_many_sessions_adds_up_to_what_was_reported() {
        #[derive(Default, Clone)]
        struct Sim {
            /// All it really used, the counters of its process, and what the last process to end by itself saved.
            real: Usage,
            live: Usage,
            saved: Usage,
            reports: Vec<Report>,
        }
        let records = Records::new("replay");
        let mut short_ones = 0;
        // Subagents that use less than any turn, then twice as much: after a kill those can pass for the counters lost.
        for (seed, size) in (1..=4).flat_map(|seed| [(seed, 20), (seed, 4000)]) {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 + seed);
            let (mut book, mut launch) = (Book::default(), 5);
            let mut sessions = vec![Sim::default(); 5];
            // The session and the process of each agent.
            let mut agents: Vec<(usize, u32)> = (0..5).map(|i| (i, i as u32 + 1)).collect();
            let (mut kills, mut resumes, mut repeats) = (0, 0, 0);
            for _ in 0..6000 {
                let who = rng.below(5) as usize;
                let restarted = match rng.below(200) {
                    0..15 => vec![who],
                    // The app restarts, and every agent with it.
                    15 => (0..5).collect(),
                    _ => Vec::new(),
                };
                if restarted.len() == 5 {
                    save(&records.0, "t", &mut book).unwrap();
                    book = load(&records.0, "t");
                }
                for who in restarted {
                    let old = agents[who].0;
                    if rng.below(3) == 0 {
                        kills += 1;
                    } else {
                        sessions[old].saved = sessions[old].live;
                    }
                    launch += 1;
                    let past = rng.below(sessions.len() as u64) as usize;
                    let free = past == old || agents.iter().all(|(s, _)| *s != past);
                    // A session is only resumed once it reported: before that it is no session of ours.
                    let next = if free && sessions[past].reports.last().is_some() && rng.below(2) == 0 {
                        resumes += 1;
                        sessions[past].live = sessions[past].saved;
                        past
                    } else {
                        sessions.push(Sim::default());
                        sessions.len() - 1
                    };
                    agents[who] = (next, launch);
                }
                let (id, launch) = agents[who];
                let s = &mut sessions[id];
                let turn = rng.usage(2000);
                let subagents = if rng.below(3) == 0 { rng.usage(size) } else { Usage::default() };
                for u in [turn, subagents] {
                    s.real += u;
                    s.live += u;
                }
                let resumed = s.reports.iter().any(|r| r.launch != launch);
                s.reports.push(Report { session: id.to_string(), launch, resumed, model: "opus".into(), total: Some(s.live), turn: Usage { cost_usd: 0.0, ..turn }, subagents: subagents.tokens() > 0 });
                let mut seen = vec![s.reports.last().unwrap().clone()];
                if rng.below(4) == 0 {
                    // Again, after one the process sent before.
                    let older = s.reports.iter().filter(|r| r.launch == launch).nth(rng.below(3) as usize);
                    seen.extend(older.cloned());
                    seen.extend(s.reports.last().cloned());
                    repeats += 1;
                }
                let task = TaskKey { list: 0, id: rng.below(9).to_string() };
                seen.iter().for_each(|r| book.add(r, &format!("Dev {who}"), "Developer"));
                book.place(&format!("Dev {who}"), Some(&task).filter(|_| who > 0));
            }
            assert!(kills > 50 && resumes > 50 && repeats > 500 && sessions.len() > 200, "{kills} {resumes} {repeats} {}", sessions.len());
            let flagged: BTreeSet<&str> = book.runs.iter().flat_map(|r| &r.gaps).map(|(s, ..)| s.as_str()).collect();
            let mut short = 0;
            for (id, s) in sessions.iter().enumerate() {
                let id = id.to_string();
                let counted = book.session(&id);
                let right = (counted.cost_usd - s.real.cost_usd).abs() < 0.01 && counted.tokens() == s.real.tokens();
                let known_short = size == 4000 && flagged.contains(id.as_str()) && counted.cost_usd < s.real.cost_usd;
                assert!(right || known_short, "seed {seed}, session {id}: {counted:?} for {:?}", s.real);
                short += usize::from(!right);
            }
            println!("seed {seed}, subagents {size}: {} sessions, {} flagged, {short} short", sessions.len(), flagged.len());
            short_ones += short;
            // The parts add up to what was counted, and that to all that was used if nothing is short.
            let real = (0..sessions.len()).fold(Usage::default(), |sum, id| sum.plus(book.session(&id.to_string())));
            let sum = |totals: Vec<Usage>| totals.into_iter().fold(Usage::default(), Usage::plus);
            let all = sum(book.runs.iter().map(Run::total).collect());
            let by_task = sum(book.runs.iter().flat_map(|r| r.by(|s| s.task.clone())).map(|(_, u)| u).collect());
            let by_agent = sum(book.runs.iter().flat_map(|r| r.by(|s| s.agent.clone())).map(|(_, u)| u).collect());
            for counted in [all, by_task, by_agent] {
                assert!((counted.cost_usd - real.cost_usd).abs() < 0.01 && counted.tokens() == real.tokens(), "seed {seed}: {counted:?} for {real:?}");
            }
        }
        assert!(short_ones > 0, "no session was mistaken for one that went on");
    }

    /// Team "T" of a lead, Dev and QA running on temporary files.
    struct World {
        lists: Lists,
        records: Records,
        teams: Vec<Team>,
        board: Board,
        ledger: Ledger,
        running: Running,
        now: Instant,
        ready: bool,
    }

    impl World {
        fn new(test: &str) -> Self {
            let (lists, records) = (Lists::new(&format!("usage-{test}")), Records::new(test));
            let mut team = Team::new("T");
            team.members.extend([Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa)]);
            let (board, ledger) = (lists.board(), records.ledger());
            let mut w = World { lists, records, teams: vec![team], board, ledger, running: Running::new(), now: Instant::now(), ready: true };
            ["T-lead", "Dev", "QA"].iter().for_each(|name| w.start(name));
            w.refresh();
            w
        }

        fn key(name: &str) -> (String, String) {
            ("T".into(), name.into())
        }

        fn start(&mut self, name: &str) {
            self.running.insert(Self::key(name), Agent::fake(40, name));
        }

        /// What `restart_seat` does with the ledger.
        fn restart(&mut self, name: &str) {
            let old = self.running.remove(&Self::key(name)).unwrap();
            self.ledger.leave(&Self::key(name), &old);
            self.ledger.restarted(&self.teams[0], name);
            self.start(name);
        }

        fn put(&self, id: u32, status: &str, owner: &str) {
            self.lists.put(&self.teams[0], id, "a subject", status, Some(owner));
        }

        fn says(&self, name: &str, line: &str) {
            self.running[&Self::key(name)].replay(Some(line));
        }

        fn refresh(&mut self) {
            self.now += Duration::from_secs(1);
            self.ledger.collect(&self.teams, &self.running);
            self.board.refresh(&self.teams, 0, &crate::sessions::seats(&self.running), &HashMap::new());
            let ready = self.ready;
            self.ledger.refresh(&self.teams, 0, &self.board, &self.running, self.now, |_| ready);
        }

        fn run(&self) -> &Run {
            self.ledger.book(&self.teams[0]).unwrap().runs.last().unwrap()
        }

        /// The cost of each task, by (generation, id), in cents.
        fn by_task(&self) -> Vec<(Option<(u32, &str)>, u32)> {
            let mut parts: Vec<_> = self.run().spent.iter().map(|s| (s.task.as_ref().map(|t| (t.list, t.id.as_str())), (s.usage.cost_usd * 100.0).round() as u32)).collect();
            parts.sort();
            parts
        }
    }

    #[test]
    fn a_turn_goes_to_the_only_task_it_was_on() {
        let mut w = World::new("task");
        // Taken, done and reported between two refreshes: it was never seen in progress.
        w.put(1, "completed", "Dev");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.refresh();
        assert_eq!(w.by_task(), [(Some((0, "1")), 10)]);
        // In progress over two turns, and completed in the second.
        w.put(2, "in_progress", "Dev-ab12");
        w.refresh();
        w.says("Dev", &result("d1", 0.3, 0.2));
        w.refresh();
        w.refresh();
        w.put(2, "completed", "Dev");
        w.refresh();
        w.says("Dev", &result("d1", 0.6, 0.3));
        w.refresh();
        assert_eq!(w.by_task(), [(Some((0, "1")), 10), (Some((0, "2")), 50)]);
        // On nothing: what it completed before does not count again.
        w.says("Dev", &result("d1", 0.64, 0.04));
        w.refresh();
        assert_eq!(w.by_task()[0], (None, 4));
        let spent = &w.run().spent[0];
        assert_eq!((spent.agent.as_str(), spent.role.as_str()), ("Dev", "Developer"));
    }

    #[test]
    fn work_on_several_tasks_and_the_leads_is_shared() {
        let mut w = World::new("shared");
        w.put(1, "in_progress", "Dev");
        w.put(2, "in_progress", "Dev");
        w.put(3, "in_progress", "T-lead");
        w.put(4, "in_progress", "QA");
        w.refresh();
        // Done with one of them by the time it reports: the turn was still on both.
        w.put(1, "completed", "Dev");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.says("T-lead", &result("l1", 0.2, 0.2));
        w.says("QA", &result("q1", 0.4, 0.4));
        w.refresh();
        assert_eq!(w.by_task(), [(None, 10), (None, 20), (Some((0, "4")), 40)]);
        assert!(near(w.run().total().cost_usd, 0.7));
        let roles: Vec<(String, u32)> = w.run().by(|s| s.role.clone()).into_iter().map(|(r, u)| (r, (u.cost_usd * 100.0).round() as u32)).collect();
        assert_eq!(roles, [("QA".into(), 40), ("Team lead".into(), 20), ("Developer".into(), 10)]);
        // Only task 2 is left.
        w.says("Dev", &result("d1", 0.15, 0.05));
        w.refresh();
        assert!(w.by_task().contains(&(Some((0, "2")), 5)));
    }

    #[test]
    fn a_task_id_reused_after_a_clear_is_another_task() {
        let mut w = World::new("clear");
        w.put(1, "completed", "Dev");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.refresh();
        let left = w.board.clear(&w.teams[0]).unwrap();
        w.ledger.cleared(&w.teams[0], &left);
        // Claude gives the id again before the next refresh, and Dev completes it.
        w.put(1, "completed", "Dev");
        w.says("Dev", &result("d1", 0.3, 0.2));
        w.refresh();
        assert_eq!(w.by_task(), [(Some((0, "1")), 10), (Some((1, "1")), 20)]);
        assert_eq!(w.run().completed.len(), 2);
        assert!(near(w.run().cost_per_task().unwrap(), 0.15));
        // Deleted by someone else, while the app is closed.
        w.ledger.stop(None, &mut w.running);
        w.lists.write(&w.teams[0], 2, "{\"id\":\"2\",\"subject\":\"s\",\"status\":\"pending\"}");
        fs::remove_file(w.lists.dir(&w.teams[0]).join("1.json")).unwrap();
        w.ledger = w.records.ledger();
        w.start("Dev");
        w.refresh();
        w.put(1, "in_progress", "Dev");
        w.refresh();
        w.says("Dev", &result("d2", 0.5, 0.5));
        w.refresh();
        assert_eq!(w.by_task(), [(Some((2, "1")), 50)]);
    }

    #[test]
    fn a_stale_list_puts_off_the_choice_of_task_but_not_the_count() {
        let mut w = World::new("stale");
        w.put(1, "in_progress", "Dev");
        w.refresh();
        w.lists.write(&w.teams[0], 2, "{\"id\":");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.refresh();
        w.says("Dev", &result("d1", 0.3, 0.2));
        w.refresh();
        // Shared until the task is known; what is shown and what is saved have it at once.
        assert_eq!(w.by_task(), [(None, 30)]);
        assert!(near(w.ledger.book(&w.teams[0]).unwrap().session("d1").cost_usd, 0.3));
        assert!(near(w.records.read(&w.teams[0]).runs[0].total().cost_usd, 0.3));
        w.put(2, "in_progress", "QA");
        w.refresh();
        assert_eq!(w.by_task(), [(Some((0, "1")), 30)]);
        assert_eq!(w.records.read(&w.teams[0]).runs[0].spent[0].task, Some(TaskKey { list: 0, id: "1".into() }));
        // The one that could not be read is Dev's too.
        w.lists.write(&w.teams[0], 2, "{\"id\":");
        w.says("Dev", &result("d1", 0.4, 0.1));
        w.refresh();
        w.put(2, "in_progress", "Dev");
        w.refresh();
        assert_eq!(w.by_task(), [(None, 10), (Some((0, "1")), 30)]);
        // Restarted, then stopped, while it cannot be read: never told, also when it is the only one left.
        w.lists.write(&w.teams[0], 2, "{\"id\":");
        w.says("Dev", &result("d1", 0.6, 0.2));
        w.refresh();
        w.restart("Dev");
        w.put(2, "completed", "QA");
        w.refresh();
        w.says("Dev", &result("d2", 0.05, 0.05));
        w.refresh();
        assert_eq!(w.by_task(), [(None, 30), (Some((0, "1")), 35)]);
        w.lists.write(&w.teams[0], 2, "{\"id\":");
        w.refresh();
        w.says("Dev", &result("d2", 0.1, 0.05));
        w.ledger.stop(Some("T"), &mut w.running);
        assert_eq!(w.by_task(), [(None, 35), (Some((0, "1")), 35)]);
        assert!(near(w.records.read(&w.teams[0]).runs[0].total().cost_usd, 0.7));

        // Restarted while one that can be its own by now is not readable.
        let mut w = World::new("stale-restart");
        w.put(1, "in_progress", "Dev");
        w.refresh();
        w.lists.write(&w.teams[0], 2, "{\"id\":");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.refresh();
        w.restart("Dev");
        assert_eq!(w.by_task(), [(None, 10)]);
    }

    #[test]
    fn a_task_completed_while_another_cannot_be_read_counts() {
        let mut w = World::new("partial");
        w.put(1, "completed", "Dev");
        w.put(2, "in_progress", "Dev");
        w.lists.write(&w.teams[0], 9, "{\"id\":");
        w.refresh();
        w.put(2, "completed", "Dev");
        // Created meanwhile.
        w.put(3, "completed", "Dev");
        w.refresh();
        assert_eq!(w.run().completed.len(), 3);
        w.put(3, "in_progress", "Dev");
        w.refresh();
        assert_eq!(w.run().completed.len(), 2);
        // Those that could not be read were not taken for gone.
        w.put(9, "completed", "Dev");
        w.refresh();
        assert_eq!(w.ledger.book(&w.teams[0]).unwrap().generation, 0);
    }

    #[test]
    fn a_run_goes_from_start_to_stop_with_every_session_in_it() {
        let mut w = World::new("run");
        w.put(1, "in_progress", "Dev");
        w.refresh();
        w.says("Dev", &result("d1", 0.5, 0.5));
        // Reported since the last refresh, then restarted: drained before the agent is dropped.
        w.restart("Dev");
        assert_eq!(w.by_task(), [(Some((0, "1")), 50)]);
        w.says("Dev", &result("d2", 0.2, 0.2));
        w.refresh();
        w.says("QA", &result("q1", 0.1, 0.1));
        w.ledger.stop(Some("Other"), &mut w.running);
        assert_eq!((w.running.len(), w.run().end), (3, End::UnderWay));
        w.ledger.stop(Some("T"), &mut w.running);
        assert!(w.running.is_empty());
        let book = w.records.read(&w.teams[0]);
        assert!(book.runs.len() == 1 && book.runs[0].end == End::Stopped && near(book.runs[0].total().cost_usd, 0.8));
        // The next start is another run, and the same records.
        w.start("Dev");
        w.refresh();
        w.says("Dev", &result("d3", 0.3, 0.3));
        w.refresh();
        let runs = &w.ledger.book(&w.teams[0]).unwrap().runs;
        assert!(runs.len() == 2 && near(runs[0].total().cost_usd, 0.8) && near(runs[1].total().cost_usd, 0.3));
    }

    #[test]
    fn every_kind_of_restart_keeps_the_totals_and_an_escalation_its_cost() {
        let mut w = World::new("restarts");
        let says = |w: &World, model: &str, session: &str, total: f64, turn: f64| {
            w.says("Dev", &json!({ "type": "assistant", "session_id": session, "message": { "model": model, "content": [] } }).to_string());
            w.says("Dev", &result(session, total, turn));
        };
        let restart = |w: &mut World, next: Agent| {
            w.restart("Dev");
            w.running.insert(World::key("Dev"), next);
            w.refresh();
        };
        w.put(1, "in_progress", "Dev");
        w.refresh();
        says(&w, "claude-sonnet-5-6", "d1", 0.5, 0.5);
        // A new session.
        restart(&mut w, Agent::fake(41, "Dev"));
        says(&w, "claude-sonnet-5-6", "d2", 0.2, 0.2);
        // Back on the first one, on the stronger model, with its counters going on.
        let raise = Raise { team: w.teams[0].id.clone(), task: "1".into(), agent: "Dev".into(), from: "sonnet".into(), to: "opus".into(), failures: 2 };
        w.refresh();
        w.ledger.escalated(raise);
        restart(&mut w, Agent::fake(42, "Dev").resuming("d1"));
        says(&w, "claude-opus-5-6", "d1", 0.8, 0.3);
        // One that does not start, and then does.
        restart(&mut w, Agent::failed("Dev", Some("d1".into())));
        restart(&mut w, Agent::fake(43, "Dev").resuming("d1"));
        says(&w, "claude-opus-5-6", "d1", 0.9, 0.1);
        w.refresh();
        assert!(near(w.run().total().cost_usd, 1.1), "{:?}", w.run().total());
        assert_eq!(w.by_task().iter().map(|(_, cents)| cents).sum::<u32>(), 110);
        w.ledger.stop(None, &mut w.running);
        let book = w.records.read(&w.teams[0]);
        let run = book.runs.last().unwrap();
        let e = &run.escalations[0];
        assert_eq!((e.task.id.as_str(), e.agent.as_str(), e.from.as_str(), e.to.as_str(), e.failures, run.escalations.len()), ("1", "Dev", "sonnet", "opus", 2, 1));
        assert!(near(run.since(e).cost_usd, 0.4) && near(run.total().cost_usd, 1.1), "{:?}", run.since(e));
        assert!(run.gaps.is_empty(), "{:?}", run.gaps);
    }

    #[test]
    fn an_escalated_task_costs_what_anybody_used_on_it_since() {
        let mut w = World::new("escalated-handed-on");
        let costs = |w: &mut World, name: &str, model: &str, cost: f64| {
            w.put(1, "in_progress", name);
            w.refresh();
            w.says(name, &json!({ "type": "assistant", "session_id": name, "message": { "model": model, "content": [] } }).to_string());
            w.says(name, &result(name, cost, cost));
            w.refresh();
        };
        // QA runs on Opus anyway, and had the task before.
        costs(&mut w, "QA", "claude-opus-5-6", 0.3);
        costs(&mut w, "Dev", "claude-sonnet-5-6", 0.2);
        w.ledger.escalated(Raise { team: w.teams[0].id.clone(), task: "1".into(), agent: "Dev".into(), from: "sonnet".into(), to: "opus".into(), failures: 2 });
        let since = |w: &World| w.run().since(&w.run().escalations[0]).cost_usd;
        assert!(near(since(&w), 0.0), "{}", since(&w));
        // Dev on the stronger model, and then QA again.
        costs(&mut w, "Dev", "claude-opus-5-6", 0.6);
        costs(&mut w, "QA", "claude-opus-5-6", 1.0);
        assert!(near(since(&w), 0.4 + 0.7), "{}", since(&w));
    }

    #[test]
    fn a_turn_cut_off_is_flagged_until_its_session_reports_again() {
        let mut w = World::new("cut");
        let answer = r#"{"type":"assistant","session_id":"d1","message":{"model":"claude-opus-5-6","content":[]}}"#;
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.says("Dev", answer);
        w.restart("Dev");
        assert_eq!(w.run().gaps, BTreeSet::from([("d1".into(), "Dev".into(), Gap::CutOff)]));
        // Back on it: the counters went on from what the cut turn used.
        w.says("Dev", &result("d1", 0.4, 0.1));
        w.refresh();
        assert!(w.run().gaps.is_empty() && near(w.run().total().cost_usd, 0.4));
        // Its process died by itself.
        w.says("Dev", answer);
        w.running[&World::key("Dev")].replay(None);
        w.refresh();
        assert_eq!(w.run().gaps.len(), 1);
    }

    #[test]
    fn a_session_cut_off_in_its_first_turn_is_counted_whole_when_it_comes_back() {
        let answer = r#"{"type":"assistant","session_id":"d1","message":{"model":"claude-opus-5-6","content":[]}}"#;
        for (how, before, gap) in [("stopped", 1, true), ("crashed", 1, false), ("restarted", 0, false)] {
            let mut w = World::new(&format!("first-{how}"));
            w.says("Dev", answer);
            w.refresh();
            match how {
                "stopped" => w.ledger.stop(None, &mut w.running),
                "crashed" => w.running.clear(),
                _ => w.restart("Dev"),
            }
            if how != "restarted" {
                w.ledger = w.records.ledger();
            }
            w.running.insert(World::key("Dev"), Agent::fake(41, "Dev").resuming("d1"));
            w.refresh();
            // $4 of the turn cut off, and $1 of this one.
            w.says("Dev", &result("d1", 5.0, 1.0));
            w.refresh();
            let runs = &w.ledger.book(&w.teams[0]).unwrap().runs;
            assert!(runs.len() == before + 1 && near(runs[before].total().cost_usd, 5.0), "{how}: {runs:?}");
            assert!(runs[before].gaps.is_empty(), "{how}: {:?}", runs[before].gaps);
            assert_eq!(!runs[0].gaps.is_empty(), gap, "{how}");
        }
    }

    #[test]
    fn a_run_in_which_nothing_happened_is_kept_only_when_the_app_crashed() {
        let mut w = World::new("empty");
        w.says("Dev", &result("d1", 0.5, 0.5));
        w.refresh();
        w.ledger.stop(None, &mut w.running);
        for how in ["stopped", "crashed"] {
            w.start("Dev");
            w.refresh();
            assert_eq!(w.ledger.book(&w.teams[0]).unwrap().runs.len(), 2, "{how}: shown while it is under way");
            if how == "stopped" {
                w.ledger.stop(None, &mut w.running);
            } else {
                w.running.clear();
                w.ledger = w.records.ledger();
                w.refresh();
            }
            let runs = &w.ledger.book(&w.teams[0]).unwrap().runs;
            // What a run used before its first record is not known when the app did not end it.
            let kept = usize::from(how == "crashed");
            assert!(runs.len() == 1 + kept && near(runs[0].total().cost_usd, 0.5), "{how}: {runs:?}");
            assert!(runs[1..].iter().all(|r| r.end == End::Crashed), "{how}: {runs:?}");
            assert_eq!(w.records.read(&w.teams[0]).runs.len(), 1 + kept, "{how}");
        }
    }

    #[test]
    fn a_run_the_app_crashed_in_is_closed_at_the_next_start() {
        let mut w = World::new("crash");
        w.says("Dev", &result("d1", 0.5, 0.5));
        w.refresh();
        let path = w.records.0.join(format!("{}.json", w.teams[0].id));
        // As it was saved an hour before the next start.
        let mut saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["runs"][0]["end"], "under_way");
        let last = history::now() - 3600;
        saved["runs"][0]["updated"] = last.into();
        fs::write(&path, saved.to_string()).unwrap();
        w.ledger = w.records.ledger();
        w.running.clear();
        w.refresh();
        let run = w.run();
        assert_eq!((run.end, run.updated), (End::Crashed, last));
        assert!(near(run.total().cost_usd, 0.5));
        assert_eq!(serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap()["runs"][0]["end"], "crashed");
        // The next run does not go on in it.
        w.start("Dev");
        w.refresh();
        assert_eq!(w.ledger.book(&w.teams[0]).unwrap().runs.len(), 2);
    }

    #[test]
    fn records_that_cannot_be_read_are_kept_aside() {
        let mut w = World::new("unreadable");
        w.ledger.stop(None, &mut w.running);
        let path = w.records.0.join(format!("{}.json", w.teams[0].id));
        fs::write(&path, "{\"runs\":[{").unwrap();
        w.ledger = w.records.ledger();
        w.start("Dev");
        w.refresh();
        let book = w.ledger.book(&w.teams[0]).unwrap();
        assert!(book.lost.as_ref().unwrap().contains(".unreadable") && book.unsaved.is_none());
        let aside = fs::read_dir(&w.records.0).unwrap().flatten().find(|f| f.path().extension().is_some_and(|e| e == "unreadable")).unwrap();
        assert_eq!(fs::read_to_string(aside.path()).unwrap(), "{\"runs\":[{");
        // Where they cannot be saved, they say so and are tried again.
        fs::remove_dir_all(&w.records.0).unwrap();
        fs::write(&w.records.0, "").unwrap();
        w.says("Dev", &result("d1", 0.5, 0.5));
        w.refresh();
        assert!(w.ledger.book(&w.teams[0]).unwrap().unsaved.is_some());
        fs::remove_file(&w.records.0).unwrap();
        w.refresh();
        assert!(w.ledger.book(&w.teams[0]).unwrap().unsaved.is_none());
        assert!(near(w.records.read(&w.teams[0]).runs[0].total().cost_usd, 0.5));
    }

    #[test]
    fn records_that_cannot_be_moved_aside_are_not_replaced() {
        let mut w = World::new("in-the-way");
        w.ledger.stop(None, &mut w.running);
        let id = w.teams[0].id.clone();
        let path = w.records.0.join(format!("{id}.json"));
        fs::write(&path, "{\"runs\":[{").unwrap();
        // Folders where the file is to go, for as long as the test can take.
        let taken: Vec<PathBuf> = (0..120).map(|s| w.records.0.join(format!("{id}.{}.unreadable", history::now() + s))).collect();
        taken.iter().for_each(|p| fs::create_dir(p).unwrap());
        w.ledger = w.records.ledger();
        w.start("Dev");
        w.says("Dev", &result("d1", 0.5, 0.5));
        w.refresh();
        w.refresh();
        let book = w.ledger.book(&w.teams[0]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"runs\":[{");
        assert!(book.unsaved.is_some() && book.lost.as_ref().unwrap().starts_with(&format!("{} (", path.display())), "{:?}", book.lost);
        taken.iter().for_each(|p| fs::remove_dir(p).unwrap());
        w.refresh();
        let book = w.ledger.book(&w.teams[0]).unwrap();
        assert!(book.unsaved.is_none() && book.lost.as_ref().unwrap().contains(".unreadable ("), "{:?}", book.lost);
        assert!(near(w.records.read(&w.teams[0]).runs[0].total().cost_usd, 0.5));
    }

    #[test]
    fn the_cost_of_a_task_counts_those_completed_in_the_run_and_still_complete() {
        let mut w = World::new("completed");
        assert_eq!((w.run().cost_per_task(), w.run().total().cache_share()), (None, None));
        w.ledger.stop(None, &mut w.running);
        w.put(1, "completed", "Dev");
        w.start("Dev");
        w.refresh();
        w.says("Dev", &result("d1", 0.6, 0.6));
        w.put(2, "completed", "Dev");
        w.put(3, "completed", "Dev");
        w.refresh();
        // Task 1 was complete before the run.
        assert!(near(w.run().cost_per_task().unwrap(), 0.3));
        assert!((w.run().total().cache_share().unwrap() - 30.0 / 35.0).abs() < 1e-9);
        w.put(3, "pending", "Dev");
        w.put(1, "in_progress", "Dev");
        w.refresh();
        assert!(near(w.run().cost_per_task().unwrap(), 0.6));
        w.put(1, "completed", "Dev");
        w.refresh();
        assert!(near(w.run().cost_per_task().unwrap(), 0.3), "reopened and completed again in this run");
    }

    #[test]
    fn waiting_on_dependencies_and_on_a_restart_are_told_apart() {
        let mut w = World::new("waits");
        let blocked = r#"{"id":"2","subject":"s","status":"pending","owner":"QA","blockedBy":["1"]}"#;
        w.put(1, "in_progress", "Dev");
        w.lists.write(&w.teams[0], 2, blocked);
        (0..3).for_each(|_| w.refresh());
        assert_eq!(w.run().waits, BTreeMap::from([("QA".into(), Wait { blocked: 3.0, restarting: 0.0 })]));
        // It has something else to do.
        w.put(3, "pending", "QA");
        w.refresh();
        w.put(3, "completed", "QA");
        w.put(1, "completed", "Dev");
        w.refresh();
        assert_eq!(w.run().waits["QA"].blocked, 3.0);
        // Dev is away for two refreshes.
        w.ready = false;
        w.restart("Dev");
        w.refresh();
        w.ready = true;
        w.refresh();
        w.refresh();
        assert_eq!(w.run().waits["Dev"], Wait { blocked: 0.0, restarting: 2.0 });
        // It never registers, but it works.
        w.ready = false;
        w.restart("Dev");
        w.says("Dev", &result("d2", 0.1, 0.1));
        w.refresh();
        w.refresh();
        assert_eq!(w.run().waits["Dev"].restarting, 3.0);
        // It never registers and has nothing to do: not known to be away for longer than the others would wait for it.
        w.restart("QA");
        (0..90).for_each(|_| w.refresh());
        assert_eq!(w.run().waits["QA"].restarting, 60.0);
    }

    #[test]
    fn a_team_renamed_while_it_runs_keeps_its_records() {
        let mut w = World::new("renamed");
        w.says("Dev", &result("d1", 0.1, 0.1));
        w.refresh();
        w.teams[0].name = "Renamed".into();
        w.says("Dev", &result("d1", 0.3, 0.2));
        w.refresh();
        assert!(near(w.run().total().cost_usd, 0.3) && w.run().end == End::UnderWay);
        w.says("Dev", &result("d1", 0.4, 0.1));
        w.ledger.stop(None, &mut w.running);
        assert!(near(w.records.read(&w.teams[0]).runs[0].total().cost_usd, 0.4));
    }

    #[test]
    fn a_name_edited_and_put_back_while_the_team_runs_changes_nothing() {
        let mut w = World::new("name-back");
        w.ledger.stop(None, &mut w.running);
        (1..=20).for_each(|id| w.put(id, "completed", "Dev"));
        w.start("Dev");
        w.refresh();
        w.put(21, "completed", "Dev");
        w.says("Dev", &result("d1", 2.0, 2.0));
        w.refresh();
        w.put(22, "in_progress", "Dev");
        w.refresh();
        for name in ["Tx", "T"] {
            w.teams[0].name = name.into();
            w.refresh();
            assert!(w.run().completed.len() == 1 && near(w.run().cost_per_task().unwrap(), 2.0), "as {name}");
        }
        w.says("Dev", &result("d1", 2.5, 0.5));
        w.refresh();
        assert_eq!(w.by_task(), [(Some((0, "21")), 200), (Some((0, "22")), 50)]);
    }

    #[test]
    fn the_records_hold_no_text_of_agents_or_tasks() {
        let mut w = World::new("private");
        let task = json!({ "id": "1", "subject": "MARKER subject", "description": "MARKER description", "status": "in_progress", "owner": "Dev", "metadata": { "note": "MARKER" } });
        w.lists.write(&w.teams[0], 1, &task.to_string());
        w.refresh();
        let content = json!([{ "type": "text", "text": "MARKER answer" },
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "export TOKEN=MARKER" } },
            { "type": "tool_use", "id": "t2", "name": "SendMessage", "input": { "to": "QA", "message": "MARKER message" } }]);
        w.says("Dev", &json!({ "type": "assistant", "session_id": "d1", "message": { "model": "claude-opus-5-6", "content": content } }).to_string());
        w.says("Dev", &json!({ "type": "user", "session_id": "d1", "message": { "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "MARKER output" }] } }).to_string());
        let mut end: Value = serde_json::from_str(&result("d1", 0.1, 0.1)).unwrap();
        end["result"] = "MARKER result".into();
        w.says("Dev", &end.to_string());
        w.refresh();
        w.says("QA", &json!({ "type": "result", "session_id": "q1", "is_error": true, "result": "MARKER error" }).to_string());
        w.ledger.stop(None, &mut w.running);
        let text = fs::read_to_string(w.records.0.join(format!("{}.json", w.teams[0].id))).unwrap();
        assert!(text.contains("\"d1\"") && text.contains("claude-opus-5-6") && text.contains("unreported"), "{text}");
        assert!(!text.contains("MARKER"), "{text}");
        // Nothing else either: every key is one of the format.
        let mut book: Value = serde_json::from_str(&text).unwrap();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&book), ["generation", "runs", "sessions", "tasks"]);
        let run = book["runs"][0].take();
        assert_eq!(keys(&run), ["completed", "end", "escalations", "gaps", "spent", "started", "updated", "waits"]);
        assert_eq!(keys(&run["spent"][0]), ["agent", "model", "role", "task", "usage"]);
    }
}
