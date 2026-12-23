//! The session manager: decides when an agent goes on to another session, and restarts it. The planner works only on
//! what it is given, so it runs in tests without agents.
use crate::Running;
use crate::chat_log::Log;
use crate::ledger::Ledger;
use crate::models::{self, Model};
use crate::runner::{Agent, Entry, Status, Verdict};
use crate::tasks::{Board, List, Task};
use crate::team::{Checked, Member, SessionPolicy, Store, Team};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// QA failures of a task in a row that call for a new start: a new session, the stronger model, or both.
const QA_LIMIT: u32 = 2;

/// What the planner knows of a running agent.
#[derive(Clone, Default)]
pub struct Seat {
    /// Its process: another one means the agent was restarted.
    pub pid: u32,
    pub session: Option<String>,
    pub at_rest: bool,
    pub exited: bool,
    /// Its session, once there is something in it to resume.
    pub conversation: Option<String>,
    /// The tokens its session holds, if known.
    pub context: Option<u64>,
    /// The model that answers; empty when not known.
    pub model: String,
    /// It was started on the team's stronger model.
    pub raised: bool,
}

/// The running agents by (team, agent), as in `Running`.
pub type Seats = HashMap<(String, String), Seat>;

/// What each running agent is doing now.
pub fn seats(running: &Running) -> Seats {
    let seat = |a: &Agent| Seat {
        pid: a.pid(),
        session: a.session_id(),
        at_rest: a.at_rest(),
        exited: a.status() == Status::Exited,
        conversation: a.conversation(),
        context: a.context(),
        model: a.model(),
        raised: a.raised,
    };
    running.iter().map(|(k, a)| (k.clone(), seat(a))).collect()
}

/// An agent to start, or to restart under its name.
#[derive(Debug, Default, PartialEq)]
pub struct Restart {
    pub team: String,
    pub agent: String,
    /// The session to go back to; None = a new one.
    pub resume: Option<String>,
    /// On the team's stronger model instead of its own.
    pub raised: bool,
    /// The reason, shown in the agent's chat.
    pub why: String,
    /// The task it goes on to.
    pub task: Option<String>,
    /// What to tell the agent once it is back.
    pub prompt: Option<String>,
}

/// A task that goes on with the team's stronger model.
#[derive(Debug, PartialEq)]
pub struct Raise {
    /// The team's id.
    pub team: String,
    pub task: String,
    pub agent: String,
    pub from: String,
    pub to: String,
    pub failures: u32,
}

/// A reopened task that the agent completed in another session than the one it is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub task: String,
    pub session: String,
    /// Back on it, the agent belongs on the team's stronger model.
    pub raised: bool,
}

/// Where the earlier work is that a task goes on with.
#[derive(PartialEq)]
struct Link {
    session: String,
    /// The task done there: the same one, or the one it follows.
    done: String,
}

/// What the planner remembers of an agent between refreshes.
#[derive(Default)]
struct Memory {
    pid: Option<u32>,
    /// The refresh that first saw this process: what was still open then, no earlier process completed.
    since: u64,
    /// The completed tasks it owned when its session started. A completed task not in it ends the session. None until
    /// its team's list is read whole.
    finished: Option<HashSet<String>>,
    /// The reopened tasks for which it gets back the session that completed them, one at a time, once at rest.
    reopened: Vec<String>,
    /// The one it was last brought back for.
    back_for: Option<String>,
    /// The session that the rest is about.
    session: Option<String>,
    /// The open tasks that belong to this session: started in it, or what it was started for.
    started: HashSet<String>,
    /// The tasks in progress that it did not start in this session: since before it, or because somebody else put them
    /// in progress. None until its team's list is read whole.
    inherited: Option<HashSet<String>>,
    /// It was at rest at every refresh since the list was last read whole, that one included.
    rested: bool,
    /// The session has worked on a task, or goes on from an earlier conversation.
    worked: bool,
    /// The task it is being restarted for.
    given: Option<String>,
    /// The user is choosing its session: the started tasks go along to that one.
    chosen: Option<HashSet<String>>,
    /// The tasks that were open then. They do not make it leave that session before it completed something there.
    kept: HashSet<String>,
    /// The model it last answered on with nothing set for it, in this session or an earlier one.
    answered: String,
}

/// What was seen of a running team's tasks since its list was last read whole.
struct Seen {
    /// That last whole read, and which refresh it was.
    list: Arc<List>,
    at: u64,
    /// The tasks seen open since, by id, and at which refresh last.
    open: HashMap<String, u64>,
    completed: HashMap<String, Completion>,
}

struct Completion {
    /// Another subject is another task under the same id.
    subject: String,
    pid: u32,
    session: Option<String>,
}

#[derive(Default)]
pub struct Planner {
    /// Counts the refreshes.
    refresh: u64,
    /// By team name.
    seen: HashMap<String, Seen>,
    memory: HashMap<(String, String), Memory>,
    /// Verdicts not on record yet, as (team, agent, verdict): a team whose list is stale waits.
    verdicts: Vec<(String, String, Verdict)>,
    /// The tokens each session held when last seen.
    contexts: HashMap<String, u64>,
    /// The models last offered to each team.
    offered: HashMap<String, Vec<Model>>,
    /// The members that belong on their team's stronger model now, running or not.
    raised: HashSet<(String, String)>,
    /// The sessions the Persistent policy leaves to the user to go back to.
    offers: HashMap<(String, String), Vec<Offer>>,
    /// Lines for the agents' chats, until the app takes them.
    pub notes: Vec<((String, String), String)>,
    /// Tasks just moved to the stronger model, until the app takes them.
    pub raises: Vec<Raise>,
}

impl Planner {
    /// Takes the QA verdicts the agents recorded, and the models they are offered. Before the task lists are read, so the
    /// tasks the verdicts are about are on them.
    pub fn collect(&mut self, running: &Running) {
        for ((team, agent), a) in running {
            self.verdicts.extend(a.take_verdicts().into_iter().map(|v| (team.clone(), agent.clone(), v)));
        }
        for team in running.keys().map(|(team, _)| team).collect::<HashSet<_>>() {
            let offered = models::offered(team, running);
            if !offered.is_empty() {
                self.offered.insert(team.clone(), offered);
            }
        }
    }

    /// Whether the agent belongs on its team's stronger model: while the task it is on was moved to it.
    pub fn raised(&self, key: &(String, String)) -> bool {
        self.raised.contains(key)
    }

    pub fn offers(&self, key: &(String, String)) -> &[Offer] {
        self.offers.get(key).map_or(&[], Vec::as_slice)
    }

    /// The user is putting the agent on another session, for `task` if given: what it has to do now stays with that one.
    fn chosen(&mut self, key: &(String, String), task: Option<&str>) {
        let memory = self.memory.entry(key.clone()).or_default();
        memory.chosen = Some(memory.started.iter().cloned().chain(task.map(String::from)).collect());
        self.offers.remove(key);
    }

    /// Which members to restart, once per refresh. A completion is on record in `store` before its owner is restarted.
    pub fn decide(&mut self, store: &mut Store, board: &Board, seats: &Seats) -> Vec<Restart> {
        self.record(store, board, seats);
        self.plan(store, board, seats)
    }

    /// Records the session that completed each task and the verdicts collected, and notes the tasks that were reopened. A
    /// team whose list is stale waits, but who completes what is noted: the agent may have been restarted by the time the
    /// list is whole again.
    // shortcut: what agents did in the last second before the app is killed is not on record. A task completed again then
    // lacks its session, and its next QA failure does not count; save that it was open, if that turns out to matter.
    pub fn record(&mut self, store: &mut Store, board: &Board, seats: &Seats) {
        self.refresh += 1;
        for team in &store.teams.clone() {
            let Some(list) = board.list(team) else { continue };
            let whole = list.stale.is_none();
            if whole {
                store.keep_tasks(&team.name, &list.tasks);
            }
            if !seats.keys().any(|(t, _)| *t == team.name) {
                continue;
            }
            for (key, seat) in seats.iter().filter(|((t, _), _)| *t == team.name) {
                let memory = self.memory.entry(key.clone()).or_default();
                let restarted = memory.pid.replace(seat.pid) != Some(seat.pid);
                if restarted {
                    (memory.since, memory.finished) = (self.refresh, None);
                }
                memory.follow(seat, restarted);
                let rested = memory.rested && seat.at_rest;
                memory.rested = if whole { seat.at_rest } else { rested };
                if whole {
                    memory.finished.get_or_insert_with(|| finished_by(list, &key.1));
                    memory.note(list, &key.1, rested);
                    if let Some(started) = memory.chosen.take() {
                        memory.worked |= !started.is_empty();
                        memory.started.extend(started);
                        let open = open_tasks(store, team, list, &key.1);
                        memory.kept = open.iter().map(|t| t.id.clone()).collect();
                        // The new session that QA failures call for is the one the user chose.
                        for t in open.into_iter().filter(|t| store.check(&team.name, t).is_some()).collect::<Vec<_>>() {
                            let check = store.check_mut(&team.name, t);
                            check.reset_at = check.failures;
                        }
                    }
                }
                if let Some((session, tokens)) = seat.session.clone().zip(seat.context) {
                    self.contexts.insert(session, tokens);
                }
            }
            // None until the list is first read whole: whatever is done was completed at some earlier time.
            if let Some(seen) = self.seen.get_mut(&team.name) {
                for task in if whole { &list.tasks } else { &list.partial } {
                    seen.note(team, task, seats, &self.memory, self.refresh);
                }
            }
            if !whole {
                continue;
            }
            let seen = Seen { list: list.clone(), at: self.refresh, open: HashMap::new(), completed: HashMap::new() };
            let before = self.seen.insert(team.name.clone(), seen);
            for (task, before) in before.iter().flat_map(|b| list.tasks.iter().map(move |t| (t, b))) {
                let was = before.was_done(&task.id);
                if task.done() && (!was || before.open.contains_key(&task.id)) {
                    store.check_mut(&team.name, task).completed = true;
                    let by = before.completed.get(&task.id);
                    store.record_task(&team.name, by.and_then(|c| c.session.as_deref()), task);
                    // Only for the process that completed it: another one does not have that context.
                    let memory = by.and_then(|c| self.memory.values_mut().find(|m| m.pid == Some(c.pid)));
                    if let Some(finished) = memory.and_then(|m| m.finished.as_mut()) {
                        finished.remove(&task.id);
                    }
                } else if was
                    && !task.done()
                    && let Some((agent, _)) = resume_target(store, team, task)
                {
                    let reopened = &mut self.memory.entry((team.name.clone(), agent)).or_default().reopened;
                    if !reopened.contains(&task.id) {
                        reopened.push(task.id.clone());
                    }
                }
            }
            for (_, agent, verdict) in self.verdicts.extract_if(.., |(t, ..)| *t == team.name) {
                judge(store, team, list, &agent, &verdict);
            }
        }
    }

    /// Which members to restart now, each at most once.
    fn plan(&mut self, store: &mut Store, board: &Board, seats: &Seats) -> Vec<Restart> {
        let mut restarts = Vec::new();
        for team in &store.teams.clone() {
            let Some(list) = board.valid(team) else { continue };
            for m in &team.members {
                restarts.extend(self.plan_member(store, team, list, m, seats.get(&(team.name.clone(), m.name.clone()))));
            }
        }
        restarts
    }

    /// Whether to restart `m`, and on what, by its team's policy and the QA failures of its task. Both at once: one event
    /// restarts it once. Only a member at rest is restarted, and one restarted for a task is pointed at it, because the
    /// lead's message may come while it restarts and fail.
    fn plan_member(&mut self, store: &mut Store, team: &Team, list: &List, m: &Member, seat: Option<&Seat>) -> Option<Restart> {
        let key = (team.name.clone(), m.name.clone());
        let offered = self.offered.get(&team.name).map_or(&[][..], Vec::as_slice);
        let memory = self.memory.entry(key.clone()).or_default();
        let from = memory.own_model(team, m, seat, offered);
        let case = Case { store, team, list, m, seat, no_raise: no_raise(team, m, offered, &from), from };
        let strong = |t: &&Task| case.strong(t);
        let open = open_tasks(store, team, list, &m.name);
        // What it is on, or without that, what it can go on to.
        let on_it = |t: &Task| if seat.is_some() { memory.started.contains(&t.id) } else { t.in_progress() };
        let started: Vec<&Task> = open.iter().copied().filter(|t| on_it(t)).collect();
        let ready: Vec<&Task> = if started.is_empty() { open.iter().copied().filter(|t| case.free(t)).collect() } else { started.clone() };
        // One that goes on in another session comes before one that can start where the agent is: the agent is told of the
        // move, but not of staying, so it could begin that one here on the lead's message.
        let elsewhere = |t: &Task| !memory.kept.contains(&t.id) && case.link(t).is_some_and(|l| seat.is_some_and(|s| s.session.as_ref() != Some(&l.session)));
        let on = ready.into_iter().min_by_key(|t| (!strong(t), !t.in_progress(), !elsewhere(t)));
        if on.as_ref().is_some_and(strong) { self.raised.insert(key.clone()) } else { self.raised.remove(&key) };

        let seat = seat?;
        let offer = |t: &&Task| {
            let link = case.link(t).filter(|l| l.done == t.id && Some(&l.session) != seat.session.as_ref())?;
            Some(Offer { task: t.id.clone(), session: link.session, raised: strong(t) || started.iter().any(strong) })
        };
        self.offers.insert(key.clone(), if team.sessions == SessionPolicy::Persistent { open.iter().filter_map(offer).collect() } else { Vec::new() });
        let done = finished_by(list, &m.name);
        let finished = memory.finished.get_or_insert_with(|| done.clone());
        // A reopened task counts as new when it is completed again.
        finished.retain(|id| done.contains(id));
        // None once it is completed again, deleted or handed to someone else.
        let session_for = |id: &String| {
            let task = list.tasks.iter().find(|t| t.id == *id && !t.done())?;
            resume_target(store, team, task).filter(|(agent, _)| *agent == m.name).map(|(_, session)| (task, session))
        };
        memory.reopened.retain(|id| session_for(id).is_some());
        memory.back_for.take_if(|id| session_for(id).is_none());
        if team.sessions != SessionPolicy::Fresh {
            // Those are judged by what is on the list.
            (memory.reopened, memory.back_for) = Default::default();
        }
        if !seat.at_rest {
            return None;
        }
        let new = !done.is_subset(finished);
        memory.finished = Some(done);
        memory.worked |= new;
        if new {
            memory.kept.clear();
        }

        // The task it is restarted for, and the session it goes on with.
        let (task, go) = match team.sessions {
            // One that completed a task gets a new session, so the next task doesn't pay for the old context. One whose
            // task was reopened goes back to the session that completed it, but is not taken off a reopened task for
            // the next one before it is done with it.
            SessionPolicy::Fresh if (new || memory.back_for.is_none()) && !memory.reopened.is_empty() => {
                let id = memory.reopened.remove(0);
                let (t, session) = session_for(&id)?;
                memory.back_for = Some(id.clone());
                (Some(t), Go::Back(Link { session, done: id }))
            }
            SessionPolicy::Fresh => {
                if new {
                    memory.back_for = None;
                }
                let task = on.filter(strong);
                // One on the stronger model already is where it belongs, also when the user moved it.
                match task.filter(|_| !seat.raised).and_then(|t| case.link(t).filter(|l| l.done == t.id)) {
                    Some(link) => (task, Go::Back(link)),
                    None if new => (task, Go::New(New::Completed)),
                    None => (task, Go::Stay),
                }
            }
            SessionPolicy::Persistent => (on.filter(strong), Go::Stay),
            SessionPolicy::Adaptive => match started[..] {
                // Nothing to do yet: the model is chosen with the next task.
                [] => match on? {
                    t if memory.kept.contains(&t.id) => (Some(t).filter(strong), Go::Stay),
                    t => (Some(t), case.adapt(t, seat, memory.worked, &self.contexts)),
                },
                [t] if case.failing(t) => (Some(t), case.adapt(t, seat, memory.worked, &self.contexts)),
                // Its new session waits until the others are done.
                [_, _, ..] if on.is_some_and(|t| case.failing(t)) => return None,
                _ => (on.filter(strong), Go::Stay),
            },
        };
        let raised = task.as_ref().is_some_and(strong);
        let restart = case.restart(seat, task, go, &open, &memory.reopened);
        // One that only waits for the agent, and that it was not told of, is not what this session is for.
        if let Some(t) = task.filter(|t| restart.is_some() || t.in_progress()) {
            memory.started.insert(t.id.clone());
            memory.given = restart.as_ref().map(|_| t.id.clone());
        }

        let (Case { from, no_raise, .. }, to) = (case, team.escalate_to.trim());
        if let Some(why) = no_raise {
            for t in open {
                if store.check(&team.name, t).is_none_or(|c| c.failures < QA_LIMIT || c.escalated || c.skipped == why) {
                    continue;
                }
                let check = store.check_mut(&team.name, t);
                self.notes.push((key.clone(), format!("Task #{} failed QA {} times in a row, but does not move to {to}. {why}.", t.id, check.failures)));
                check.skipped = why.clone();
            }
        }
        // Without a record there is nothing to note.
        if let Some(t) = task.filter(|t| store.check(&team.name, t).is_some()) {
            let check = store.check_mut(&team.name, t);
            if team.sessions == SessionPolicy::Adaptive && check.failures >= QA_LIMIT {
                check.reset_at = check.failures;
            }
            if raised && !check.escalated {
                check.escalated = true;
                if restart.is_none() {
                    self.notes.push((key, format!("Task #{} failed QA {} times in a row: it goes on with {to} too.", t.id, check.failures)));
                }
                self.raises.push(Raise { team: team.id.clone(), task: t.id.clone(), agent: m.name.clone(), from, to: to.into(), failures: check.failures });
            }
        }
        restart
    }

    /// Clears the team's task list and returns the ids of the tasks that remain, as `Board::clear`. Which sessions
    /// completed the deleted ones is forgotten: the ids may start over, and a new task #1 must not resume the session
    /// that did the old one.
    pub fn clear(&mut self, store: &mut Store, board: &mut Board, team: &Team) -> std::io::Result<Vec<String>> {
        let mut tasks = board.list(team).map(|l| l.tasks.clone()).unwrap_or_default();
        let left = board.clear(team)?;
        tasks.retain(|t| left.contains(&t.id));
        store.keep_tasks(&team.name, &tasks);
        self.verdicts.retain(|(t, _, v)| *t != team.name || left.contains(&v.task));
        self.offers.retain(|(t, _), _| *t != team.name);
        if let Some(seen) = self.seen.get_mut(&team.name) {
            seen.completed.retain(|id, _| left.contains(id));
        }
        if left.is_empty() {
            self.seen.remove(&team.name);
        }
        for (_, memory) in self.memory.iter_mut().filter(|((t, _), _)| *t == team.name) {
            memory.started.retain(|id| left.contains(id));
            if left.is_empty() {
                (memory.finished, memory.reopened, memory.back_for, memory.given) = Default::default();
                memory.inherited = Some(HashSet::new());
            }
        }
        Ok(left)
    }
}

/// The session a member goes on with.
#[derive(PartialEq)]
enum Go {
    Stay,
    Back(Link),
    New(New),
}

/// Why a member gets a new session.
#[derive(PartialEq)]
enum New {
    Completed,
    Unrelated,
    /// The task failed QA.
    Failed,
    /// The one it would go on with holds too much, in words.
    Full(String),
}

/// What decides where one member goes on.
struct Case<'a> {
    store: &'a Store,
    team: &'a Team,
    list: &'a List,
    m: &'a Member,
    seat: Option<&'a Seat>,
    /// The model it runs on without the stronger one; empty when not known.
    from: String,
    /// Why it does not get the team's stronger model, if there is one.
    no_raise: Option<String>,
}

impl Case<'_> {
    fn check(&self, t: &Task) -> Option<&Checked> {
        self.store.check(&self.team.name, t)
    }

    fn failures(&self, t: &Task) -> u32 {
        self.check(t).map_or(0, |c| c.failures)
    }

    /// Whether the task belongs on the stronger model. It moves there while its agent runs, and once the model of that is
    /// known.
    fn strong(&self, t: &Task) -> bool {
        let known = self.seat.is_some_and(|s| s.raised || !self.from.is_empty());
        !self.team.escalate_to.trim().is_empty() && self.no_raise.is_none() && self.check(t).is_some_and(|c| c.escalated || known && c.failures >= QA_LIMIT)
    }

    /// Whether it failed again since it got its last new session.
    fn failing(&self, t: &Task) -> bool {
        self.check(t).is_some_and(|c| c.failures >= QA_LIMIT && c.failures > c.reset_at)
    }

    /// Whether what failed is what the session that last completed it did.
    fn failed(&self, t: &Task) -> bool {
        self.check(t).is_some_and(|c| c.failures >= QA_LIMIT && !c.completed)
    }

    fn link(&self, t: &Task) -> Option<Link> {
        link(self.store, self.team, self.list, &self.m.name, t)
    }

    /// Whether it waits on no other task.
    fn free(&self, t: &Task) -> bool {
        !self.list.tasks.iter().any(|b| !b.done() && t.blocked_by.contains(&b.id))
    }

    /// The Adaptive policy: the session that holds the work `t` goes on with, else one that holds no other work.
    /// `worked`: the one the member is on does.
    fn adapt(&self, t: &Task, seat: &Seat, worked: bool, contexts: &HashMap<String, u64>) -> Go {
        let full = |session: Option<&String>| {
            let (tokens, limit) = (*contexts.get(session?)?, self.team.context_limit);
            (tokens >= limit).then(|| format!("holds {tokens} tokens, with the limit at {limit}"))
        };
        let full_here = full(seat.session.as_ref());
        // One that has done nothing yet is as good as a new one.
        let good = !worked && full_here.is_none();
        let new = |why| if good { Go::Stay } else { Go::New(why) };
        match (self.link(t), full_here) {
            _ if self.failing(t) || self.failed(t) => new(New::Failed),
            (Some(l), _) => match full(Some(&l.session)) {
                Some(over) => new(New::Full(format!("that of task #{} {over}", l.done))),
                None => Go::Back(l),
            },
            (None, Some(over)) if !worked => new(New::Full(format!("this one {over}"))),
            (None, _) => new(New::Unrelated),
        }
    }

    /// The restart that takes the member, on `seat`, to `go` for `task`, on the model that calls for. None when it is
    /// there already. `reopened`: the tasks that wait to go back to a session of their own.
    fn restart(&self, seat: &Seat, task: Option<&Task>, go: Go, open: &[&Task], reopened: &[String]) -> Option<Restart> {
        let raised = task.is_some_and(|t| self.strong(t));
        let go = if matches!(&go, Go::Back(l) if seat.session.as_ref() == Some(&l.session)) { Go::Stay } else { go };
        if go == Go::Stay && raised == seat.raised {
            return None;
        }
        let (id, failures) = task.map_or(("", 0), |t| (&t.id, self.failures(t)));
        let what = match &go {
            Go::Stay if task.is_none() => "same session".into(),
            Go::Stay => format!("task #{id} goes on in this session"),
            Go::Back(l) if l.done == id => format!("task #{id} reopened, back on the session that completed it"),
            Go::Back(l) => format!("task #{id} follows task #{}, back on the session that completed that one", l.done),
            Go::New(New::Completed) => "task completed, new session for the next task".into(),
            Go::New(New::Unrelated) => format!("task #{id} is not a follow-up of earlier work, new session"),
            Go::New(New::Failed) => format!("task #{id} failed QA {failures} times in a row, new session"),
            Go::New(New::Full(over)) => format!("task #{id} needs a new session, {over}"),
        };
        let (from, to) = (if self.from.is_empty() { "the default model" } else { &self.from }, self.team.escalate_to.trim());
        let model = match (raised, seat.raised) {
            (true, false) if go == Go::New(New::Failed) => format!(", on {to} instead of {from}"),
            (true, false) if failures >= QA_LIMIT => format!(", on {to} instead of {from} after {failures} QA failures in a row"),
            (true, false) => format!(", on {to} as before"),
            (false, true) => format!(", back on {from}"),
            _ => String::new(),
        };
        let resume = match go {
            Go::Stay => seat.conversation.clone(),
            Go::Back(l) => Some(l.session),
            Go::New(_) => None,
        };
        Some(Restart {
            team: self.team.name.clone(),
            agent: self.m.name.clone(),
            raised,
            why: format!("{}: {what}{model}", self.team.sessions.label()),
            task: task.map(|t| t.id.clone()),
            prompt: task.map(|t| self.prompt(t, resume.as_ref(), open, reopened)),
            resume,
        })
    }

    /// What to tell the member once it is back for `t`, on session `resume` or on a new one.
    fn prompt(&self, t: &Task, resume: Option<&String>, open: &[&Task], reopened: &[String]) -> String {
        let mut prompt = match (resume, self.link(t)) {
            (None, _) => next_prompt(&t.id),
            (Some(s), Some(l)) if *s != l.session => go_on_prompt(&t.id),
            (_, Some(l)) if l.done == t.id => reopened_prompt(&t.id, reopened),
            (_, Some(l)) => follow_up_prompt(&t.id, &l.done),
            (_, None) => go_on_prompt(&t.id),
        };
        // Those that may need another session; one that follows this task stays with it.
        let apart = |o: &Task| o.id != t.id && self.free(o) && followed(o).as_ref() != Some(&t.id) && self.link(o).is_none_or(|l| Some(&l.session) != resume);
        let others: Vec<&str> = open.iter().filter(|o| apart(o)).map(|o| o.id.as_str()).collect();
        if self.team.sessions == SessionPolicy::Adaptive && !others.is_empty() {
            prompt += &format!(" Also waiting for you: #{}. Finish #{} and end your turn first: the app then picks the session for the next one.", others.join(", #"), t.id);
        }
        prompt
    }
}

/// Why `m`, on model `from`, does not move to the team's stronger one; None when it can, or when there is none.
fn no_raise(team: &Team, m: &Member, offered: &[Model], from: &str) -> Option<String> {
    match (team.escalate_to.trim(), m.model.trim()) {
        ("", _) => None,
        (to, "") => models::no_upgrade(offered, from, to),
        (_, pinned) => Some(format!("{} has a model of its own, {pinned}", m.name)),
    }
}

impl Memory {
    /// The model `m` runs on without the stronger one: the one set for it, else Claude Code's default; empty when that is
    /// not known. What it answered on says more than the default on the list, which the user's settings can overrule.
    fn own_model(&mut self, team: &Team, m: &Member, seat: Option<&Seat>, offered: &[Model]) -> String {
        let set = team.model_of(m);
        if !set.is_empty() {
            self.answered.clear();
            return set;
        }
        let seat = seat.filter(|s| !s.raised);
        if let Some(seat) = seat.filter(|s| !s.model.is_empty()) {
            self.answered = seat.model.clone();
        }
        if self.answered.is_empty() && seat.is_some() { models::default_id(offered) } else { self.answered.clone() }
    }

    /// Notes which session the agent is on. What belonged to another one does not belong to this one.
    fn follow(&mut self, seat: &Seat, restarted: bool) {
        // The id of a new session comes with its first event.
        let same = if restarted || self.session.is_some() { self.session.is_some() && self.session == seat.session } else { true };
        if !same {
            self.started.clear();
            self.kept.clear();
            self.inherited = None;
            self.worked = seat.conversation.is_some();
        }
        self.session = seat.session.clone();
    }

    /// Notes which open tasks belong to the agent's session. One that `rested` since the last time started none.
    fn note(&mut self, list: &List, agent: &str, rested: bool) {
        let open: Vec<&Task> = list.tasks.iter().filter(|t| !t.done() && t.owner.as_deref().is_none_or(|o| o == agent)).collect();
        let busy: HashSet<String> = open.iter().filter(|t| t.in_progress() && t.owner.is_some()).map(|t| t.id.clone()).collect();
        if let Some(id) = self.given.take() {
            self.started.insert(id);
            self.worked = true;
        }
        let inherited = self.inherited.get_or_insert_with(|| busy.clone());
        inherited.retain(|id| busy.contains(id));
        if rested {
            inherited.extend(busy.difference(&self.started).cloned());
        }
        let before = self.started.len();
        self.started.extend(busy.difference(inherited).cloned());
        self.worked |= self.started.len() > before;
        self.started.retain(|id| open.iter().any(|t| t.id == *id));
    }
}

impl Seen {
    /// Whether the task was completed at the last whole read.
    fn was_done(&self, id: &str) -> bool {
        self.list.tasks.iter().any(|t| t.id == id && t.done())
    }

    /// Notes what `task` is now, and if a member completed it since the last whole read, in which session.
    fn note(&mut self, team: &Team, task: &Task, seats: &Seats, memory: &HashMap<(String, String), Memory>, refresh: u64) {
        if !task.done() {
            self.open.insert(task.id.clone(), refresh);
            self.completed.remove(&task.id);
            return;
        }
        if self.completed.get(&task.id).is_some_and(|c| c.subject == task.subject) {
            return;
        }
        self.completed.remove(&task.id);
        // The last refresh at which it was not completed yet, on the list or not.
        let open = self.open.get(&task.id).copied().or((!self.was_done(&task.id)).then_some(self.at));
        let owner = task.owner.as_ref().filter(|o| team.members.iter().any(|m| m.name == **o));
        let Some(key) = owner.map(|o| (team.name.clone(), o.clone())) else { return };
        // Restarted since: either process may have completed it.
        if let Some(seat) = seats.get(&key)
            && open.is_some_and(|open| memory[&key].since <= open)
        {
            self.completed.insert(task.id.clone(), Completion { subject: task.subject.clone(), pid: seat.pid, session: seat.session.clone() });
        }
    }
}

/// The ids of the completed tasks `agent` owns.
fn finished_by(list: &List, agent: &str) -> HashSet<String> {
    list.tasks.iter().filter(|t| t.done() && t.owner.as_deref() == Some(agent)).map(|t| t.id.clone()).collect()
}

/// The member to restart and the session to resume when `task` of `team` is reopened: the session that completed
/// it, unless the task now belongs to someone else.
fn resume_target(store: &Store, team: &Team, task: &Task) -> Option<(String, String)> {
    let past = store.task_session(&team.name, task)?;
    if task.owner.as_ref().is_some_and(|o| *o != past.agent) || team.members.iter().all(|m| m.name != past.agent) {
        return None;
    }
    Some((past.agent.clone(), past.id.clone()))
}

/// The open tasks of `agent`. One reopened without an owner is for the agent that completed it.
fn open_tasks<'a>(store: &Store, team: &Team, list: &'a List, agent: &str) -> Vec<&'a Task> {
    let own = |t: &Task| match &t.owner {
        Some(owner) => owner == agent,
        None => resume_target(store, team, t).is_some_and(|(by, _)| by == agent),
    };
    list.tasks.iter().filter(|t| !t.done() && own(t)).collect()
}

/// The id of the task that `task` says it follows.
fn followed(task: &Task) -> Option<String> {
    let id = &task.metadata["follows"];
    let id = id.as_str().map(|s| s.trim().trim_start_matches('#').to_string()).or_else(|| id.as_u64().map(|n| n.to_string()));
    id.filter(|id| !id.is_empty())
}

/// The session in which `agent` did the work that `task` goes on with: that of the task itself when it was reopened,
/// else of the one it follows.
fn link(store: &Store, team: &Team, list: &List, agent: &str, task: &Task) -> Option<Link> {
    if let Some((by, session)) = resume_target(store, team, task) {
        return (by == agent).then(|| Link { session, done: task.id.clone() });
    }
    let followed = followed(task)?;
    let done = list.tasks.iter().find(|t| t.id == followed)?;
    let past = store.task_session(&team.name, done).filter(|h| h.agent == agent)?;
    Some(Link { session: past.id.clone(), done: followed })
}

/// Puts the verdict of `agent` on record. A failure counts once for each time the task was completed, and nobody
/// judges their own work.
fn judge(store: &mut Store, team: &Team, list: &List, agent: &str, verdict: &Verdict) {
    let Some(task) = list.tasks.iter().find(|t| t.id == verdict.task) else { return };
    let by = store.task_session(&team.name, task).map(|h| &h.agent);
    if task.owner.as_ref().or(by).is_some_and(|o| o == agent) {
        return;
    }
    // Never seen completed: it was so before the app looked, or not at all.
    let new = store.check(&team.name, task).is_none();
    if new && !task.done() {
        return;
    }
    let check = store.check_mut(&team.name, task);
    check.completed |= new;
    if verdict.pass {
        (check.failures, check.reset_at) = (0, 0);
    } else if std::mem::take(&mut check.completed) {
        check.failures += 1;
    }
}

const WORK_FROM_IT: &str = "The lead may also message you about it; do not wait for that message, work from the task and report back as usual.";

/// The first message of a new session that gets a task.
pub fn next_prompt(task: &str) -> String {
    format!("[Crewloom] Your next task is #{task}. This is a new session, so you do not remember earlier work. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The first message of a session resumed for a task that builds on `done`.
fn follow_up_prompt(task: &str, done: &str) -> String {
    format!("[Crewloom] Your next task is #{task}. It follows task #{done}, which you completed in this session, so you are back on it. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The first message after a restart on the same session, for a task that goes on in it.
fn go_on_prompt(task: &str) -> String {
    format!("[Crewloom] You were restarted on another model, in the same session. Go on with task #{task}. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The restart the user asks for with an offer.
pub fn take_offer(team: &Team, agent: &str, offer: &Offer) -> Restart {
    let Offer { task, session, raised } = offer;
    let why = format!("Task #{task} reopened: back on the session that completed it, as you asked");
    let prompt = Some(reopened_prompt(task, &[]));
    Restart { team: team.name.clone(), agent: agent.into(), resume: Some(session.clone()), raised: *raised, why, task: Some(task.clone()), prompt }
}

/// The first message of a session resumed for its reopened task, while the `others` it completed wait for their own.
fn reopened_prompt(task: &str, others: &[String]) -> String {
    let mut prompt = format!(
        "[Crewloom] Task #{task}, which you completed in this session, was reopened for a follow-up, so you are \
         back on this session. TaskGet #{task}: its description says what to change. The lead may also message you \
         about it; do not wait for that message, work from the task and report back as usual."
    );
    if !others.is_empty() {
        prompt += &format!(
            " Also reopened: #{}. Finish #{task} and end your turn first: the app then puts you back on the session that \
             completed the next one.",
            others.join(", #")
        );
    }
    prompt
}

/// `restart_seat` for what the user asked in the agent's chat.
pub fn restart_by_hand(team: &Team, r: Restart, chat: Option<Log>, running: &mut Running, tags: &mut HashMap<String, String>, planner: &mut Planner, ledger: &mut Ledger) {
    // The verdicts since the last refresh would go with the old agent.
    planner.collect(running);
    let key = (team.name.clone(), r.agent.clone());
    // Started again where it was, it goes on as before.
    let same = r.resume.is_some() && running.get(&key).is_some_and(|a| a.conversation() == r.resume);
    if !same {
        planner.chosen(&key, r.task.as_deref());
    }
    restart_seat(team, r, chat, running, tags, ledger);
}

/// Restarts one agent, the only way an agent is restarted. Its chat stays on screen, or `chat` replaces it (a past
/// conversation), with the reason below. The rest of the team keeps running; if it was stopped, only this agent
/// starts. One that does not start keeps its place and its chat, with the error, to be started again from there.
pub fn restart_seat(team: &Team, r: Restart, chat: Option<Log>, running: &mut Running, tags: &mut HashMap<String, String>, ledger: &mut Ledger) {
    let team_running = running.keys().any(|(t, _)| *t == team.name);
    let tag = tags.get(&team.name).filter(|_| team_running).cloned().unwrap_or_else(crate::new_tag);
    let key = (team.name.clone(), r.agent.clone());
    let old = running.remove(&key);
    let mut chat = chat.or_else(|| old.as_ref().map(|a| a.log(Log::fork))).unwrap_or_default();
    if let Some(old) = &old {
        ledger.leave(&key, old);
        ledger.restarted(team, &key.1);
    }
    // Stop the old session first: two sessions must not share the name.
    drop(old);
    chat.push(Entry::Tool(r.why.clone()));
    // None when it is no longer in the team.
    if let Some(started) = crate::start_seat(team, &tag, &r) {
        let mut agent = match started {
            Ok(mut agent) => {
                agent.preload(chat);
                if let Some(prompt) = &r.prompt {
                    agent.send(prompt, &[]);
                }
                agent
            }
            Err(e) => {
                chat.push(Entry::Error(format!("{} could not be started: {e}", key.1)));
                let agent = Agent::failed(&crate::prompt::tagged(&key.1, &tag), r.resume);
                agent.preload(chat);
                agent
            }
        };
        agent.raised = r.raised;
        agent.given = r.task.zip(r.prompt);
        running.insert(key, agent);
    }
    tags.insert(team.name.clone(), tag);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::tests::Lists;
    use crate::team::{Member, PastSession, Role};

    /// A team "T" of Dev and QA on a temporary task list, with the agents' state set by hand.
    struct World {
        lists: Lists,
        board: Board,
        store: Store,
        planner: Planner,
        seats: Seats,
        pids: u32,
    }

    impl World {
        fn new(test: &str) -> Self {
            let lists = Lists::new(test);
            let mut team = Team::new("T");
            team.members.extend([Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa)]);
            let store = Store { teams: vec![team, Team::new("U")], ..Store::default() };
            let mut w = World { board: lists.board(), lists, store, planner: Planner::default(), seats: Seats::new(), pids: 0 };
            ["T-lead", "Dev", "QA"].iter().for_each(|agent| w.start(agent, &format!("{agent} 1")));
            w
        }

        /// Puts the agent on a session, in a process of its own, busy.
        fn start(&mut self, agent: &str, session: &str) {
            self.pids += 1;
            self.seats.insert(("T".into(), agent.into()), Seat { pid: self.pids, session: Some(session.into()), ..Seat::default() });
        }

        fn rest(&mut self, agent: &str, at_rest: bool) {
            self.seats.get_mut(&("T".into(), agent.into())).unwrap().at_rest = at_rest;
        }

        fn put(&self, id: u32, subject: &str, status: &str, owner: Option<&str>) {
            self.lists.put(&self.store.teams[0], id, subject, status, owner);
        }

        fn delete(&self, id: u32) {
            std::fs::remove_file(self.lists.dir(&self.store.teams[0]).join(format!("{id}.json"))).unwrap();
        }

        /// Notes the running sessions in the history, as the app does.
        fn record_sessions(&mut self) {
            for ((team, agent), seat) in &self.seats {
                if let Some(id) = &seat.session
                    && !self.store.history.iter().any(|h| h.id == *id)
                {
                    let (team, agent, id) = (team.clone(), agent.clone(), id.clone());
                    self.store.history.push(PastSession { team, agent, id, started_at: 0, preview: String::new(), completed: Vec::new() });
                }
            }
        }

        /// One refresh, as (agent, session to resume) of each restart. The restarts are not carried out.
        fn refresh(&mut self) -> Vec<(String, Option<String>)> {
            self.decide().into_iter().map(|r| (r.agent, r.resume)).collect()
        }

        fn decide(&mut self) -> Vec<Restart> {
            self.board.refresh(&self.store.teams, 0, &self.seats, &HashMap::from([("T".into(), "ab12".into())]));
            self.record_sessions();
            self.planner.decide(&mut self.store, &self.board, &self.seats)
        }

        /// With Dev at rest on "Dev 1", on Sonnet, and Opus as the stronger model.
        fn with(test: &str, sessions: SessionPolicy) -> Self {
            let mut w = World::new(test);
            let team = &mut w.store.teams[0];
            (team.sessions, team.lead_model, team.escalate_to) = (sessions, "sonnet".into(), "opus".into());
            // Seen before its first answer, as an agent that was just started is.
            assert_eq!(w.decide(), []);
            w.seats.values_mut().for_each(|s| s.conversation = s.session.clone());
            w.rest("Dev", true);
            w
        }

        fn dev(&mut self) -> &mut Seat {
            self.seats.get_mut(&("T".into(), "Dev".into())).unwrap()
        }

        /// Dev's session, and whether it is on the stronger model.
        fn dev_on(&mut self) -> (String, bool) {
            let dev = self.dev();
            (dev.session.clone().unwrap(), dev.raised)
        }

        /// Puts the agent where the restart says, at rest. A new session is called after its process.
        fn carry_out(&mut self, r: &Restart) {
            self.pids += 1;
            let session = Some(r.resume.clone().unwrap_or_else(|| format!("{} {}", r.agent, self.pids)));
            let seat = Seat { pid: self.pids, conversation: r.resume.clone(), session, at_rest: true, raised: r.raised, ..Seat::default() };
            self.seats.insert(("T".into(), r.agent.clone()), seat);
        }

        /// One refresh whose restarts are carried out, as the reason of each. Another one right after it restarts nothing.
        fn step(&mut self) -> Vec<String> {
            let restarts = self.decide();
            restarts.iter().for_each(|r| self.carry_out(r));
            assert_eq!(self.decide(), [], "after {restarts:?}");
            restarts.into_iter().map(|r| r.why).collect()
        }

        /// A task of Dev, with what `more` adds to it.
        fn task(&self, id: u32, status: &str, more: serde_json::Value) {
            let mut task = serde_json::json!({ "id": id.to_string(), "subject": format!("task {id}"), "status": status, "owner": "Dev-ab12", "blockedBy": [] });
            task.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap_or_default());
            self.lists.write(&self.store.teams[0], id, &task.to_string());
        }

        /// Dev takes the task and completes it, in one turn.
        fn done(&mut self, id: u32) -> Vec<String> {
            let dev = self.dev();
            (dev.at_rest, dev.conversation) = (false, dev.session.clone());
            self.task(id, "in_progress", NONE);
            assert_eq!(self.decide(), [], "in a turn");
            self.task(id, "completed", NONE);
            self.rest("Dev", true);
            self.step()
        }

        /// Whether QA's verdicts change anything for the team.
        fn judged(&self) -> bool {
            self.store.teams[0].sessions != Fresh || !self.store.teams[0].escalate_to.is_empty()
        }

        fn verdict(&mut self, agent: &str, task: u32, pass: bool) {
            self.planner.verdicts.push(("T".into(), agent.into(), Verdict { task: task.to_string(), pass }));
        }

        /// QA fails the task, and the lead reopens it.
        fn fails(&mut self, id: u32) -> Vec<String> {
            self.verdict("QA", id, false);
            self.task(id, "pending", NONE);
            self.step()
        }

        fn clear(&mut self) -> Vec<String> {
            let team = self.store.teams[0].clone();
            self.planner.clear(&mut self.store, &mut self.board, &team).unwrap()
        }

        /// How many completions are remembered.
        fn remembered(&self) -> usize {
            self.store.history.iter().map(|h| h.completed.len()).sum()
        }

        /// Dev completes task 1, "one", on session "Dev 1" and goes on to "Dev 2", at rest.
        fn dev_completed_one(&mut self) {
            self.put(1, "one", "in_progress", Some("Dev-ab12"));
            assert_eq!(self.refresh(), []);
            self.put(1, "one", "completed", Some("Dev-ab12"));
            self.rest("Dev", true);
            assert_eq!(self.refresh(), [("Dev".into(), None)]);
            self.start("Dev", "Dev 2");
            self.rest("Dev", true);
            assert_eq!(self.refresh(), []);
        }

        fn session_of(&self, id: &str) -> Option<&str> {
            let list = self.board.list(&self.store.teams[0]).unwrap();
            self.store.task_session("T", list.tasks.iter().find(|t| t.id == id)?).map(|h| h.id.as_str())
        }
    }

    const NONE: serde_json::Value = serde_json::Value::Null;
    use SessionPolicy::{Adaptive, Fresh, Persistent};

    fn back_on_dev_1() -> Vec<(String, Option<String>)> {
        vec![("Dev".into(), Some("Dev 1".into()))]
    }

    #[test]
    fn a_completion_is_recorded_before_its_owner_is_restarted() {
        let mut w = World::new("recorded");
        w.put(1, "one", "in_progress", Some("Dev-ab12"));
        w.put(2, "two", "in_progress", Some("QA-ab12"));
        w.put(3, "plan", "in_progress", Some("T-lead-ab12"));
        assert_eq!(w.refresh(), []);
        (1..4).zip([("one", "Dev-ab12"), ("two", "QA-ab12"), ("plan", "T-lead-ab12")]).for_each(|(id, (s, o))| w.put(id, s, "completed", Some(o)));
        w.rest("Dev", true);
        w.rest("T-lead", true);
        // On record at the very refresh that restarts Dev; QA is still in its turn, and the lead keeps its session.
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        assert_eq!((w.session_of("1"), w.session_of("2"), w.session_of("3")), (Some("Dev 1"), Some("QA 1"), None));
        assert_eq!(w.refresh(), [], "one completion, one restart");
        w.rest("QA", true);
        assert_eq!(w.refresh(), [("QA".into(), None)]);
        // Created and completed between two refreshes: on record all the same.
        w.start("Dev", "Dev 2");
        assert_eq!(w.refresh(), []);
        w.put(4, "quick", "completed", Some("Dev-ab12"));
        w.rest("Dev", true);
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        assert_eq!(w.session_of("4"), Some("Dev 2"));
    }

    #[test]
    fn a_restart_books_what_the_old_session_used_last() {
        use crate::ledger::tests::{Records, result};
        let (mut w, records) = (World::new("restart-usage"), Records::new("restart-usage"));
        let (mut ledger, team, key) = (records.ledger(), w.store.teams[0].clone(), ("T".to_string(), "Gone".to_string()));
        // No member of the team any more, so no process is started in its place.
        let mut running = Running::from([(key.clone(), Agent::fake(60, "Gone-ab12"))]);
        w.refresh();
        ledger.collect(&w.store.teams, &running);
        ledger.refresh(&w.store.teams, 0, &w.board, &running, std::time::Instant::now(), |_| true);
        running[&key].replay(Some(&result("g1", 0.25, 0.25)));
        let restart = Restart { team: "T".into(), agent: "Gone".into(), ..Restart::default() };
        restart_seat(&team, restart, None, &mut running, &mut HashMap::new(), &mut ledger);
        assert!(running.is_empty());
        assert!((ledger.book(&team).unwrap().runs[0].total().cost_usd - 0.25).abs() < 1e-9);
    }

    #[test]
    fn one_reopening_resumes_the_session_once() {
        let mut w = World::new("reopened");
        w.dev_completed_one();
        // Busy with something else: it goes back once at rest.
        w.rest("Dev", false);
        w.put(1, "one", "pending", Some("Dev-ab12"));
        assert_eq!(w.refresh(), []);
        assert_eq!(w.refresh(), []);
        w.rest("Dev", true);
        assert_eq!(w.refresh(), back_on_dev_1());
        // The same reopening seen again, before and after the restart, and the task changing while it is open.
        assert_eq!(w.refresh(), []);
        w.start("Dev", "Dev 1");
        w.rest("Dev", true);
        for status in ["pending", "in_progress", "pending"] {
            w.put(1, "one", status, Some("Dev-ab12"));
            assert_eq!(w.refresh(), [], "{status}");
        }
        // Completed again: a new session, and the next reopening counts again.
        w.put(1, "one", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        w.start("Dev", "Dev 3");
        w.rest("Dev", true);
        w.put(1, "one", "pending", None);
        assert_eq!(w.refresh(), back_on_dev_1());
    }

    #[test]
    fn a_reopening_that_no_longer_applies_resumes_nothing() {
        // While Dev is busy, the task is completed again, given to QA, deleted, or replaced by another.
        let changes: [&dyn Fn(&World); 4] = [
            &|w| w.put(1, "one", "completed", Some("QA-ab12")),
            &|w| w.put(1, "one", "in_progress", Some("QA-ab12")),
            &|w| w.delete(1),
            &|w| w.put(1, "another", "pending", None),
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut w = World::new(&format!("obsolete-{i}"));
            w.dev_completed_one();
            w.rest("Dev", false);
            w.put(1, "one", "pending", None);
            assert_eq!(w.refresh(), []);
            change(&w);
            assert_eq!(w.refresh(), []);
            w.rest("Dev", true);
            assert_eq!(w.refresh(), [], "change {i}");
        }
        // Reopened for the lead, which completes it itself: Dev's session is no longer the one that did.
        let mut w = World::new("by-the-lead");
        w.dev_completed_one();
        for (status, owner) in [("pending", Some("T-lead-ab12")), ("completed", Some("T-lead-ab12")), ("pending", None)] {
            w.put(1, "one", status, owner);
            assert_eq!(w.refresh(), [], "{status}");
        }
        // Dev never left the session: no restart, though it completed another task there too.
        let mut w = World::new("same-session");
        w.put(1, "one", "completed", Some("Dev-ab12"));
        w.put(2, "two", "in_progress", Some("Dev-ab12"));
        w.refresh();
        w.put(2, "two", "completed", Some("Dev-ab12"));
        w.put(3, "three", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), []);
        w.put(2, "two", "pending", Some("Dev-ab12"));
        w.rest("Dev", true);
        assert_eq!(w.refresh(), []);
        assert_eq!(w.refresh(), []);
    }

    #[test]
    fn a_reused_id_never_resumes_the_earlier_tasks_session() {
        // Cleared in the app: even a task with the same id and subject is a new one.
        let mut w = World::new("reused-clear");
        w.dev_completed_one();
        assert!(w.clear().is_empty());
        assert_eq!(w.remembered(), 0);
        w.put(1, "one", "completed", None);
        assert_eq!(w.refresh(), []);
        w.put(1, "one", "pending", None);
        assert_eq!(w.refresh(), []);

        // Only partly cleared: the same for the tasks that are gone, before anything is read again. Those that remain
        // are still themselves.
        let mut w = World::new("reused-partly");
        w.dev_completed_one();
        w.put(2, "two", "in_progress", Some("Dev-ab12"));
        w.refresh();
        w.put(2, "two", "completed", Some("Dev-ab12"));
        w.refresh();
        assert_eq!(w.remembered(), 2);
        w.delete(2);
        let stuck = w.lists.dir(&w.store.teams[0]).join("2.json");
        std::fs::create_dir(&stuck).unwrap();
        assert_eq!(w.clear(), ["2"]);
        assert_eq!(w.remembered(), 1);
        std::fs::remove_dir(&stuck).unwrap();
        w.start("Dev", "Dev 3");
        w.rest("Dev", true);
        w.put(1, "one", "pending", None);
        w.put(2, "two", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), []);
        w.put(2, "two", "pending", None);
        assert_eq!(w.refresh(), [("Dev".into(), Some("Dev 2".into()))]);

        // Reused while the list is stale: the completion counts for the task that is there in the end.
        let mut w = World::new("reused-stale");
        assert_eq!(w.refresh(), []);
        w.lists.write(&w.store.teams[0], 3, "{");
        for (subject, owner) in [("one", "Dev-ab12"), ("other", "QA-ab12")] {
            w.put(1, subject, "completed", Some(owner));
            assert_eq!(w.refresh(), []);
        }
        w.delete(3);
        assert_eq!(w.refresh(), []);
        assert_eq!(w.session_of("1"), Some("QA 1"));

        // Completed while the list was stale, then partly cleared: gone all the same.
        let mut w = World::new("reused-stale-clear");
        w.put(1, "one", "in_progress", Some("Dev-ab12"));
        assert_eq!(w.refresh(), []);
        w.put(1, "one", "completed", Some("Dev-ab12"));
        let stuck = w.lists.dir(&w.store.teams[0]).join("2.json");
        std::fs::create_dir(&stuck).unwrap();
        assert_eq!(w.refresh(), []);
        assert_eq!(w.clear(), ["2"]);
        std::fs::remove_dir(&stuck).unwrap();
        w.put(1, "one", "completed", Some("QA-ab12"));
        assert_eq!(w.refresh(), []);
        assert_eq!(w.session_of("1"), Some("QA 1"));

        // Deleted by something else, with a refresh in between or not.
        for seen in [true, false] {
            let mut w = World::new(&format!("reused-outside-{seen}"));
            w.dev_completed_one();
            w.delete(1);
            if seen {
                assert_eq!(w.refresh(), []);
                assert_eq!(w.remembered(), 0);
            }
            for status in ["pending", "completed", "pending"] {
                w.put(1, "other", status, None);
                assert_eq!(w.refresh(), [], "{status}, seen: {seen}");
            }
        }
    }

    #[test]
    fn a_stale_list_defers_every_decision() {
        let mut w = World::new("stale");
        w.dev_completed_one();
        w.put(2, "two", "in_progress", Some("QA-ab12"));
        assert_eq!(w.refresh(), []);
        // Reopened, and completed by QA, while a file cannot be read.
        w.put(1, "one", "pending", None);
        w.put(2, "two", "completed", Some("QA-ab12"));
        w.rest("QA", true);
        w.lists.write(&w.store.teams[0], 3, "{");
        assert_eq!(w.refresh(), []);
        assert_eq!((w.session_of("1"), w.session_of("2")), (Some("Dev 1"), None));
        w.delete(3);
        assert_eq!(w.refresh(), [back_on_dev_1(), vec![("QA".into(), None)]].concat());
        assert_eq!(w.session_of("2"), Some("QA 1"));

        // QA is put on another session before the list is whole again. If that was before anybody saw the task
        // completed, which session did it is not known, so none is resumed.
        for (seen, session) in [(true, Some("QA 2")), (false, None)] {
            w.start("QA", "QA 2");
            w.put(4, "four", "in_progress", Some("QA-ab12"));
            w.refresh();
            w.lists.write(&w.store.teams[0], 3, "{");
            w.put(4, "four", "completed", Some("QA-ab12"));
            if seen {
                w.refresh();
            }
            w.start("QA", "QA 1");
            w.rest("QA", true);
            w.refresh();
            w.delete(3);
            assert_eq!(w.refresh(), [], "QA 1 did not complete it");
            assert_eq!(w.session_of("4"), session);
        }
    }

    #[test]
    fn a_completion_on_a_stale_list_counts_for_the_process_that_did_it() {
        // Dev is restarted just before a file breaks, by the planner after a completion or for a reopened task, or by the
        // user while it is broken.
        for (case, session) in [("planner", "Dev 2"), ("reopened", "Dev 1"), ("user", "Dev 3")] {
            let mut w = World::new(&format!("stale-restart-{case}"));
            w.dev_completed_one();
            w.put(2, "two", "pending", None);
            let mut task = (2, "two");
            if case == "reopened" {
                task = (1, "one");
                w.put(1, "one", "pending", None);
                assert_eq!(w.refresh(), back_on_dev_1());
                w.start("Dev", "Dev 1");
            } else {
                w.put(4, "four", "completed", Some("Dev-ab12"));
                assert_eq!(w.refresh(), [("Dev".into(), None)]);
                w.start("Dev", session);
            }
            w.lists.write(&w.store.teams[0], 3, "{");
            assert_eq!(w.refresh(), []);
            if case == "user" {
                w.seats.clear();
                assert_eq!(w.refresh(), []);
                w.start("Dev", session);
                assert_eq!(w.refresh(), []);
            }
            w.put(task.0, task.1, "completed", Some("Dev-ab12"));
            w.rest("Dev", true);
            assert_eq!(w.refresh(), [], "{case}: deferred");
            w.delete(3);
            assert_eq!(w.refresh(), [("Dev".into(), None)], "{case}");
            assert_eq!(w.session_of(&task.0.to_string()), Some(session));
            assert_eq!(w.refresh(), [], "{case}: once");
        }
    }

    #[test]
    fn a_task_reopened_and_completed_again_on_a_stale_list_is_a_new_completion() {
        let mut w = World::new("stale-again");
        w.dev_completed_one();
        w.lists.write(&w.store.teams[0], 3, "{");
        for status in ["in_progress", "completed"] {
            w.put(1, "one", status, Some("Dev-ab12"));
            assert_eq!(w.refresh(), []);
        }
        assert_eq!(w.session_of("1"), Some("Dev 1"));
        w.delete(3);
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        assert_eq!(w.session_of("1"), Some("Dev 2"));
    }

    #[test]
    fn tasks_reopened_together_each_get_their_session_back_in_turn() {
        let mut w = World::new("reopened-two");
        w.dev_completed_one();
        w.put(2, "two", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        w.start("Dev", "Dev 3");
        w.rest("Dev", true);
        // Both in one turn of the lead.
        w.put(1, "one", "pending", None);
        w.put(2, "two", "pending", None);
        assert_eq!(w.refresh(), back_on_dev_1());
        w.start("Dev", "Dev 1");
        w.rest("Dev", true);
        // It waits for an answer on the first task: not the time to take it off that task.
        w.put(1, "one", "in_progress", Some("Dev-ab12"));
        assert_eq!(w.refresh(), []);
        assert_eq!(w.refresh(), []);
        w.put(1, "one", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), [("Dev".into(), Some("Dev 2".into()))]);
        w.start("Dev", "Dev 2");
        w.rest("Dev", true);
        assert_eq!(w.refresh(), []);
        w.put(2, "two", "completed", Some("Dev-ab12"));
        assert_eq!(w.refresh(), [("Dev".into(), None)]);
        assert_eq!((w.session_of("1"), w.session_of("2")), (Some("Dev 1"), Some("Dev 2")));

        // The first is handed to QA: the second no longer waits for it.
        w.start("Dev", "Dev 4");
        w.rest("Dev", true);
        w.put(1, "one", "pending", None);
        w.put(2, "two", "pending", None);
        assert_eq!(w.refresh(), back_on_dev_1());
        w.start("Dev", "Dev 1");
        w.rest("Dev", true);
        w.put(1, "one", "pending", Some("QA-ab12"));
        assert_eq!(w.refresh(), [("Dev".into(), Some("Dev 2".into()))]);
    }

    #[test]
    fn adaptive_keeps_the_session_for_related_work_and_starts_over_for_the_rest() {
        let mut w = World::with("adaptive", Adaptive);
        // A session that has done nothing yet is as good as a new one, and a completion alone restarts nothing.
        assert_eq!(w.done(1), [""; 0]);
        // A follow-up, however the link is written, and the same task again.
        for (id, follows) in [(2, serde_json::json!("1")), (3, serde_json::json!("#2")), (4, serde_json::json!(1))] {
            w.task(id, "pending", serde_json::json!({ "metadata": { "follows": follows } }));
            assert_eq!(w.step(), [""; 0], "{id}");
            assert_eq!(w.done(id), [""; 0]);
        }
        w.task(1, "pending", NONE);
        assert_eq!((w.step(), w.done(1)), (vec![], vec![]));
        assert_eq!(w.dev_on(), ("Dev 1".into(), false));
        // Work that nothing links to it, once it can start.
        w.lists.put(&w.store.teams[0], 9, "first", "pending", Some("QA-ab12"));
        w.task(5, "pending", serde_json::json!({ "blockedBy": ["9"] }));
        assert_eq!(w.step(), [""; 0]);
        w.lists.put(&w.store.teams[0], 9, "first", "completed", Some("QA-ab12"));
        let restarts = w.decide();
        assert_eq!((restarts[0].why.as_str(), &restarts[0].resume), ("Adaptive: task #5 is not a follow-up of earlier work, new session", &None));
        assert!(restarts[0].prompt.as_ref().unwrap().contains("Your next task is #5. This is a new session"));
        w.carry_out(&restarts[0]);
        assert_eq!((w.step(), w.done(5)), (vec![], vec![]));
        // Back to where the earlier work is, and told of what else waits.
        w.task(3, "pending", NONE);
        w.task(6, "pending", serde_json::json!({ "metadata": { "follows": "5" } }));
        let restarts = w.decide();
        assert_eq!(restarts[0].why, "Adaptive: task #3 reopened, back on the session that completed it");
        assert!(restarts[0].prompt.as_ref().unwrap().ends_with("Also waiting for you: #6. Finish #3 and end your turn first: the app then picks the session for the next one."));
        let fifth = w.dev_on().0;
        w.carry_out(&restarts[0]);
        assert_eq!(w.dev_on().0, "Dev 1");
        assert_eq!(w.done(3), ["Adaptive: task #6 follows task #5, back on the session that completed that one"]);
        assert_eq!(w.dev_on().0, fifth);
    }

    #[test]
    fn only_the_agent_that_did_the_work_gets_its_context() {
        // Dev has done task 1. QA gets it, or what follows it.
        for (case, task) in [("reopened", 1), ("follow-up", 2)] {
            let mut w = World::with(&format!("reassigned-{case}"), Adaptive);
            assert_eq!(w.done(1), [""; 0]);
            w.put(7, "of QA", "completed", Some("QA-ab12"));
            w.step();
            w.rest("QA", true);
            w.task(task, "pending", serde_json::json!({ "owner": "QA-ab12", "metadata": { "follows": "1" } }));
            let restarts = w.decide();
            assert_eq!((restarts.len(), restarts[0].agent.as_str(), &restarts[0].resume), (1, "QA", &None), "{case}");
            assert_eq!(restarts[0].why, format!("Adaptive: task #{task} is not a follow-up of earlier work, new session"));
        }
    }

    #[test]
    fn adaptive_leaves_a_full_session_and_takes_no_started_task_away() {
        // Reopened by the lead as in progress: Dev, at rest elsewhere, did not start it there.
        let mut w = World::with("put-in-progress", Adaptive);
        w.done(1);
        w.task(2, "pending", NONE);
        assert_eq!(w.step().len(), 1);
        w.done(2);
        w.task(1, "in_progress", NONE);
        assert_eq!(w.step(), ["Adaptive: task #1 reopened, back on the session that completed it"]);
        let mut w = World::with("full", Adaptive);
        w.task(1, "in_progress", NONE);
        assert_eq!(w.step(), [""; 0]);
        w.dev().context = Some(150_000);
        // In the middle of it, with other work waiting: neither the limit nor that work moves it.
        w.task(2, "pending", NONE);
        assert_eq!(w.step(), [""; 0]);
        w.task(2, "completed", serde_json::json!({ "owner": "QA-ab12" }));
        assert_eq!(w.done(1), [""; 0]);
        // Reopened, its own session is too full.
        w.task(1, "pending", NONE);
        w.rest("Dev", false);
        assert_eq!(w.step(), [""; 0], "in a turn");
        w.rest("Dev", true);
        assert_eq!(w.step(), ["Adaptive: task #1 needs a new session, that of task #1 holds 150000 tokens, with the limit at 150000"]);
        // One token less, or not known: it stays.
        for context in [Some(149_999), None] {
            let mut w = World::with("not-full", Adaptive);
            w.dev().context = context;
            assert_eq!(w.done(1), [""; 0]);
            w.task(1, "pending", NONE);
            assert_eq!(w.step(), [""; 0], "{context:?}");
        }
    }

    #[test]
    fn persistent_restarts_nothing_and_offers_the_session_of_a_reopened_task() {
        let mut w = World::with("persistent", Persistent);
        let key = ("T".to_string(), "Dev".to_string());
        assert_eq!((w.done(1), w.done(2)), (vec![], vec![]));
        w.task(1, "pending", NONE);
        assert_eq!(w.step(), [""; 0]);
        assert!(w.planner.offers(&key).is_empty(), "it is on that session");
        // On another one since.
        w.planner.chosen(&key, None);
        w.carry_out(&Restart { agent: "Dev".into(), ..Restart::default() });
        assert_eq!(w.step(), [""; 0]);
        let offer = Offer { task: "1".into(), session: "Dev 1".into(), raised: false };
        assert_eq!(w.planner.offers(&key), std::slice::from_ref(&offer));
        // Taken: it is on that session, and nothing is offered any more.
        w.planner.chosen(&key, Some("1"));
        let restart = take_offer(&w.store.teams[0], "Dev", &offer);
        assert!(restart.resume.as_deref() == Some("Dev 1") && restart.prompt.as_ref().unwrap().contains("Task #1, which you completed in this session"));
        w.carry_out(&restart);
        assert_eq!(w.step(), [""; 0]);
        assert!(w.planner.offers(&key).is_empty());
    }

    #[test]
    fn two_failures_in_a_row_move_a_task_to_the_stronger_model_once() {
        for policy in SessionPolicy::ALL {
            let mut w = World::with(&format!("escalate-{}", policy.label()), policy);
            let fresh = |on: &str| if policy == Fresh { vec![format!("Fresh: task completed, new session for the next task{on}")] } else { vec![] };
            assert_eq!(w.done(1), fresh(""));
            let first = w.fails(1);
            assert_eq!(first, if policy == Fresh { vec!["Fresh: task #1 reopened, back on the session that completed it"] } else { vec![] });
            assert_eq!(w.done(1), fresh(""));
            // One restart for the new session and the model together.
            let why = match policy {
                Fresh => "Fresh: task #1 reopened, back on the session that completed it, on opus instead of sonnet after 2 QA failures in a row",
                Persistent => "Persistent: task #1 goes on in this session, on opus instead of sonnet after 2 QA failures in a row",
                Adaptive => "Adaptive: task #1 failed QA 2 times in a row, new session, on opus instead of sonnet",
            };
            assert_eq!(w.fails(1), [why]);
            let (session, raised) = w.dev_on();
            assert!(raised && (session == "Dev 1") == (policy != Adaptive), "{policy:?}: {session}");
            let id = w.store.teams[0].id.clone();
            let raise = Raise { team: id, task: "1".into(), agent: "Dev".into(), from: "sonnet".into(), to: "opus".into(), failures: 2 };
            assert_eq!(std::mem::take(&mut w.planner.raises), [raise]);

            // The app starts again, and the team on new sessions: the task is still on the stronger model.
            (w.planner, w.board) = (Planner::default(), w.lists.board());
            w.store = serde_json::from_str(&serde_json::to_string(&w.store).unwrap()).unwrap();
            w.seats.clear();
            assert_eq!(w.decide(), []);
            let raised = w.planner.raised(&("T".into(), "Dev".into()));
            assert!(raised, "{policy:?}");
            w.carry_out(&Restart { agent: "Dev".into(), raised, ..Restart::default() });
            assert_eq!(w.step(), [""; 0], "{policy:?}");

            // Done: the next task gets the agent's own model back, at the latest when it comes.
            let mut whys = w.done(1);
            w.task(2, "pending", NONE);
            whys.extend(w.step());
            let back = match policy {
                Fresh => "Fresh: task completed, new session for the next task, back on sonnet",
                Persistent => "Persistent: same session, back on sonnet",
                Adaptive => "Adaptive: task #2 is not a follow-up of earlier work, new session, back on sonnet",
            };
            assert_eq!(whys, [back]);
            assert_eq!(w.done(2), fresh(""));
            // The first one again: on the stronger model as before, which is no second escalation.
            w.task(1, "pending", NONE);
            let whys = w.step();
            assert!(whys.len() == 1 && whys[0].ends_with(", on opus instead of sonnet after 2 QA failures in a row") && w.dev_on().1, "{policy:?}: {whys:?}");
            assert_eq!(w.planner.raises, []);
        }
    }

    #[test]
    fn a_failure_counts_once_for_each_completion_and_never_from_the_owner() {
        let mut w = World::with("counting", Persistent);
        let failures = |w: &World| w.store.checked.iter().find(|c| c.task.0 == "1").map_or(0, |c| c.failures);
        // Never completed: there is nothing to judge yet.
        w.task(1, "in_progress", NONE);
        w.verdict("QA", 1, false);
        assert_eq!((w.step(), failures(&w)), (vec![], 0));
        w.done(1);
        w.verdict("Dev", 1, false);
        w.step();
        assert_eq!(failures(&w), 0, "its own work");
        for _ in 0..2 {
            w.verdict("QA", 1, false);
            w.verdict("T-lead", 1, false);
            w.verdict("QA", 8, false);
            w.step();
            assert_eq!(failures(&w), 1, "the same completion");
        }
        w.fails(1);
        w.done(1);
        w.verdict("QA", 1, true);
        w.step();
        assert_eq!(failures(&w), 0);
        // Not in a row, so not two.
        assert_eq!(w.fails(1), [""; 0]);
        assert_eq!((failures(&w), w.dev_on().1), (1, false));
        // While the list cannot be read whole, a verdict waits.
        w.done(1);
        w.lists.write(&w.store.teams[0], 3, "{");
        w.verdict("QA", 1, false);
        w.step();
        assert_eq!(failures(&w), 1);
        w.delete(3);
        w.step();
        assert_eq!(failures(&w), 2);
        // Forgotten with the task.
        assert!(w.clear().is_empty() && w.store.checked.is_empty());
    }

    #[test]
    fn a_task_stays_where_the_stronger_model_is_none() {
        let on_default = |w: &mut World, to: &str| (w.store.teams[0].lead_model, w.store.teams[0].escalate_to) = (String::new(), to.into());
        // Its Claude Code lists Opus as the default.
        let cases: [(&str, &dyn Fn(&mut World), &str); 8] = [
            ("default", &|w| on_default(w, "opus"), "It already runs on claude-opus-5-6"),
            ("default-weaker", &|w| on_default(w, "sonnet"), "sonnet is weaker than claude-opus-5-6, which it runs on"),
            // The user's settings make it another one than listed.
            ("answered", &|w| (on_default(w, "haiku"), w.dev().model = "claude-sonnet-5-6".into()).1, "haiku is weaker than claude-sonnet-5-6, which it runs on"),
            ("lead", &|w| (on_default(w, "opus"), w.store.teams[0].lead_model = "opus".into()).1, "It already runs on opus"),
            ("pin", &|w| w.store.teams[0].members[0].model = "sonnet".into(), "Dev has a model of its own, sonnet"),
            ("same", &|w| w.store.teams[0].lead_model = "claude-opus-5-6".into(), "It already runs on claude-opus-5-6"),
            ("weaker", &|w| w.store.teams[0].escalate_to = "haiku".into(), "haiku is weaker than sonnet, which it runs on"),
            ("unknown", &|w| w.store.teams[0].escalate_to = "fable".into(), "The installed Claude Code does not offer fable"),
        ];
        for (policy, (case, set, why)) in [Persistent, Fresh].into_iter().flat_map(|p| cases.iter().map(move |c| (p, c))) {
            let mut w = World::with(&format!("no-step-up-{case}-{}", policy.label()), policy);
            set(&mut w);
            w.planner.offered.insert("T".into(), models::listed(&models::tests::answer()).unwrap());
            for _ in 0..3 {
                w.done(1);
                let whys = w.fails(1);
                assert!(policy == Fresh || whys.is_empty(), "{case}: {whys:?}");
                assert!(!w.dev_on().1, "{case}: {whys:?}");
            }
            let notes = &w.planner.notes;
            assert!(notes.len() == 1 && notes[0].1.contains(why) && notes[0].1.starts_with("Task #1 failed QA 2 times in a row"), "{case}: {notes:?}");
            assert!(w.planner.raises.is_empty() && !w.planner.raised(&("T".into(), "Dev".into())));
        }
        // Off: nothing is said either.
        let mut w = World::with("no-step-up-off", Persistent);
        w.store.teams[0].escalate_to.clear();
        for _ in 0..2 {
            w.done(1);
            assert_eq!(w.fails(1), [""; 0]);
        }
        assert!(w.planner.notes.is_empty());
    }

    #[test]
    fn a_default_model_is_the_one_it_answered_on() {
        // Dev has no model set and answers on Sonnet, also when the list says that the default is Opus.
        for listed in [true, false] {
            let mut w = World::with(&format!("default-{listed}"), Fresh);
            w.store.teams[0].lead_model.clear();
            if listed {
                w.planner.offered.insert("T".into(), models::listed(&models::tests::answer()).unwrap());
            }
            w.dev().model = "claude-sonnet-5-6".into();
            w.done(1);
            w.fails(1);
            w.done(1);
            // On a session that has not answered yet.
            assert_eq!(w.dev().model, "");
            assert_eq!(w.fails(1), ["Fresh: task #1 reopened, back on the session that completed it, on opus instead of claude-sonnet-5-6 after 2 QA failures in a row"]);
            assert_eq!(w.planner.raises[0].from, "claude-sonnet-5-6");
            assert_eq!(w.done(1), ["Fresh: task completed, new session for the next task, back on claude-sonnet-5-6"]);
        }
        // Not known yet: it moves once it is.
        let mut w = World::with("default-unknown", Persistent);
        w.store.teams[0].lead_model.clear();
        for _ in 0..2 {
            w.done(1);
            assert_eq!(w.fails(1), [""; 0]);
        }
        assert!(w.planner.raises.is_empty() && w.planner.notes.is_empty());
        w.dev().model = "claude-sonnet-5-6".into();
        assert_eq!(w.step(), ["Persistent: task #1 goes on in this session, on opus instead of claude-sonnet-5-6 after 2 QA failures in a row"]);
        // After an app restart the list alone does not take a task back from the stronger model.
        (w.planner, w.board) = (Planner::default(), w.lists.board());
        w.seats.clear();
        w.decide();
        let raised = w.planner.raised(&("T".into(), "Dev".into()));
        w.planner.offered.insert("T".into(), models::listed(&models::tests::answer()).unwrap());
        w.carry_out(&Restart { agent: "Dev".into(), raised, ..Restart::default() });
        assert_eq!((w.step(), w.dev_on().1), (vec![], true));
    }

    #[test]
    fn a_task_that_only_waits_holds_nothing_back() {
        // Dev is on a new session with the earlier or later task #`waits` to do. #3, which it completed on "Dev 1", is reopened.
        for waits in [2, 5] {
            let mut w = World::with(&format!("backlog-reopened-{waits}"), Adaptive);
            w.done(3);
            w.carry_out(&Restart { agent: "Dev".into(), ..Restart::default() });
            w.task(waits, "pending", NONE);
            assert_eq!(w.step(), [""; 0]);
            w.task(3, "pending", NONE);
            assert_eq!(w.step(), ["Adaptive: task #3 reopened, back on the session that completed it"], "{waits}");
            assert_eq!(w.dev_on().0, "Dev 1");
            // The other one has nothing to do with it.
            assert_eq!(w.done(3), [format!("Adaptive: task #{waits} is not a follow-up of earlier work, new session")]);
        }
        // Both wait, and the lead hands over the second one first.
        let mut w = World::with("backlog-unrelated", Adaptive);
        w.task(1, "pending", NONE);
        w.task(2, "pending", NONE);
        assert_eq!(w.step(), [""; 0]);
        assert_eq!(w.done(2), ["Adaptive: task #1 is not a follow-up of earlier work, new session"]);
        // It fails QA while Dev has the first one, and moves up after that.
        w.verdict("QA", 2, false);
        w.task(2, "pending", NONE);
        assert_eq!(w.step(), [""; 0]);
        assert_eq!(w.done(1), ["Adaptive: task #2 reopened, back on the session that completed it"]);
        w.task(4, "pending", NONE);
        w.verdict("QA", 2, false);
        assert_eq!(w.done(2), ["Adaptive: task #4 is not a follow-up of earlier work, new session"]);
        w.done(4);
        w.verdict("QA", 2, false);
        w.task(2, "pending", NONE);
        assert_eq!(w.step(), ["Adaptive: task #2 failed QA 2 times in a row, new session, on opus instead of sonnet"]);
        assert_eq!(w.planner.raises.len(), 1);
    }

    #[test]
    fn started_again_on_its_session_an_agent_stays_with_the_policy() {
        use crate::ledger::tests::Records;
        // #3 is reopened after its second QA failure, or simply reopened while Dev is on another session.
        for (again, failed) in [(true, true), (true, false), (false, true), (false, false)] {
            let test = format!("again-{again}-{failed}");
            let (mut w, records) = (World::with(&test, Adaptive), Records::new(&test));
            w.done(3);
            if failed {
                w.fails(3);
                w.done(3);
                w.verdict("QA", 3, false);
            } else {
                w.task(4, "pending", NONE);
                assert_eq!(w.step().len(), 1);
                w.done(4);
            }
            // Dev's process has stopped.
            w.dev().at_rest = false;
            w.task(3, "pending", NONE);
            assert_eq!(w.step(), [""; 0]);
            let (session, raised) = (w.dev_on().0, w.planner.raised(&("T".into(), "Dev".into())));
            let running = &mut Running::from([(("T".to_string(), "Dev".to_string()), Agent::failed("Dev", Some(session.clone())))]);
            let restart = || Restart { team: "T".into(), agent: "Dev".into(), resume: again.then(|| session.clone()), raised, ..Restart::default() };
            let mut team = w.store.teams[0].clone();
            team.directory = w.lists.dir(&team).join("missing").display().to_string();
            // What it recorded last is not lost with it. About its own work, so nothing comes of it.
            for event in [
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"TaskUpdate","input":{"taskId":"3","metadata":{"qa":"fail"}}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Updated task #3 metadata"}]}}"#,
            ] {
                running.values().for_each(|a| a.replay(Some(event)));
            }
            restart_by_hand(&team, restart(), None, running, &mut HashMap::new(), &mut w.planner, &mut records.ledger());
            assert_eq!(w.planner.verdicts, [("T".to_string(), "Dev".to_string(), Verdict { task: "3".into(), pass: false })]);
            w.carry_out(&restart());
            let whys: &[&str] = match (again, failed) {
                (true, true) => &["Adaptive: task #3 failed QA 2 times in a row, new session"],
                (true, false) => &["Adaptive: task #3 reopened, back on the session that completed it"],
                (false, _) => &[],
            };
            assert_eq!(w.step(), whys, "{test}");
        }
    }

    #[test]
    fn a_session_the_user_chose_is_not_undone() {
        let key = ("T".to_string(), "Dev".to_string());
        // Reopened after two failures, or simply reopened, and then a new session by hand.
        for failures in [0, 2] {
            let mut w = World::with(&format!("chosen-{failures}"), Adaptive);
            w.done(1);
            for _ in 0..failures {
                w.fails(1);
                w.done(1);
            }
            w.dev().at_rest = false;
            w.task(1, "pending", NONE);
            w.step();
            let raised = w.planner.raised(&key);
            w.planner.chosen(&key, None);
            w.carry_out(&Restart { agent: "Dev".into(), raised, ..Restart::default() });
            assert_eq!(w.step(), [""; 0], "{failures}");
            // What comes after is up to the policy again.
            w.done(1);
            w.task(2, "pending", NONE);
            assert_eq!(w.step().len(), 1, "{failures}");
        }
    }

    #[test]
    fn whatever_an_agent_is_in_the_middle_of_holds_its_restart_back() {
        use serde_json::json;
        let use_tool = |block: serde_json::Value| json!({ "type": "assistant", "session_id": "Dev 1", "message": { "model": "claude-sonnet-5-6", "usage": { "input_tokens": 5 }, "content": [block] } });
        let result = json!({ "type": "result", "subtype": "success", "session_id": "Dev 1" });
        let cases = [
            ("a turn", vec![json!({ "type": "command_lifecycle", "state": "started" })], vec![result.clone()]),
            ("background work", vec![json!({ "type": "system", "subtype": "task_started", "task_id": "b1" })], vec![json!({ "type": "system", "subtype": "task_notification", "task_id": "b1" })]),
            ("a question", vec![json!({ "type": "control_request", "request_id": "q1", "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": { "questions": [] } } })], vec![json!({ "type": "control_cancel_request", "request_id": "q1" })]),
            ("a retry", vec![json!({ "type": "result", "is_error": true, "result": "API Error: Connection error." })], vec![json!({ "type": "command_lifecycle", "state": "started" }), result.clone()]),
            ("a message", vec![use_tool(json!({ "type": "tool_use", "id": "m1", "name": "SendMessage", "input": { "to": "QA", "message": "Please test" } }))], vec![result]),
        ];
        for policy in [Fresh, Adaptive] {
            for (what, begin, end) in &cases {
                let mut w = World::with(&format!("busy-{}-{what}", policy.label()), policy);
                let running = Running::from([(("T".to_string(), "Dev".to_string()), Agent::fake(70, "Dev-ab12"))]);
                let say = |events: &[serde_json::Value]| events.iter().for_each(|e| running.values().for_each(|a| a.replay(Some(&e.to_string()))));
                w.seats = seats(&running);
                assert_eq!(w.decide(), []);
                say(&[use_tool(json!({ "type": "text", "text": "Hello" }))]);
                w.seats = seats(&running);
                w.task(1, "in_progress", NONE);
                assert_eq!(w.decide(), []);
                w.task(1, "completed", NONE);
                w.task(2, "pending", NONE);
                say(begin);
                w.seats = seats(&running);
                assert_eq!(w.decide(), [], "{policy:?}, {what}");
                say(end);
                // What became of its message is still to be passed on.
                running.values().for_each(|a| drop(a.take_outbox()));
                w.seats = seats(&running);
                assert_eq!(w.decide().len(), 1, "{policy:?}, after {what}");
            }
        }
    }

    #[test]
    fn an_agent_that_does_not_start_keeps_its_chat_and_can_be_started_again() {
        use crate::ledger::tests::{Records, result};
        let (mut w, records) = (World::new("no-start"), Records::new("no-start"));
        let (mut ledger, key) = (records.ledger(), ("T".to_string(), "Dev".to_string()));
        // No process can be started in a folder that is not there.
        w.store.teams[0].directory = w.lists.dir(&w.store.teams[0]).join("missing").display().to_string();
        let team = w.store.teams[0].clone();
        let mut running = Running::from([(key.clone(), Agent::fake(60, "Dev-ab12"))]);
        running[&key].preload(Log::from_iter([Entry::User("Hello".into())]));
        w.refresh();
        ledger.collect(&w.store.teams, &running);
        ledger.refresh(&w.store.teams, 0, &w.board, &running, std::time::Instant::now(), |_| true);
        running[&key].replay(Some(&result("d1", 0.25, 0.25)));
        for resume in [Some("d1".to_string()), None] {
            let restart = Restart { team: "T".into(), agent: "Dev".into(), resume: resume.clone(), raised: true, why: "Why".into(), task: Some("1".into()), prompt: Some("Do #1".into()) };
            restart_seat(&team, restart, None, &mut running, &mut HashMap::new(), &mut ledger);
            let dev = &running[&key];
            assert!(dev.status() == Status::Exited && dev.raised && dev.given == Some(("1".into(), "Do #1".into())));
            assert_eq!(dev.conversation(), resume);
        }
        let chat = running[&key].log(|log| log.iter().cloned().collect::<Vec<_>>());
        assert!(chat.len() == 5 && chat[0] == Entry::User("Hello".into()) && chat[3] == Entry::Tool("Why".into()), "{chat:?}");
        assert!(matches!(&chat[4], Entry::Error(e) if e.starts_with("Dev could not be started: ")), "{chat:?}");
        assert_ne!(seats(&running)[&key].pid, 60);
        assert!((ledger.book(&team).unwrap().runs[0].total().cost_usd - 0.25).abs() < 1e-9);
    }

    #[test]
    fn a_resumed_session_is_told_which_reopened_tasks_wait() {
        assert!(!reopened_prompt("1", &[]).contains("Also reopened"));
        assert!(reopened_prompt("1", &["2".into(), "5".into()]).contains("Also reopened: #2, #5. Finish #1"));
    }

    #[test]
    fn reopening_a_task_resumes_the_session_that_completed_it() {
        let w = World::new("target");
        let past = |agent: &str, id: &str| PastSession { team: "T".into(), agent: agent.into(), id: id.into(), started_at: 0, preview: String::new(), completed: Vec::new() };
        let task = |id: &str, owner: Option<&str>| -> Task {
            serde_json::from_value(serde_json::json!({ "id": id, "subject": "s", "status": "pending", "owner": owner })).unwrap()
        };
        let mut store = Store { history: vec![past("Dev", "d1"), past("Dev", "d2"), past("QA", "q1"), past("Gone", "g1")], ..Store::default() };
        store.record_task("T", Some("d1"), &task("1", None));
        store.record_task("T", Some("q1"), &task("2", None));
        store.record_task("T", Some("g1"), &task("4", None));
        let pick = |t| resume_target(&store, &w.store.teams[0], &t);
        assert_eq!(pick(task("1", Some("Dev"))), Some(("Dev".into(), "d1".into())));
        assert_eq!(pick(task("1", None)), Some(("Dev".into(), "d1".into())));
        assert_eq!(pick(task("2", Some("QA"))), Some(("QA".into(), "q1".into())));
        // Handed to someone else, never completed by a recorded session, or by an agent no longer on the team.
        assert_eq!(pick(task("1", Some("QA"))), None);
        assert_eq!(pick(task("3", Some("Dev"))), None);
        assert_eq!(pick(task("4", None)), None);
    }

    /// splitmix64: the same sequences at every run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % n as u64) as usize
        }

        fn pick<T: Clone>(&mut self, of: &[T]) -> Option<T> {
            (!of.is_empty()).then(|| of[self.below(of.len())].clone())
        }
    }

    /// A task as it really is, whatever the planner believes: `uid` tells apart two tasks that had the same id.
    #[derive(Clone)]
    struct Real {
        uid: usize,
        subject: String,
        status: &'static str,
        owner: Option<&'static str>,
        /// The id of the task it is linked to.
        follows: Option<u32>,
    }

    /// What really happened in one scripted sequence.
    #[derive(Default)]
    struct Truth {
        tasks: std::collections::BTreeMap<u32, Real>,
        next_id: u32,
        uids: usize,
        sessions: usize,
        /// The (uid, agent, session) of every completion.
        completed: HashSet<(usize, String, String)>,
        reopened: HashMap<usize, usize>,
        resumed: HashMap<usize, usize>,
        /// The (id, subject) of the tasks that existed since the last whole read. A new task that takes one is the same
        /// task to anybody who only sees the files.
        taken: HashSet<(u32, String)>,
        /// Files that cannot be parsed now, until they are written again.
        broken: HashSet<u32>,
        /// The QA failures of each task in a row, by uid. More than the planner may count: it need not see each completion.
        failed: HashMap<usize, u32>,
        /// The (uid, subject) of the tasks moved to the stronger model.
        raised: HashSet<(usize, String)>,
        /// The (agent, task id) of what each agent has begun in its session: it was restarted for it, or the task was put
        /// in progress, by itself or by others, which the list does not tell.
        begun: HashSet<(String, String)>,
    }

    impl Truth {
        fn write(&mut self, w: &World, rng: &mut Rng, id: u32) {
            let t = &self.tasks[&id];
            let owner = t.owner.map(|o| format!("{o}{}", ["-ab12", "-71d1", ""][rng.below(3)]));
            let metadata = t.follows.map(|id| serde_json::json!({ "follows": id.to_string() }));
            let task = serde_json::json!({ "id": id.to_string(), "subject": t.subject, "status": t.status, "owner": owner, "metadata": metadata });
            w.lists.write(&w.store.teams[0], id, &task.to_string());
            self.taken.insert((id, t.subject.clone()));
            self.broken.remove(&id);
        }

        fn subject(&self, rng: &mut Rng, id: u32) -> String {
            let free: Vec<String> = ["fix", "test", "review", "ship"].iter().map(|s| s.to_string()).filter(|s| !self.taken.contains(&(id, s.clone()))).collect();
            rng.pick(&free).unwrap_or_else(|| format!("task {}", self.uids))
        }

        fn ids(&self, which: impl Fn(&Real) -> bool) -> Vec<u32> {
            self.tasks.iter().filter(|(_, t)| which(t)).map(|(id, _)| *id).collect()
        }

        /// What agents do on their own: start a task, complete it, end the turn.
        fn agent_event(&mut self, w: &mut World, rng: &mut Rng) {
            let agent = ["Dev", "QA"][rng.below(2)];
            // Adaptive decides between two tasks, so there it mostly ends its turn with the task.
            let adaptive = w.store.teams[0].sessions == Adaptive;
            let Some(seat) = w.seats.get_mut(&("T".into(), agent.into())) else { return };
            match rng.below(3) {
                0 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status != "completed" && t.owner.is_none_or(|o| o == agent))) else { return };
                    seat.at_rest = false;
                    // The session's id comes with its first turn.
                    let session = seat.session.get_or_insert_with(|| {
                        self.sessions += 1;
                        format!("s{}", self.sessions)
                    });
                    let session = session.clone();
                    self.begun.insert((agent.into(), id.to_string()));
                    seat.conversation = Some(session.clone());
                    seat.context = [None, Some(20_000), Some(20_000), Some(200_000)][rng.below(4)];
                    let t = self.tasks.get_mut(&id).unwrap();
                    (t.status, t.owner) = ("in_progress", Some(agent));
                    // Sometimes done before anybody looked.
                    if rng.below(if adaptive { 2 } else { 4 }) == 0 {
                        t.status = "completed";
                        seat.at_rest = adaptive;
                        self.completed.insert((t.uid, agent.into(), session));
                    }
                    self.write(w, rng, id);
                }
                1 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status == "in_progress" && t.owner == Some(agent))) else { return };
                    let Some(session) = seat.session.clone().filter(|_| !seat.at_rest) else { return };
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.status = "completed";
                    seat.at_rest = adaptive;
                    self.completed.insert((t.uid, agent.into(), session));
                    self.write(w, rng, id);
                }
                _ => seat.at_rest = true,
            }
        }

        /// What the lead, the user or another program does.
        fn other_event(&mut self, w: &mut World, rng: &mut Rng, displayed: &mut usize) {
            match rng.below(24) {
                0..4 => {
                    self.next_id += 1;
                    self.uids += 1;
                    let (id, owner) = (self.next_id, [None, Some("Dev"), Some("QA"), Some("T-lead")][rng.below(4)]);
                    self.tasks.insert(id, Real { uid: self.uids, subject: self.subject(rng, id), status: "pending", owner, follows: None });
                    self.write(w, rng, id);
                }
                4..16 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status == "completed")) else { return };
                    if w.judged() {
                        let t = &self.tasks[&id];
                        // By the lead, for a task that is not its own.
                        if t.owner != Some("T-lead") && rng.below(4) > 0 {
                            let pass = rng.below(5) == 0;
                            w.verdict("T-lead", id, pass);
                            let failed = self.failed.entry(t.uid).or_default();
                            *failed = if pass { 0 } else { *failed + 1 };
                        }
                        let others = self.ids(|_| true);
                        self.tasks.get_mut(&id).unwrap().follows = rng.pick(&others).filter(|_| rng.below(3) == 0);
                    }
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.status = ["pending", "in_progress"][rng.below(2)];
                    if rng.below(3) == 0 {
                        t.owner = [None, Some("Dev"), Some("QA")][rng.below(3)];
                    }
                    if let Some(owner) = t.owner.filter(|_| t.status == "in_progress") {
                        self.begun.insert((owner.into(), id.to_string()));
                    }
                    *self.reopened.entry(t.uid).or_default() += 1;
                    self.write(w, rng, id);
                }
                16 => {
                    let Some(id) = rng.pick(&self.ids(|_| true)) else { return };
                    self.tasks.get_mut(&id).unwrap().subject = self.subject(rng, id);
                    self.write(w, rng, id);
                }
                17 => {
                    // One task or the whole list deleted behind the app's back; the ids may start over.
                    let ids = self.ids(|_| true);
                    let gone = if rng.below(2) == 0 { ids } else { rng.pick(&ids).into_iter().collect() };
                    for id in gone {
                        w.delete(id);
                        self.tasks.remove(&id);
                        self.broken.remove(&id);
                        w.planner.verdicts.retain(|(_, _, v)| v.task != id.to_string());
                    }
                    if self.tasks.is_empty() {
                        self.next_id = 0;
                    }
                }
                18 => {
                    if *displayed == 0 && w.board.can_clear(&w.store.teams[0]) {
                        assert!(w.clear().is_empty());
                        (self.tasks, self.taken, self.broken, self.next_id) = Default::default();
                    }
                }
                19 => {
                    let Some(id) = rng.pick(&self.ids(|_| true)) else { return };
                    w.lists.write(&w.store.teams[0], id, "{\"id\":");
                    self.broken.insert(id);
                }
                20 => {
                    // Reopened from the history, or by hand on a new session.
                    let agent = ["Dev", "QA"][rng.below(2)];
                    let past: Vec<String> = w.store.history.iter().filter(|h| h.agent == agent).map(|h| h.id.clone()).collect();
                    let session = rng.pick(&past).filter(|_| rng.below(2) == 0);
                    let key = ("T".to_string(), agent.to_string());
                    // Or started again where it was.
                    if session.is_none() || w.seats.get(&key).is_none_or(|s| s.conversation != session) {
                        w.planner.chosen(&key, None);
                    }
                    self.restart(w, agent, session, w.planner.raised(&key), true);
                }
                21 => {
                    // Stop team, or Start team.
                    if w.seats.is_empty() {
                        self.begun.clear();
                        for agent in ["T-lead", "Dev", "QA"] {
                            let raised = w.planner.raised(&("T".into(), agent.into()));
                            self.restart(w, agent, None, raised, true);
                        }
                    } else {
                        w.seats.clear();
                    }
                }
                22 => *displayed = 1 - *displayed,
                _ => {
                    for id in self.broken.clone() {
                        self.write(w, rng, id);
                    }
                }
            }
        }

        /// A restart by the planner. Unlike one by the user, it leaves behind what the agent had begun, on another session.
        fn carry_out(&mut self, w: &mut World, r: Restart, at_rest: bool) {
            let before = &w.seats[&("T".to_string(), r.agent.clone())].session;
            if r.resume.is_none() || r.resume != *before {
                self.begun.retain(|(agent, _)| *agent != r.agent);
            }
            self.begun.extend(r.task.map(|id| (r.agent.clone(), id)));
            self.restart(w, &r.agent, r.resume, r.raised, at_rest);
        }

        fn restart(&mut self, w: &mut World, agent: &str, session: Option<String>, raised: bool, at_rest: bool) {
            w.pids += 1;
            w.seats.insert(("T".into(), agent.into()), Seat { pid: w.pids, conversation: session.clone(), session, at_rest, raised, ..Seat::default() });
        }

        /// One refresh of the app, checking each restart against what really happened. Returns (resumed, new) sessions.
        fn refresh(&mut self, w: &mut World, rng: &mut Rng, displayed: usize) -> (usize, usize) {
            let scans = |w: &World| [0, 1].map(|i| w.lists.scans(&w.store.teams[i]));
            let before = scans(w);
            let mut seats = w.seats.clone();
            // The agents do not wait for the app.
            (0..rng.below(3)).for_each(|_| self.agent_event(w, rng));
            let real = self.tasks.clone();
            w.board.refresh(&w.store.teams, displayed, &seats, &HashMap::from([("T".into(), "ab12".into())]));
            if w.board.valid(&w.store.teams[0]).is_some() {
                self.taken = real.iter().map(|(id, t)| (*id, t.subject.clone())).collect();
            }
            (0..rng.below(3)).for_each(|_| self.agent_event(w, rng));
            w.record_sessions();
            seats.iter_mut().for_each(|(k, s)| s.at_rest &= w.seats[k].at_rest);
            let restarts = w.planner.decide(&mut w.store, &w.board, &seats);
            let after = scans(w);
            assert!((0..2).all(|i| after[i] - before[i] <= 1), "{before:?} {after:?}");
            assert_eq!(after[displayed] - before[displayed], 1);

            let team = w.store.teams[0].clone();
            for raise in std::mem::take(&mut w.planner.raises) {
                let t = &real[&raise.task.parse::<u32>().unwrap()];
                assert!(self.raised.insert((t.uid, t.subject.clone())), "#{} moved up twice", raise.task);
                assert!(self.failed.get(&t.uid).is_some_and(|n| *n >= QA_LIMIT), "#{} did not fail twice in a row", raise.task);
                assert!(raise.agent == "Dev" || team.members[1].model.is_empty(), "a pin was moved");
            }
            let mut restarted = HashSet::new();
            let mut counts = (0, 0);
            for r in restarts {
                assert!(restarted.insert(r.agent.clone()), "{} restarted twice", r.agent);
                let seat = &seats[&("T".to_string(), r.agent.clone())];
                assert!(seat.at_rest);
                let task = r.task.as_ref().map(|id| &real[&id.parse::<u32>().unwrap()]);
                let open = |t: &Real| t.status != "completed" && t.owner.is_none_or(|o| o == r.agent);
                assert!(task.is_none_or(open), "#{:?} is not {}'s to go on with", r.task, r.agent);
                let moved = r.raised != seat.raised;
                assert!(!r.raised || r.agent == "Dev" || team.members[1].model.is_empty(), "a pin is on the stronger model");
                match (&r.resume, team.sessions) {
                    // Another model on the same session is the one reason to resume that.
                    (Some(session), _) if seat.session.as_ref() == Some(session) => assert!(moved, "{}", r.why),
                    (_, Persistent) => assert!(moved && r.resume == seat.conversation, "{}", r.why),
                    (Some(session), policy) => {
                        let t = task.unwrap();
                        let followed = t.follows.and_then(|id| real.get(&id)).filter(|_| policy == Adaptive);
                        let did = |t: &Real| self.completed.contains(&(t.uid, r.agent.clone(), session.clone()));
                        assert!(did(t) || followed.is_some_and(did), "{} is wrong of {session}", r.why);
                        if policy == Fresh && team.escalate_to.is_empty() {
                            let resumed = self.resumed.entry(t.uid).or_default();
                            *resumed += 1;
                            assert!(*resumed <= self.reopened[&t.uid], "{}: more often than it was reopened", r.why);
                        }
                    }
                    (None, Adaptive) => assert!(moved || task.is_some(), "{}", r.why),
                    (None, Fresh) => assert!(moved || real.values().any(|t| t.status == "completed" && t.owner == Some(if r.agent == "Dev" { "Dev" } else { "QA" }))),
                }
                if r.resume.is_some() {
                    counts.0 += 1;
                } else {
                    counts.1 += 1;
                }
                let resumed = r.resume.is_some();
                self.carry_out(w, r, !resumed);
            }
            counts
        }

        /// Everybody comes to rest and nothing else happens: each event was good for one restart, and the agents are on
        /// the models they belong on.
        fn settle(&mut self, w: &mut World, displayed: usize) {
            for round in 0..2 {
                w.seats.values_mut().for_each(|s| s.at_rest = true);
                w.board.refresh(&w.store.teams, displayed, &w.seats, &HashMap::from([("T".into(), "ab12".into())]));
                w.record_sessions();
                let restarts = w.planner.decide(&mut w.store, &w.board, &w.seats.clone());
                assert!(round == 0 || restarts.is_empty(), "restarted again: {restarts:?}");
                for raise in std::mem::take(&mut w.planner.raises) {
                    let t = &self.tasks[&raise.task.parse::<u32>().unwrap()];
                    assert!(self.raised.insert((t.uid, t.subject.clone())), "#{} moved up twice", raise.task);
                }
                restarts.into_iter().for_each(|r| self.carry_out(w, r, true));
            }
            let team = &w.store.teams[0];
            let Some(list) = w.board.valid(team) else { return };
            for m in &team.members {
                let Some(seat) = w.seats.get(&(team.name.clone(), m.name.clone())) else { continue };
                let open: Vec<&Task> = list.tasks.iter().filter(|t| !t.done() && t.owner.as_deref().is_none_or(|o| o == m.name)).collect();
                let up = |t: &&Task| w.store.check(&team.name, t).is_some_and(|c| c.escalated);
                // Or already on it when the task failed, with another one to finish before it is that one's turn.
                let due = |t: &&Task| w.store.check(&team.name, t).is_some_and(|c| c.failures >= QA_LIMIT);
                // Adaptive changes the model with the next task only.
                assert!(!seat.raised || open.iter().any(|t| up(t) || due(t)) || team.sessions == Adaptive && open.iter().all(|t| t.owner.is_none()), "{} is on the stronger model for nothing", m.name);
                let own: Vec<&Task> = open.iter().copied().filter(|t| t.owner.is_some()).collect();
                if m.model.is_empty() && !own.is_empty() && own.iter().all(up) && own.len() == open.len() {
                    assert!(seat.raised, "{} is not on the stronger model", m.name);
                }
                if team.sessions == Adaptive {
                    self.is_where_its_next_task_belongs(w, m, seat, list);
                }
            }
        }

        /// With no task begun in its session, an agent at rest is not kept from the session of its
        /// earlier work, nor left in one of other work.
        fn is_where_its_next_task_belongs(&self, w: &World, m: &Member, seat: &Seat, list: &List) {
            let team = &w.store.teams[0];
            let Memory { kept, worked, .. } = &w.planner.memory[&(team.name.clone(), m.name.clone())];
            let open = open_tasks(&w.store, team, list, &m.name);
            let begun = |t: &Task| t.in_progress() || self.begun.contains(&(m.name.clone(), t.id.clone()));
            if open.is_empty() || open.iter().any(|t| begun(t) || kept.contains(&t.id)) {
                return;
            }
            let failed = |t: &Task| w.store.check(&team.name, t).is_some_and(|c| c.failures >= QA_LIMIT);
            let full = |session: &String| w.planner.contexts.get(session).is_some_and(|n| *n >= team.context_limit);
            let links = open.iter().filter(|t| !failed(t)).filter_map(|t| link(&w.store, team, list, &m.name, t)).filter(|l| !full(&l.session));
            let sessions: Vec<String> = links.map(|l| l.session).collect();
            // What it did in between two refreshes nobody knows.
            match seat.session.as_ref().filter(|_| *worked) {
                Some(on) => assert!(sessions.contains(on), "{} stays on {on} with {open:?} to do, linked to {sessions:?}", m.name),
                None => assert!(sessions.is_empty(), "{} does not go back to {sessions:?} for {open:?}", m.name),
            }
        }
    }

    /// Returns how many sessions were resumed, how many were new, and how many tasks moved to the stronger model.
    fn sequences(policy: SessionPolicy, escalate_to: &str) -> (usize, usize, usize) {
        let (mut resumed, mut new, mut raised) = (0, 0, 0);
        for seed in 0..1000 {
            let mut rng = Rng(seed);
            let mut w = World::new(&format!("sequences-{}-{escalate_to}", policy.label()));
            let team = &mut w.store.teams[0];
            (team.sessions, team.escalate_to, team.lead_model) = (policy, escalate_to.into(), "sonnet".into());
            if seed % 2 == 1 {
                team.members[1].model = "haiku".into();
            }
            w.lists.put(&w.store.teams[1], 1, "of the other team", "pending", None);
            w.seats.values_mut().for_each(|s| s.session = None);
            let (mut truth, mut displayed) = (Truth::default(), 0);
            for _ in 0..150 {
                match rng.below(10) {
                    0..4 => truth.agent_event(&mut w, &mut rng),
                    4..6 => truth.other_event(&mut w, &mut rng, &mut displayed),
                    _ => {
                        let (r, n) = truth.refresh(&mut w, &mut rng, displayed);
                        resumed += r;
                        new += n;
                        if w.judged() && rng.below(8) == 0 {
                            truth.settle(&mut w, displayed);
                        }
                    }
                }
            }
            raised += truth.raised.len();
        }
        (resumed, new, raised)
    }

    // One test for each, so that they run side by side.
    #[test]
    fn a_thousand_scripted_sequences_with_escalation() {
        let (resumed, new, raised) = sequences(Fresh, "opus");
        assert!(resumed > 500 && new > 1000 && raised > 100, "{resumed} resumed, {new} new sessions, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_persistent_sessions() {
        let (resumed, _, raised) = sequences(Persistent, "opus");
        assert!(resumed > 100 && raised > 100, "{resumed} resumed, {raised} moved up");
        assert_eq!(sequences(Persistent, ""), (0, 0, 0), "without escalation nothing restarts");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_adaptive_sessions() {
        let (resumed, new, raised) = sequences(Adaptive, "opus");
        assert!(resumed > 50 && new > 1000 && raised > 100, "{resumed} resumed, {new} new sessions, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_adaptive_sessions_and_no_escalation() {
        let (resumed, new, raised) = sequences(Adaptive, "");
        assert!(resumed > 50 && new > 1000 && raised == 0, "{resumed} resumed, {new} new sessions");
    }

    #[test]
    fn a_thousand_scripted_sequences_resume_no_wrong_session() {
        let (resumed, new, _) = sequences(Fresh, "");
        // The sequences do reach what they check.
        assert!(resumed > 500 && new > 1000, "{resumed} resumed, {new} new sessions");
    }
}
