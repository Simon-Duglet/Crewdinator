//! The session manager: decides when an agent goes on to another session, and restarts it. The planner works only on
//! what it is given, so it runs in tests without agents.
use crate::Running;
use crate::chat_log::Log;
use crate::ledger::Ledger;
use crate::models::{self, Model};
use crate::runner::{Agent, Entry, Status, Verdict};
use crate::tasks::{Board, List, Task};
use crate::team::{Checked, Member, SessionPolicy, Store, Team};
use crate::worktree::{self, Help, Place, Spot};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// QA failures of a task in a row that call for a new start: a new session, the stronger model, or both.
const QA_LIMIT: u32 = 2;

/// For how many refreshes the new session after a completed task waits for the folder of the next one, to be one restart
/// with the move there.
const PATIENCE: u32 = 5;

/// Where the members do their tasks: `Workspaces`, or what a test says.
pub trait Places {
    /// Where `member` does `task`, a task of the whole, just read `list`. The task is the member's from then on, so only
    /// one that it can start is asked for.
    fn place(&mut self, team: &Team, member: &str, task: &Task, list: &List) -> Place;
    /// Whether the task has a worktree. Then it is done there, also with worktrees turned off since.
    fn has(&mut self, team: &Team, task: &Task) -> bool;
    /// Why the work of `task`, which is completed, cannot be checked or merged yet, if somebody has to do something about it.
    fn unready(&mut self, team: &Team, task: &Task) -> Option<String>;
    /// Notes that the agent `by`, which runs in `cwd`, found that `task` passes or fails.
    fn verdict(&mut self, team: &Team, list: &List, by: &str, cwd: &str, task: &str, pass: bool);
}

/// What the planner knows of a running agent.
#[derive(Clone, Default)]
pub struct Seat {
    /// Its process: another one means the agent was restarted.
    pub pid: u32,
    pub session: Option<String>,
    pub at_rest: bool,
    pub exited: bool,
    /// The user paused it.
    pub paused: bool,
    /// Its session, once there is something in it to resume.
    pub conversation: Option<String>,
    /// It is stopped, as the session it was to go back to is not there.
    pub missing: bool,
    /// The tokens its session holds, if known.
    pub context: Option<u64>,
    /// The model that answers; empty when not known.
    pub model: String,
    /// It was started on the team's stronger model.
    pub raised: bool,
    /// The folder it was started in for a task; None = the team folder.
    pub spot: Option<Spot>,
    /// Whether it was told, when it was started, that the team uses worktrees.
    pub worktrees: bool,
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
        paused: a.paused(),
        conversation: a.conversation(),
        missing: a.missing(),
        context: a.context(),
        model: a.model(),
        raised: a.raised,
        spot: a.spot.clone(),
        worktrees: a.worktrees,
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
    /// The folder to start in, that of its task; None = the team folder.
    pub spot: Option<Spot>,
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

/// A task that goes on with what the agent did in another session than the one it is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub task: String,
    /// The task it completed there: the same one, reopened, or the one this follows.
    pub done: String,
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
    /// The tasks it may have completed in this session: those of them, or that it had in progress, that no longer were so
    /// when the list was last read whole, and those that it marked completed itself since.
    ended: HashSet<String>,
    /// The session the app sent it back to, with the task that was for.
    back: Option<(String, Option<String>)>,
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
    /// Its tasks that were in progress when the list was last read whole.
    busy: HashSet<String>,
    /// Where its open tasks were when the app started it on them.
    told: HashMap<String, Told>,
    /// The tasks it began by itself in a session with other work, until the planner looked at them.
    began: Vec<String>,
    /// For how many refreshes its new session has waited for a folder.
    waited: u32,
}

/// What the app told an agent of a task.
struct Told {
    spot: Spot,
    /// The session it was told in, once that has an id.
    session: Option<String>,
    /// If the task is a check: it recorded its verdict on what is there.
    judged: bool,
}

/// What came out when it was asked where a task is done.
struct Asked {
    /// Whose task it is; empty = nobody's.
    agent: String,
    task: String,
    place: Place,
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
    /// Verdicts not on record yet, as (team, agent, its folder, verdict): a team whose list is stale waits.
    verdicts: Vec<(String, String, String, Verdict)>,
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
    /// Messages for the agents, with the task that one is to start on, until the app sends them.
    pub tells: Vec<((String, String), Option<String>, String)>,
    /// What to notify the user of, by team, until the app does.
    pub alerts: Vec<(String, String)>,
    /// What was asked for the team that is being planned.
    asked: Vec<Asked>,
    /// The pauses that the running lead was told of, or the user if true, as (team, task, reason, whom).
    told: Vec<(String, String, String, bool)>,
    /// The tasks begun in the team folder, by running team: files there may have been changed for them. Also those that
    /// have a worktree by now, which then comes first.
    begun: HashMap<String, HashSet<String>>,
    /// For how many refreshes nobody in the team had anything to do.
    still: HashMap<String, u32>,
    /// Each running lead's process, and whether its team used worktrees when it was last told how it works.
    leads: HashMap<String, (u32, bool)>,
}

impl Planner {
    /// Takes the QA verdicts the agents recorded, and the models they are offered. Before the task lists are read, so the
    /// tasks the verdicts are about are on them.
    pub fn collect(&mut self, running: &Running) {
        for ((team, agent), a) in running {
            self.verdicts.extend(a.take_verdicts().into_iter().map(|v| (team.clone(), agent.clone(), a.cwd.clone(), v)));
            self.memory.entry((team.clone(), agent.clone())).or_default().ended.extend(a.take_completed());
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

    /// Whether the pause that one of the `alerts` tells of lasts.
    pub fn holds(&self, team: &str, text: &str) -> bool {
        self.told.iter().any(|(t, _, why, user)| *user && t == team && text.contains(why))
    }

    pub fn offers(&self, key: &(String, String)) -> &[Offer] {
        self.offers.get(key).map_or(&[], Vec::as_slice)
    }

    /// The user is putting the agent on another session, for `task` if given: what it has to do now stays with that one.
    /// `resume`: the session, if a new one does as well when it is not there.
    fn chosen(&mut self, key: &(String, String), task: Option<&str>, resume: Option<&String>) {
        let memory = self.memory.entry(key.clone()).or_default();
        memory.chosen = Some(memory.started.iter().cloned().chain(task.map(String::from)).collect());
        memory.back = resume.map(|session| (session.clone(), task.map(String::from)));
        self.offers.remove(key);
    }

    /// Has `r`, a restart that the user asked for, start in the folder of its task, or of the one that the agent is on
    /// there, which a new session is told of. If that folder cannot be used now, the agent starts in the team folder and is
    /// not told of the task: the planner then moves it.
    fn settle(&mut self, team: &Team, r: &mut Restart, seats: &Seats, board: &Board, places: &mut dyn Places) {
        let Some(m) = team.members.iter().find(|m| m.name == r.agent) else { return };
        let key = (team.name.clone(), r.agent.clone());
        let spot = seats.get(&key).and_then(|s| s.spot.as_ref());
        // Nothing is known of a task while the list cannot be read.
        let list = board.valid(team).cloned().unwrap_or_default();
        if !team.worktrees && spot.is_none() && !list.tasks.iter().any(|t| r.task.as_ref() == Some(&t.id) && places.has(team, t)) {
            return;
        }
        let memory = self.memory.entry(key).or_default();
        // Not made here: the first look at the running team fills it.
        let none = HashSet::new();
        let begun = self.begun.get(&team.name).unwrap_or(&none);
        let on = |t: &&Task| !t.done() && t.owner.as_ref().is_none_or(|o| *o == m.name) && r.task.as_ref().map_or_else(|| memory.started.contains(&t.id), |id| t.id == *id);
        let place = list.tasks.iter().filter(on).map(|t| (t, place_of(team, m, t, &list, seats, memory, begun, places)));
        let mut place = place.filter(|(_, p)| r.task.is_some() || matches!(p, Place::Ready(s) if s.cwd == folder(team, spot)));
        match place.next() {
            Some((t, Place::Ready(spot))) => {
                r.spot = Some(spot);
                if r.resume.is_none() && r.task.is_none() {
                    (r.task, r.prompt) = (Some(t.id.clone()), Some(next_prompt(&t.id)));
                }
            }
            Some((_, Place::Off)) => {}
            _ => r.prompt = None,
        }
    }

    /// Which members to restart, once per refresh. A completion is on record in `store` before its owner is restarted.
    pub fn decide(&mut self, store: &mut Store, board: &Board, seats: &Seats, places: &mut dyn Places) -> Vec<Restart> {
        self.record(store, board, seats, places);
        self.plan(store, board, seats, places)
    }

    /// Records the session that completed each task and the verdicts collected, and notes the tasks that were reopened. A
    /// team whose list is stale waits, but who completes what is noted: the agent may have been restarted by the time the
    /// list is whole again.
    // shortcut: what agents did in the last second before the app is killed is not on record. A task completed again then
    // lacks its session, and its next QA failure does not count; save that it was open, if that turns out to matter.
    pub fn record(&mut self, store: &mut Store, board: &Board, seats: &Seats, places: &mut dyn Places) {
        self.refresh += 1;
        for team in &store.teams.clone() {
            let Some(list) = board.list(team) else { continue };
            let whole = list.stale.is_none();
            if whole {
                store.keep_tasks(&team.name, &list.tasks);
                if let Some(begun) = self.begun.get_mut(&team.name) {
                    begun.retain(|id| list.tasks.iter().any(|t| t.id == *id));
                }
            }
            if !seats.keys().any(|(t, _)| *t == team.name) {
                self.begun.remove(&team.name);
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
                    // Before the team was started, or by an earlier process.
                    let before = |t: &&Task| t.in_progress() && t.owner.is_some() || store.check(&team.name, t).is_some();
                    let begun = self.begun.entry(team.name.clone()).or_insert_with(|| list.tasks.iter().filter(before).map(|t| t.id.clone()).collect());
                    if folder(team, seat.spot.as_ref()) == team.working_dir() {
                        begun.extend(memory.started.iter().cloned());
                        // Whoever put it in progress, the agent can have done some of it since.
                        if !seat.at_rest {
                            begun.extend(memory.busy.iter().cloned());
                        }
                    }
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
            self.memory.iter_mut().filter(|((t, _), _)| *t == team.name).for_each(|(_, m)| m.ended.clear());
            let seen = Seen { list: list.clone(), at: self.refresh, open: HashMap::new(), completed: HashMap::new() };
            let before = self.seen.insert(team.name.clone(), seen);
            for (task, before) in before.iter().flat_map(|b| list.tasks.iter().map(move |t| (t, b))) {
                let was = before.was_done(&task.id);
                if task.done() && (!was || before.open.contains_key(&task.id)) {
                    store.check_mut(&team.name, task).completed = true;
                    self.begun.entry(team.name.clone()).and_modify(|b| _ = b.insert(task.id.clone()));
                    let by = before.completed.get(&task.id);
                    store.record_task(&team.name, by.and_then(|c| c.session.as_deref()), task);
                    // Only for the process that completed it: another one does not have that context.
                    if let Some(finished) = by.and_then(|c| self.memory.values_mut().find(|m| m.pid == Some(c.pid))).and_then(|m| m.finished.as_mut()) {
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
            for (_, agent, cwd, verdict) in self.verdicts.extract_if(.., |(t, ..)| *t == team.name) {
                judge(store, team, list, &agent, &verdict);
                places.verdict(team, list, &agent, &cwd, &verdict.task, verdict.pass);
                if let Some(memory) = self.memory.get_mut(&(team.name.clone(), agent)) {
                    memory.told.iter_mut().filter(|(id, _)| memory.started.contains(*id)).for_each(|(_, told)| told.judged = true);
                }
            }
        }
    }

    /// Which members to restart now, each at most once.
    fn plan(&mut self, store: &mut Store, board: &Board, seats: &Seats, places: &mut dyn Places) -> Vec<Restart> {
        let mut restarts = Vec::new();
        for team in &store.teams.clone() {
            let Some(list) = board.valid(team) else { continue };
            // The user paused the team: nothing starts, nobody is told anything, until they set it going again.
            if seats.iter().any(|((t, _), s)| *t == team.name && s.paused) {
                continue;
            }
            let before = (restarts.len(), self.tells.len());
            for m in &team.members {
                let Some(r) = self.plan_member(store, team, list, m, seats, places) else { continue };
                self.memory.get_mut(&(team.name.clone(), m.name.clone())).unwrap().back = r.resume.clone().map(|session| (session, r.task.clone()));
                restarts.push(r);
            }
            let mut running = seats.iter().filter(|((t, _), s)| *t == team.name && !s.exited).map(|(_, s)| s).peekable();
            let still = running.peek().is_some() && running.all(|s| s.at_rest) && before == (restarts.len(), self.tells.len()) && !self.asked.iter().any(|a| a.place == Place::Preparing);
            let times = self.still.entry(team.name.clone()).or_default();
            *times = if still { *times + 1 } else { 0 };
            self.tell_lead(store, team, list, seats, places);
        }
        restarts
    }

    /// Tells the lead of the tasks found paused that somebody has to do something about, and the user of those that only
    /// they can help with, once for each reason, and again when it comes back. Also tells the lead of finished work that it
    /// must not merge yet, and when worktrees were turned on or off.
    fn tell_lead(&mut self, store: &Store, team: &Team, list: &List, seats: &Seats, places: &mut dyn Places) {
        let mut asked = std::mem::take(&mut self.asked);
        let lead = (team.name.clone(), team.lead_name());
        let seat = seats.get(&lead).filter(|s| !s.exited);
        // What ends by itself is news only once nobody is at work any more. So is a task without an owner, as whoever made it
        // may be about to set that. Without worktrees the lead hands over the tasks itself.
        let stuck = self.still.get(&team.name).is_some_and(|n| *n >= PATIENCE);
        if team.worktrees && stuck {
            for t in list.tasks.iter().filter(|t| t.status == "pending" && !t.waits(&list.tasks)) {
                let why = match &t.owner {
                    None if resume_target(store, team, t).is_none() => "It has no owner: set one with TaskUpdate.".into(),
                    Some(o) if *o != lead.1 && team.members.iter().all(|m| m.name != *o) => format!("Its owner {o} is not in the team: set another one with TaskUpdate."),
                    _ => continue,
                };
                asked.push(Asked { agent: String::new(), task: t.id.clone(), place: Place::Paused { why, help: Help::Lead } });
            }
        }
        // How many files are not committed, which is last, is not another reason.
        let reason = |why: &str| why.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').to_string();
        // What waits for it says so itself, in the pause of that one.
        let waited = |id: &String| list.tasks.iter().any(|t| !t.done() && (t.blocked_by.contains(id) || t.linked("reviews").as_ref() == Some(id)));
        let unready: Vec<(&Task, String)> = list.tasks.iter().filter(|t| t.done() && !waited(&t.id)).filter_map(|t| Some((t, places.unready(team, t)?))).collect();
        let lasts = |id: &String, why: &String| match asked.iter().find(|a| a.task == *id).map(|a| &a.place) {
            Some(Place::Ready(_) | Place::Off) => false,
            Some(Place::Paused { why: now, .. }) => reason(now) == *why,
            Some(Place::Preparing) | None => true,
        };
        let still_unready = |id: &String, why: &String| unready.iter().any(|(t, now)| t.id == *id && reason(now) == *why);
        self.told.retain(|(t, id, why, _)| *t != team.name || still_unready(id, why) || list.tasks.iter().any(|t| t.id == *id && !t.done() && !t.waits(&list.tasks)) && lasts(id, why));
        if let Some(seat) = seat {
            match self.leads.insert(team.name.clone(), (seat.pid, team.worktrees)) {
                Some((pid, on)) if pid == seat.pid && on != team.worktrees => self.tells.push((lead.clone(), None, worktree::switched(team))),
                Some((pid, _)) if pid == seat.pid => {}
                // Another one knows nothing yet.
                _ => self.told.retain(|(t, .., user)| *t != team.name || *user),
            }
        }
        for (t, why) in unready {
            // It may be about to commit.
            let owner = t.owner.as_deref().unwrap_or("a teammate");
            let busy = seats.get(&(team.name.clone(), owner.into())).is_some_and(|s| !s.at_rest && !s.exited);
            let told = (team.name.clone(), t.id.clone(), reason(&why), false);
            if seat.is_some() && !busy && !self.told.contains(&told) {
                self.told.push(told);
                self.tells.push((lead.clone(), None, format!("[Crewdinator] Task #{} of {owner} is completed, but not ready to be checked or merged: {why}.\nHave {owner} put that right before you merge its branch.", t.id)));
            }
        }
        let pause = |a: Asked| match a.place {
            Place::Paused { why, help } if matches!(help, Help::Lead | Help::User) || stuck => Some((a.agent, a.task, why, help)),
            _ => None,
        };
        let mut pauses: Vec<(String, String, String, Help)> = asked.into_iter().filter_map(pause).collect();
        // The same reason for several tasks is one message.
        while let Some((agent, _, why, help)) = pauses.first().cloned() {
            let same: Vec<_> = pauses.extract_if(.., |(_, _, w, _)| *w == why).collect();
            let mut new = |user: bool| {
                // Nor is it news for the lead that another task waits for the same. One without an owner is one more to give.
                let known = !user && !agent.is_empty() && self.told.iter().any(|(t, _, w, u)| *t == team.name && *w == reason(&why) && *u == user);
                let told = |task: &String| (team.name.clone(), task.clone(), reason(&why), user);
                let of: Vec<_> = same.iter().filter(|(_, task, ..)| !self.told.contains(&told(task))).collect();
                self.told.extend(of.iter().map(|(_, task, ..)| told(task)));
                let of: Vec<String> = of.iter().map(|(agent, task, ..)| if agent.is_empty() { format!("task #{task}") } else { format!("task #{task} of {agent}") }).collect();
                Some(format!("Not started: {}. {}", of.join(", "), why.trim_end())).filter(|_| !of.is_empty() && !known)
            };
            let user = if help == Help::User { new(true) } else { None };
            if let Some(text) = seat.and_then(|_| new(false)) {
                let still = "Nobody in the team is at work, so that does not end by itself.";
                let help = match help {
                    Help::User => "The user was told too: it is theirs to put right.".into(),
                    Help::Lead => "Put that right, or have the teammate do it.".into(),
                    // One that is completed, but failed its check: what to do about it is in the reason.
                    Help::Task(id) if list.tasks.iter().any(|t| t.id == id && t.done()) => still.into(),
                    Help::Task(id) => format!("{still} Have task #{id} completed."),
                    Help::Turn => format!("{still} Have the other task completed, or have it wait for this one: TaskUpdate it with `addBlockedBy`."),
                };
                self.tells.push((lead.clone(), None, format!("[Crewdinator] {text}\n{help} The app then starts the task by itself: do not hand it to someone in another way.")));
            }
            self.alerts.extend(user.map(|text| (team.name.clone(), text)));
        }
    }

    /// Whether to restart `m`, and on what, by its team's policy and the QA failures of its task, and in which folder. All
    /// at once: one event restarts it once. Only a member at rest is restarted, and one restarted for a task is pointed at
    /// it, because the lead's message may come while it restarts and fail. With worktrees the lead sends none.
    fn plan_member(&mut self, store: &mut Store, team: &Team, list: &List, m: &Member, seats: &Seats, places: &mut dyn Places) -> Option<Restart> {
        let key = (team.name.clone(), m.name.clone());
        let seat = seats.get(&key);
        let offered = self.offered.get(&team.name).map_or(&[][..], Vec::as_slice);
        let memory = self.memory.entry(key.clone()).or_default();
        if let Some(seat) = seat.filter(|s| s.missing)
            && let Some((session, task)) = memory.back.take_if(|(session, _)| seat.session.as_ref() == Some(session))
        {
            // It can be done, someone else's or paused by now: then the agent is given what it can do once it runs.
            let task = open_tasks(store, team, list, &m.name).into_iter().find(|t| task.as_ref() == Some(&t.id) && !t.waits(&list.tasks));
            let none = HashSet::new();
            let begun = self.begun.get(&team.name).unwrap_or(&none);
            let (task, spot) = match task.map(|t| (t, place_of(team, m, t, list, seats, memory, begun, places))) {
                Some((t, Place::Off)) => (Some(t.id.clone()), None),
                Some((t, Place::Ready(spot))) => (Some(t.id.clone()), Some(spot)),
                _ => (None, None),
            };
            store.forget(&session);
            memory.given.clone_from(&task);
            memory.told.values_mut().for_each(|told| told.session = None);
            return Some(Restart {
                team: team.name.clone(),
                agent: m.name.clone(),
                raised: seat.raised,
                spot,
                why: format!("{}: the session to go back to is not there any more, new session{}", team.sessions.label(), task.as_ref().map_or(String::new(), |t| format!(" for task #{t}"))),
                prompt: task.as_ref().map(|t| next_prompt(t)),
                task,
                resume: None,
            });
        }
        let from = memory.own_model(team, m, seat, offered);
        let open = open_tasks(store, team, list, &m.name);
        // With worktrees the app starts it on every task, in the folder of that task.
        let apart = seat.is_some_and(|s| team.worktrees || folder(team, s.spot.as_ref()) != team.working_dir()) || open.iter().any(|t| places.has(team, t));
        if apart {
            // It is told again once that can go on.
            open.iter().filter(|t| t.waits(&list.tasks)).for_each(|t| memory.leave(&t.id));
        }
        let case = Case { store, team, list, m, seat, open: &open, no_raise: no_raise(team, m, offered, &from), from };
        let strong = |t: &&Task| case.strong(t);
        // What it is on, or without that, what it can go on to.
        let on_it = |t: &Task| if seat.is_some() { memory.started.contains(&t.id) } else { t.in_progress() };
        let mut started: Vec<&Task> = open.iter().copied().filter(|t| on_it(t)).collect();
        let mut ready: Vec<&Task> = if started.is_empty() { open.iter().copied().filter(|t| case.free(t)).collect() } else { started.clone() };
        // One that goes on in another session comes before one that can start where the agent is: the agent is told of the
        // move, but not of staying, so it could begin that one here on the lead's message.
        let kept = memory.kept.clone();
        let elsewhere = |t: &Task| !kept.contains(&t.id) && case.link(t).is_some_and(|l| seat.is_some_and(|s| s.session.as_ref() != Some(&l.session)));
        let order = |t: &&Task| (!strong(t), !t.in_progress(), !elsewhere(t));
        ready.sort_by_key(order);
        let mut on = ready.first().copied();
        if on.as_ref().is_some_and(strong) { self.raised.insert(key.clone()) } else { self.raised.remove(&key) };

        let seat = seat?;
        let offer = |t: &&Task| {
            // What it has begun here is not left for the session of an earlier task.
            let link = case.link(t).filter(|l| Some(&l.session) != seat.session.as_ref() && (l.done == t.id || !memory.started.contains(&t.id)))?;
            Some(Offer { task: t.id.clone(), done: link.done, session: link.session, raised: strong(t) || started.iter().any(strong) })
        };
        self.offers.insert(key.clone(), if team.sessions == SessionPolicy::Persistent { open.iter().filter_map(offer).collect() } else { Vec::new() });
        for id in std::mem::take(&mut memory.began) {
            let begun = open.iter().find(|t| team.sessions == SessionPolicy::Adaptive && t.id == id && !memory.kept.contains(&id) && !case.failing(t));
            if begun.is_some_and(|t| matches!(case.adapt(t, seat, true, &self.contexts), Go::New(_))) {
                self.notes.push((key.clone(), format!("Adaptive: task #{id} was begun in this session before the app could start a new one")));
            }
        }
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
        memory.worked |= new;
        if new {
            memory.kept.clear();
        }

        let mut spot = None;
        if apart {
            // One agent that the user started by itself is for the user.
            if seats.get(&(team.name.clone(), team.lead_name())).is_none_or(|s| s.exited) {
                return None;
            }
            if !started.is_empty() {
                let mut rest: Vec<&Task> = open.iter().copied().filter(|t| case.free(t) && !memory.started.contains(&t.id)).collect();
                rest.sort_by_key(order);
                ready.extend(rest);
            }
            let begun = &self.begun[&team.name];
            let place = case.place(seat, seats, memory, &ready, begun, places, &mut self.asked);
            // What it cannot go on with now is not what it is on.
            started.retain(|t| memory.started.contains(&t.id));
            match place {
                Ok(found) => (on, spot) = found.unzip(),
                Err(Waits) if new && team.sessions == SessionPolicy::Fresh && started.is_empty() && memory.waited >= PATIENCE => on = None,
                Err(Waits) => {
                    memory.waited += u32::from(new);
                    return None;
                }
            }
        }
        let spot = spot.flatten();
        memory.waited = 0;
        memory.finished = Some(done);
        // It began the task in another folder, so it knows what is to be brought over.
        let here = folder(team, seat.spot.as_ref());
        let begun_here = |t: &Task| memory.started.contains(&t.id) && memory.told.get(&t.id).is_none_or(|told| told.spot.cwd == here);
        let astray = on.is_some_and(begun_here) && folder(team, spot.as_ref()) != here;
        let led = |t: &&Task| apart || strong(t);

        // For one with nothing to do whose prompt says how the team worked before.
        let switched = || {
            let why = format!("{}: same session, as worktrees were turned {}", team.sessions.label(), if team.worktrees { "on" } else { "off" });
            let restart = || Restart { team: team.name.clone(), agent: m.name.clone(), resume: seat.conversation.clone(), raised: seat.raised, why, ..Restart::default() };
            (seat.worktrees != team.worktrees).then(restart)
        };

        // The task it is restarted for, and the session it goes on with.
        let (task, go) = match team.sessions {
            // One that completed a task gets a new session, so the next task doesn't pay for the old context. One whose
            // task was reopened goes back to the session that completed it, but is not taken off a reopened task for
            // the next one before it is done with it.
            SessionPolicy::Fresh if !apart && (new || memory.back_for.is_none()) && !memory.reopened.is_empty() => {
                let id = memory.reopened.remove(0);
                let (t, session) = session_for(&id)?;
                memory.back_for = Some(id.clone());
                // If it is there already, what else it is on can still call for the stronger model.
                let t = on.filter(|t| seat.session.as_ref() == Some(&session) && strong(t)).unwrap_or(t);
                (Some(t), Go::Back(Link { session, done: id }))
            }
            SessionPolicy::Fresh => {
                if new {
                    memory.back_for = None;
                }
                let task = on.filter(led);
                if apart {
                    memory.reopened.retain(|id| task.is_none_or(|t| t.id != *id));
                }
                // One on the stronger model already is where it belongs, also when the user moved it.
                let back = |t: &&Task| !astray && (strong(t) && !seat.raised || apart && started.is_empty() && !memory.kept.contains(&t.id));
                match task.filter(back).and_then(|t| case.link(t).filter(|l| l.done == t.id)) {
                    Some(link) => (task, Go::Back(link)),
                    // What it had begun is not what the new session is on. Nor is what has no folder yet.
                    None if new && !astray => (task.or_else(|| open.iter().copied().find(|t| !apart && case.free(t) && strong(t))), Go::New(New::Completed)),
                    None => (task, Go::Stay),
                }
            }
            SessionPolicy::Persistent => (on.filter(led), Go::Stay),
            SessionPolicy::Adaptive => match started[..] {
                // Nothing to do yet: the model is chosen with the next task.
                [] => match on {
                    None => return switched(),
                    // Or it was started here, and had to wait.
                    Some(t) if memory.kept.contains(&t.id) || memory.told.get(&t.id).is_some_and(|told| told.session.is_some() && told.session == seat.session) => (Some(t).filter(led), Go::Stay),
                    Some(t) => (Some(t), case.adapt(t, seat, memory.worked, &self.contexts)),
                },
                [t] if case.failing(t) => (Some(t), case.adapt(t, seat, memory.worked, &self.contexts)),
                // Its new session waits until the others are done.
                [_, _, ..] if on.is_some_and(|t| case.failing(t)) => return None,
                _ => (on.filter(led), Go::Stay),
            },
        };
        let raised = task.as_ref().is_some_and(strong);
        let restart = case.restart(seat, task, go, &memory.reopened, spot.as_ref(), astray);
        // Where it is already nobody else tells it, unless worktrees are off.
        let tell = task.zip(spot.as_ref()).filter(|(t, _)| restart.is_none() && !memory.started.contains(&t.id));
        if let Some((t, spot)) = tell {
            self.tells.push((key.clone(), Some(t.id.clone()), case.told(t, seat, spot)));
        }
        let told = tell.is_some();
        // One that only waits for the agent, and that it was not told of, is not what this session is for.
        if let Some(t) = task.filter(|t| restart.is_some() || told || t.in_progress()) {
            memory.started.insert(t.id.clone());
            memory.given = (restart.is_some() || told).then(|| t.id.clone());
            if let Some(spot) = spot.filter(|_| memory.given.is_some()) {
                let session = restart.as_ref().map_or_else(|| seat.session.clone(), |r| r.resume.clone());
                memory.told.insert(t.id.clone(), Told { spot, session, judged: false });
            }
        }
        let restart = restart.or_else(|| switched().filter(|_| !told && memory.started.is_empty()));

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
        self.verdicts.retain(|(t, _, _, v)| *t != team.name || left.contains(&v.task));
        if let Some(seen) = self.seen.get_mut(&team.name) {
            seen.completed.retain(|id, _| left.contains(id));
        }
        if left.is_empty() {
            self.seen.remove(&team.name);
        }
        self.begun.entry(team.name.clone()).and_modify(|b| b.retain(|id| left.contains(id)));
        for (_, memory) in self.memory.iter_mut().filter(|((t, _), _)| *t == team.name) {
            memory.started.retain(|id| left.contains(id));
            memory.told.retain(|id, _| left.contains(id));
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

/// No folder is ready for the member, but one may be soon, or what it is on has none.
struct Waits;

/// What decides where one member goes on.
struct Case<'a> {
    store: &'a Store,
    team: &'a Team,
    list: &'a List,
    m: &'a Member,
    seat: Option<&'a Seat>,
    /// Its tasks that are not done.
    open: &'a [&'a Task],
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
        !t.waits(&self.list.tasks)
    }

    /// Which of `tasks`, taken in their order, the member goes on with, and in which folder. What it has started comes
    /// first, and is left for something else only when it has to wait, or was a check that it has done.
    #[allow(clippy::too_many_arguments)]
    fn place<'t>(&self, seat: &Seat, seats: &Seats, memory: &mut Memory, tasks: &[&'t Task], begun: &HashSet<String>, places: &mut dyn Places, asked: &mut Vec<Asked>) -> Result<Option<(&'t Task, Option<Spot>)>, Waits> {
        let here = folder(self.team, seat.spot.as_ref());
        let (mut elsewhere, mut waits) = (None, false);
        for t in tasks {
            let mut started = memory.started.contains(&t.id);
            if !started && (waits || elsewhere.is_some()) {
                break;
            }
            let place = place_of(self.team, self.m, t, self.list, seats, memory, begun, places);
            asked.push(Asked { agent: self.m.name.clone(), task: t.id.clone(), place: place.clone() });
            let told = memory.told.get(&t.id);
            let spot = match place {
                Place::Off => None,
                Place::Ready(spot) => Some(spot),
                Place::Preparing if !started => return Err(Waits),
                Place::Preparing => {
                    waits = true;
                    continue;
                }
                Place::Paused { .. } => {
                    // What it began without being told where is not left with its files lying about.
                    if told.is_some() { memory.leave(&t.id) } else { waits |= started }
                    continue;
                }
            };
            if let (Some(told), Some(spot)) = (told, &spot) {
                let same = told.spot.name == spot.name;
                if same && told.judged && t.in_progress() && worktree::checks(self.m, t) {
                    memory.leave(&t.id);
                    continue;
                }
                // Something else to check in the same folder.
                if !same && told.spot.cwd == spot.cwd {
                    memory.leave(&t.id);
                    started = false;
                }
            } else if let (true, Some(spot)) = (started, spot.as_ref().filter(|s| s.cwd == here)) {
                memory.told.insert(t.id.clone(), Told { spot: spot.clone(), session: seat.session.clone(), judged: false });
            }
            // What it began here comes first: it is not taken away from those files. Nor from ones that may be here.
            if !started || folder(self.team, spot.as_ref()) == here {
                return Ok(Some((t, spot)));
            }
            elsewhere = elsewhere.or(Some((*t, spot)));
        }
        if waits { Err(Waits) } else { Ok(elsewhere) }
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

    /// The restart that takes the member, on `seat`, to `go` for `task`, on the model that calls for and in `spot`. None
    /// when it is there already. `reopened`: the tasks that wait to go back to a session of their own. `astray`: it began
    /// the task in the folder it is in now.
    fn restart(&self, seat: &Seat, task: Option<&Task>, go: Go, reopened: &[String], spot: Option<&Spot>, astray: bool) -> Option<Restart> {
        let raised = task.is_some_and(|t| self.strong(t));
        let go = if matches!(&go, Go::Back(l) if seat.session.as_ref() == Some(&l.session)) { Go::Stay } else { go };
        let (from_folder, to_folder) = (folder(self.team, seat.spot.as_ref()), folder(self.team, spot));
        // Without a task there is nothing to go to another folder for.
        let moves = task.is_some() && from_folder != to_folder;
        if go == Go::Stay && raised == seat.raised && !moves {
            return None;
        }
        let (id, failures) = task.map_or(("", 0), |t| (&t.id, self.failures(t)));
        let here = if seat.conversation.is_some() { "this session" } else { "a new session" };
        let what = match &go {
            Go::Stay if task.is_none() => "same session".into(),
            Go::Stay if moves && !astray => format!("task #{id} starts in {here}"),
            Go::Stay => format!("task #{id} goes on in {here}"),
            Go::Back(l) if l.done == id => format!("task #{id} reopened, back on the session that completed it"),
            Go::Back(l) => format!("task #{id} follows task #{}, back on the session that completed that one", l.done),
            Go::New(New::Completed) if spot.is_some() => format!("task completed, new session for task #{id}"),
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
        let place = match spot {
            Some(spot) => format!(", {}", spot.name),
            None if from_folder != to_folder => ", in the team folder".into(),
            None => String::new(),
        };
        let stays = go == Go::Stay;
        let resume = match go {
            Go::Stay => seat.conversation.clone(),
            Go::Back(l) => Some(l.session),
            Go::New(_) => None,
        };
        Some(Restart {
            team: self.team.name.clone(),
            agent: self.m.name.clone(),
            raised,
            why: format!("{}: {what}{place}{model}", self.team.sessions.label()),
            task: task.map(|t| t.id.clone()),
            prompt: task.map(|t| match &resume {
                Some(_) if stays && moves => moved_prompt(&t.id, &to_folder, astray.then_some(&from_folder)) + &self.waiting(t, resume.as_ref()),
                _ => self.prompt(t, resume.as_ref(), reopened),
            }),
            resume,
            spot: spot.cloned(),
        })
    }

    /// What to tell the member once it is back for `t`, on session `resume` or on a new one.
    fn prompt(&self, t: &Task, resume: Option<&String>, reopened: &[String]) -> String {
        let prompt = match (resume, self.link(t)) {
            (None, _) => next_prompt(&t.id),
            (Some(s), Some(l)) if *s != l.session => go_on_prompt(&t.id),
            (_, Some(l)) if l.done == t.id => {
                let here = |id: &&String| self.open.iter().find(|o| o.id == **id).and_then(|o| self.link(o)).is_some_and(|o| o.session == l.session);
                let (here, others): (Vec<_>, Vec<_>) = reopened.iter().partition(here);
                reopened_prompt(&t.id, &here, &others)
            }
            (_, Some(l)) => follow_up_prompt(&t.id, &l.done),
            (_, None) => go_on_prompt(&t.id),
        };
        prompt + &self.waiting(t, resume)
    }

    /// What to tell the member of `t` when it can start where it is.
    fn told(&self, t: &Task, seat: &Seat, spot: &Spot) -> String {
        let session = seat.session.as_ref();
        let again = self.link(t).is_some_and(|l| l.done == t.id && Some(&l.session) == session);
        told_prompt(&t.id, again, spot) + &self.waiting(t, session)
    }

    /// Tells the member, on session `resume` for `t`, to leave the choice of a session for its other tasks to the app.
    fn waiting(&self, t: &Task, resume: Option<&String>) -> String {
        // Those that may need another session; one that follows this task stays with it.
        let apart = |o: &Task| o.id != t.id && self.free(o) && o.linked("follows").as_ref() != Some(&t.id) && self.link(o).is_none_or(|l| Some(&l.session) != resume);
        let others: Vec<&str> = self.open.iter().filter(|o| apart(o)).map(|o| o.id.as_str()).collect();
        if self.team.sessions != SessionPolicy::Adaptive || others.is_empty() {
            return String::new();
        }
        format!(" Also waiting for you: #{}. Finish #{} and end your turn first: the app then picks the session for the next one.", others.join(", #"), t.id)
    }
}

/// The folder that `spot` stands for.
fn folder(team: &Team, spot: Option<&Spot>) -> String {
    spot.map_or_else(|| team.working_dir(), |s| s.cwd.clone())
}

/// Where `m` does `task`; `begun`: those begun in the team folder. What was done there before the task could get a worktree
/// is not left behind, whoever goes on with it.
#[allow(clippy::too_many_arguments)]
fn place_of(team: &Team, m: &Member, task: &Task, list: &List, seats: &Seats, memory: &Memory, begun: &HashSet<String>, places: &mut dyn Places) -> Place {
    // A check leaves nothing behind: the next one can be somewhere else.
    let there = begun.contains(&task.id) && (!worktree::checks(m, task) || task.in_progress() || memory.started.contains(&task.id));
    if team.worktrees && there && !places.has(team, task) {
        return Place::Ready(Spot::begun(team, m, task));
    }
    let place = places.place(team, &m.name, task, list);
    let Place::Ready(spot) = &place else { return place };
    // A teammate can still be in a turn there, on a task that it is to leave.
    let there = |((_, name), s): (&(String, String), &Seat)| *name != m.name && !s.at_rest && !s.exited && s.spot.as_ref().is_some_and(|s| s.cwd == spot.cwd);
    if spot.cwd != team.working_dir() && seats.iter().any(there) {
        return Place::Paused { why: "A teammate is still at work in its worktree.".into(), help: Help::Turn };
    }
    place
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
            self.ended.clear();
            self.kept.clear();
            self.inherited = None;
            self.back_for.take_if(|id| self.given.as_ref() != Some(id));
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
        self.ended.extend(inherited.extract_if(|id| !busy.contains(id)));
        if rested {
            inherited.extend(busy.difference(&self.started).cloned());
        }
        let new: Vec<String> = busy.difference(inherited).filter(|id| !self.started.contains(*id)).cloned().collect();
        if self.worked {
            self.began.extend(new.iter().cloned());
        }
        self.worked |= !new.is_empty();
        self.started.extend(new);
        self.ended.extend(self.started.extract_if(|id| open.iter().all(|t| t.id != *id)));
        self.told.retain(|id, _| open.iter().any(|t| t.id == *id));
        // Set back by somebody else, it is to be done again, so the agent is told again. Not one that it set back itself:
        // it would be told of that for ever.
        // One that it completed itself since the last time was reopened as quickly.
        let before = std::mem::replace(&mut self.busy, busy);
        for id in before.iter().filter(|_| rested).chain(&self.ended).filter(|id| !self.busy.contains(*id)) {
            if let Some(told) = self.told.get_mut(id) {
                told.judged = false;
                self.started.remove(id);
            }
        }
        for (id, told) in &mut self.told {
            if told.session.is_none() && self.started.contains(id) {
                told.session.clone_from(&self.session);
            }
        }
    }

    /// The agent cannot go on with the task now. It is offered it again when it can.
    fn leave(&mut self, id: &str) {
        if self.started.remove(id)
            && let Some(inherited) = &mut self.inherited
        {
            inherited.insert(id.into());
        }
    }
}

impl Seen {
    /// Whether the task was completed at the last whole read.
    fn was_done(&self, id: &str) -> bool {
        self.list.tasks.iter().any(|t| t.id == id && t.done())
    }

    /// Notes what `task` is now, and if a member completed it since the last whole read, in which session. Somebody else
    /// can have marked it completed: a session counts only when the task was done in it.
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
            && seat.conversation.is_some()
            // Under another subject it is another task, though the agent was on the one that had its id.
            && self.list.tasks.iter().all(|t| t.id != task.id || t.subject == task.subject)
            && memory[&key].started.union(&memory[&key].ended).any(|id| *id == task.id)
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

/// The session in which `agent` did the work that `task` goes on with: that of the task itself when it was reopened,
/// else of the one it follows.
fn link(store: &Store, team: &Team, list: &List, agent: &str, task: &Task) -> Option<Link> {
    if let Some((by, session)) = resume_target(store, team, task) {
        return (by == agent).then(|| Link { session, done: task.id.clone() });
    }
    let followed = task.linked("follows")?;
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
    format!("[Crewdinator] Your next task is #{task}. This is a new session, so you do not remember earlier work. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The first message of a session resumed for a task that builds on `done`.
fn follow_up_prompt(task: &str, done: &str) -> String {
    format!("[Crewdinator] Your next task is #{task}. It follows task #{done}, which you completed in this session, so you are back on it. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The first message after a restart on the same session, for a task that goes on in it.
fn go_on_prompt(task: &str) -> String {
    format!("[Crewdinator] You were restarted on another model, in the same session. Go on with task #{task}. TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The first message after a restart in another folder, `to`, on the same session. `from`: where it began the task.
fn moved_prompt(task: &str, to: &str, from: Option<&String>) -> String {
    let what = match from {
        None => format!("Your next task is #{task}. You are in the same session, but now in the folder of that task, {to}."),
        Some(from) => format!(
            "Task #{task} is to be done in {to}, so you were moved there, in the same session. If you changed anything for it in {from}, \
             bring that over and undo it there, but nothing that belongs to other work. Then go on."
        ),
    };
    format!("[Crewdinator] {what} TaskGet #{task}: its description says what to do. {WORK_FROM_IT}")
}

/// The message that starts an agent on a task where it is. `again`: it completed the task in this session before.
fn told_prompt(task: &str, again: bool, spot: &Spot) -> String {
    let what = if again { format!("Task #{task}, which you completed in this session, was reopened for a follow-up.") } else { format!("Your next task is #{task}, in this session.") };
    format!("[Crewdinator] {what} TaskGet #{task}: its description says what to do. {WORK_FROM_IT} {}", spot.note)
}

/// The restart the user asks for with an offer.
pub fn take_offer(team: &Team, agent: &str, offer: &Offer) -> Restart {
    let Offer { task, done, session, raised } = offer;
    let (why, prompt) = if done == task {
        (format!("Task #{task} reopened: back on the session that completed it, as you asked"), reopened_prompt(task, &[], &[]))
    } else {
        (format!("Task #{task} follows task #{done}: back on the session that completed that one, as you asked"), follow_up_prompt(task, done))
    };
    let prompt = Some(prompt);
    Restart { team: team.name.clone(), agent: agent.into(), resume: Some(session.clone()), raised: *raised, why, task: Some(task.clone()), prompt, spot: None }
}

/// The first message of a session resumed for its reopened task. `here`: other reopened tasks that it completed too;
/// `others`: those that wait for a session of their own.
fn reopened_prompt(task: &str, here: &[&String], others: &[&String]) -> String {
    let list = |ids: &[&String]| ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
    let mut prompt = format!(
        "[Crewdinator] Task #{task}, which you completed in this session, was reopened for a follow-up, so you are \
         back on this session. TaskGet #{task}: its description says what to change. The lead may also message you \
         about it; do not wait for that message, work from the task and report back as usual."
    );
    if !here.is_empty() {
        prompt += &format!(" Also reopened, and completed in this session too: {}. Go on with that after #{task}.", list(here));
    }
    if !others.is_empty() {
        prompt += &format!(
            " Also reopened: {}. Finish #{task} and end your turn first: the app then puts you back on the session that \
             completed the next one.",
            list(others)
        );
    }
    prompt
}

/// `restart_seat` for what the user asked in the agent's chat.
#[allow(clippy::too_many_arguments)]
pub fn restart_by_hand(team: &Team, mut r: Restart, chat: Option<Log>, running: &mut Running, tags: &mut HashMap<String, String>, planner: &mut Planner, ledger: &mut Ledger, board: &Board, places: &mut dyn Places) {
    // The verdicts since the last refresh would go with the old agent.
    planner.collect(running);
    let key = (team.name.clone(), r.agent.clone());
    // Started again where it was, it goes on as before.
    let same = r.resume.is_some() && running.get(&key).is_some_and(|a| a.conversation() == r.resume);
    planner.settle(team, &mut r, &seats(running), board, places);
    if !same {
        // One that it is not told of yet is not what it is on.
        // Without a task there is nothing to go on with in a new session: the user sees that this one is not there.
        planner.chosen(&key, r.task.as_deref().filter(|_| r.prompt.is_some()), r.resume.as_ref().filter(|_| r.task.is_some()));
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
    if let Some(agent) = take_seat(team, &tag, r, chat) {
        running.insert(key, agent);
    }
    tags.insert(team.name.clone(), tag);
}

/// Starts an agent as `r` says, below `chat`. One that does not start is there all the same, stopped, with the error.
/// None when it is no longer in the team.
pub fn take_seat(team: &Team, tag: &str, r: Restart, mut chat: Log) -> Option<Agent> {
    let mut agent = match crate::start_seat(team, tag, &r)? {
        Ok(mut agent) => {
            agent.preload(chat);
            if let Some(prompt) = &r.prompt {
                agent.send(prompt, &[]);
            }
            agent
        }
        Err(e) => {
            chat.push(Entry::Error(format!("{} could not be started: {e}", r.agent)));
            let agent = Agent::failed(&crate::prompt::tagged(&r.agent, tag), r.resume);
            agent.preload(chat);
            agent
        }
    };
    agent.raised = r.raised;
    agent.given = r.task.zip(r.prompt);
    agent.spot = r.spot;
    agent.worktrees = team.worktrees;
    Some(agent)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::tasks::tests::Lists;
    use crate::team::{Member, PastSession, Role};

    /// The places of the tasks by id, as a test says; off for the others.
    #[derive(Default)]
    struct Script {
        places: HashMap<String, Place>,
        /// The tasks with a workspace: made once one that can have a folder is asked for.
        has: HashSet<String>,
        /// Why the finished work of a task is not ready.
        unready: HashMap<String, String>,
        /// The verdicts passed on, as (agent, its folder, task, pass).
        verdicts: Vec<(String, String, String, bool)>,
    }

    impl Places for Script {
        fn unready(&mut self, _: &Team, task: &Task) -> Option<String> {
            self.unready.get(&task.id).cloned()
        }

        fn place(&mut self, team: &Team, _: &str, task: &Task, _: &List) -> Place {
            if !team.worktrees && !self.has.contains(&task.id) {
                return Place::Off;
            }
            let place = self.places.get(&task.id).cloned().unwrap_or(Place::Off);
            if matches!(place, Place::Preparing | Place::Ready(_)) {
                self.has.insert(task.id.clone());
            }
            place
        }

        fn has(&mut self, _: &Team, task: &Task) -> bool {
            self.has.contains(&task.id)
        }

        fn verdict(&mut self, _: &Team, _: &List, by: &str, cwd: &str, task: &str, pass: bool) {
            self.verdicts.push((by.into(), cwd.into(), task.into(), pass));
        }
    }

    /// A team "T" of Dev and QA on a temporary task list, with the agents' state set by hand.
    struct World {
        lists: Lists,
        board: Board,
        store: Store,
        planner: Planner,
        places: Script,
        seats: Seats,
        pids: u32,
    }

    impl World {
        fn new(test: &str) -> Self {
            let lists = Lists::new(test);
            let mut team = Team::new("T");
            team.members.extend([Member::new("Dev", Role::Developer), Member::new("QA", Role::Qa)]);
            let store = Store { teams: vec![team, Team::new("U")], ..Store::default() };
            let mut w = World { board: lists.board(), lists, store, planner: Planner::default(), places: Script::default(), seats: Seats::new(), pids: 0 };
            ["T-lead", "Dev", "QA"].iter().for_each(|agent| w.start(agent, &format!("{agent} 1")));
            w
        }

        /// Puts the agent on a session, in a process of its own, busy.
        fn start(&mut self, agent: &str, session: &str) {
            self.pids += 1;
            let worktrees = self.store.teams[0].worktrees;
            self.seats.insert(("T".into(), agent.into()), Seat { pid: self.pids, session: Some(session.into()), worktrees, ..Seat::default() });
        }

        fn rest(&mut self, agent: &str, at_rest: bool) {
            self.seats.get_mut(&("T".into(), agent.into())).unwrap().at_rest = at_rest;
        }

        /// Puts the task on the list. One is completed by its owner itself.
        fn put(&mut self, id: u32, subject: &str, status: &str, owner: Option<&str>) {
            self.lists.put(&self.store.teams[0], id, subject, status, owner);
            let key = ("T".to_string(), owner.and_then(|o| o.strip_suffix("-ab12")).unwrap_or_default().to_string());
            if let Some(seat) = self.seats.get_mut(&key).filter(|_| status == "completed") {
                seat.conversation.clone_from(&seat.session);
                self.planner.memory.entry(key).or_default().ended.insert(id.to_string());
            }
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
            self.planner.decide(&mut self.store, &self.board, &self.seats, &mut self.places)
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
            let worktrees = self.store.teams[0].worktrees;
            let seat = Seat { pid: self.pids, conversation: r.resume.clone(), session, at_rest: true, raised: r.raised, spot: r.spot.clone(), worktrees, ..Seat::default() };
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
            self.planner.verdicts.push(("T".into(), agent.into(), format!("/at/{agent}"), Verdict { task: task.to_string(), pass }));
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

    /// The folder of a task, on a branch of its own.
    fn tree(id: u32) -> Spot {
        Spot { cwd: format!("/w/{id}"), note: format!("Work on #{id} in /w/{id}."), name: format!("in its worktree on branch b{id}") }
    }

    fn paused(why: &str, help: Help) -> Place {
        Place::Paused { why: why.into(), help }
    }

    impl World {
        /// `with`, in a team that uses worktrees.
        fn apart(test: &str, sessions: SessionPolicy) -> Self {
            let mut w = World::with(test, sessions);
            w.store.teams[0].worktrees = true;
            w.seats.values_mut().for_each(|s| s.worktrees = true);
            // The lead is told, once.
            assert_eq!(w.decide(), []);
            assert_eq!(w.tells(), [("T-lead".into(), None)]);
            w
        }

        fn place(&mut self, id: u32, place: Place) {
            self.places.places.insert(id.to_string(), place);
        }

        /// Whom the app sends a message, and the task it is to start with that. Forgets them.
        fn tells(&mut self) -> Vec<(String, Option<String>)> {
            self.planner.tells.drain(..).map(|((_, agent), task, _)| (agent, task)).collect()
        }

        fn dev_in(&mut self) -> String {
            let team = self.store.teams[0].clone();
            folder(&team, self.dev().spot.as_ref())
        }
    }

    fn dev(task: &str) -> Vec<(String, Option<String>)> {
        vec![("Dev".into(), Some(task.into()))]
    }

    #[test]
    fn one_restart_takes_a_member_to_its_task_its_session_and_its_folder() {
        for (policy, then) in [
            (Fresh, "Fresh: task completed, new session for task #2, in its worktree on branch b2"),
            (Persistent, "Persistent: task #2 starts in this session, in its worktree on branch b2"),
            (Adaptive, "Adaptive: task #2 is not a follow-up of earlier work, new session, in its worktree on branch b2"),
        ] {
            let mut w = World::apart(&format!("apart-{}", policy.label()), policy);
            w.task(1, "pending", NONE);
            w.place(1, Place::Preparing);
            assert_eq!(w.step(), [""; 0], "nothing is started before the folder is there");
            w.place(1, Place::Ready(tree(1)));
            let restarts = w.decide();
            let [r] = &restarts[..] else { panic!("{restarts:?}") };
            assert_eq!(r.why, format!("{}: task #1 starts in this session, in its worktree on branch b1", policy.label()));
            assert_eq!((r.resume.as_deref(), r.spot.as_ref(), r.task.as_deref()), (Some("Dev 1"), Some(&tree(1)), Some("1")));
            assert!(r.prompt.as_ref().unwrap().contains("Your next task is #1. You are in the same session, but now in the folder of that task, /w/1."));
            w.carry_out(r);
            assert_eq!(w.step(), [""; 0]);
            // The next one waits too, and is in another folder.
            w.task(2, "pending", NONE);
            w.place(2, Place::Preparing);
            assert_eq!(w.done(1), [""; 0]);
            w.place(2, Place::Ready(tree(2)));
            assert_eq!(w.step(), [then]);
            assert_eq!(w.dev_in(), "/w/2");
            // Reopened: back to its folder, and with Fresh and Adaptive to its session.
            w.task(1, "pending", NONE);
            assert_eq!(w.step(), [""; 0], "not before it is done with the other one");
            let back = w.done(2);
            let how = if policy == Persistent { "starts in this session" } else { "reopened, back on the session that completed it" };
            assert_eq!(back, [format!("{}: task #1 {how}, in its worktree on branch b1", policy.label())]);
            assert_eq!((w.dev_in().as_str(), w.dev_on().0.as_str()), ("/w/1", "Dev 1"));
            // Reopened where it still is: no restart, but nobody else tells it.
            if policy != Fresh {
                w.done(1);
            } else {
                w.dev().at_rest = false;
                w.task(1, "completed", NONE);
                w.decide();
            }
            assert_eq!(w.tells(), []);
            w.task(1, "pending", NONE);
            w.rest("Dev", true);
            assert_eq!(w.decide(), []);
            let (_, task, text) = &w.planner.tells[0];
            assert_eq!(task.as_deref(), Some("1"));
            assert!(text.starts_with("[Crewdinator] Task #1, which you completed in this session, was reopened for a follow-up. TaskGet #1") && text.ends_with(" Work on #1 in /w/1."), "{text}");
            assert_eq!(w.tells(), dev("1"));
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "once");
        }
    }

    #[test]
    fn the_new_session_after_a_task_does_not_wait_for_a_folder_for_long() {
        let mut w = World::apart("patience", Fresh);
        w.task(1, "pending", NONE);
        w.place(1, Place::Ready(tree(1)));
        w.step();
        w.task(2, "pending", NONE);
        w.place(2, Place::Preparing);
        assert_eq!(w.done(1), [""; 0]);
        // `step` asks twice.
        let waits = (0..PATIENCE).find_map(|_| Some(w.decide()).filter(|r| !r.is_empty())).unwrap();
        assert_eq!((waits[0].why.as_str(), &waits[0].spot), ("Fresh: task completed, new session for the next task, in the team folder", &None));
        w.carry_out(&waits[0]);
        assert_eq!(w.step(), [""; 0]);
        w.place(2, Place::Ready(tree(2)));
        assert_eq!(w.step(), ["Fresh: task #2 starts in a new session, in its worktree on branch b2"]);
        // Nor is it told of a task without a folder that belongs on the stronger model.
        w.done(2);
        w.fails(2);
        w.done(2);
        w.task(3, "in_progress", NONE);
        w.place(3, Place::Ready(tree(3)));
        w.step();
        w.verdict("QA", 2, false);
        w.task(2, "pending", NONE);
        w.place(2, Place::Preparing);
        assert_eq!(w.done(3), [""; 0]);
        let waits = (0..PATIENCE).find_map(|_| Some(w.decide()).filter(|r| !r.is_empty())).unwrap();
        assert_eq!((waits[0].why.as_str(), &waits[0].task, waits[0].raised), ("Fresh: task completed, new session for the next task, in the team folder", &None, false));
        w.carry_out(&waits[0]);
        w.place(2, Place::Ready(tree(2)));
        assert_eq!(w.step(), ["Fresh: task #2 reopened, back on the session that completed it, in its worktree on branch b2, on opus instead of sonnet after 2 QA failures in a row"]);
        // With nothing to wait for, at once.
        w.task(3, "pending", NONE);
        w.place(3, paused("Ann is on it.", Help::Turn));
        assert_eq!(w.done(2), ["Fresh: task completed, new session for the next task, in the team folder, back on sonnet"]);
    }

    #[test]
    fn a_paused_task_is_reported_once_and_holds_no_other_back() {
        let mut w = World::apart("paused", Fresh);
        w.task(1, "pending", NONE);
        w.task(2, "pending", NONE);
        w.place(1, paused("Task #7: uncommitted files: 3.", Help::Lead));
        w.place(2, Place::Ready(tree(2)));
        assert_eq!(w.step(), ["Fresh: task #2 starts in this session, in its worktree on branch b2"]);
        let text = w.planner.tells[0].2.clone();
        assert!(text.starts_with("[Crewdinator] Not started: task #1 of Dev. Task #7: uncommitted files: 3.\n"), "{text}");
        assert_eq!(w.tells(), [("T-lead".into(), None)]);
        assert_eq!(w.planner.alerts, []);
        w.done(2);
        // One more file is no news, and what ends by itself never is.
        for (place, told, alerts) in [
            (paused("Task #7: uncommitted files: 12.", Help::Lead), 0, 0),
            (paused("Ann is on task #4.", Help::Turn), 0, 0),
            (paused("Not set up: no space", Help::User), 1, 1),
            (Place::Preparing, 0, 0),
            (paused("Not set up: no space", Help::User), 0, 0),
        ] {
            w.place(1, place.clone());
            w.decide();
            w.decide();
            assert_eq!((w.tells().len(), w.planner.alerts.drain(..).count()), (told, alerts), "{place:?}");
        }
        // Another lead knows nothing of it. The user does.
        w.place(3, paused("Not set up: no space", Help::User));
        w.start("T-lead", "T-lead 2");
        w.task(3, "pending", NONE);
        w.decide();
        assert_eq!(w.planner.alerts.drain(..).map(|(_, text)| text).collect::<Vec<_>>(), ["Not started: task #3 of Dev. Not set up: no space"]);
        assert!(w.planner.tells[0].2.contains("Not started: task #1 of Dev, task #3 of Dev. Not set up"), "{:?}", w.planner.tells);
        // Put right.
        w.tells();
        w.place(1, Place::Ready(tree(1)));
        assert_eq!(w.step(), ["Fresh: task #1 starts in a new session, in its worktree on branch b1"]);
    }

    #[test]
    fn nothing_starts_while_the_user_has_an_agent_of_the_team_paused() {
        let mut w = World::with("on-hold", Fresh);
        w.store.teams[0].worktrees = true;
        w.seats.values_mut().for_each(|s| s.worktrees = true);
        w.seats.get_mut(&("T".into(), "QA".into())).unwrap().paused = true;
        w.task(1, "pending", NONE);
        w.place(1, Place::Ready(tree(1)));
        for _ in 0..3 {
            assert_eq!(w.decide(), []);
            assert_eq!(w.tells(), []);
        }
        w.seats.values_mut().for_each(|s| s.paused = false);
        assert_eq!(w.step().len(), 1);
    }

    #[test]
    fn work_under_way_stays_where_its_files_are() {
        // Dev is on #1 in the team folder when the user turns worktrees on.
        for policy in [Fresh, Persistent, Adaptive] {
            let mut w = World::with(&format!("turned-on-{}", policy.label()), policy);
            w.dev().at_rest = false;
            w.task(1, "in_progress", NONE);
            w.decide();
            w.store.teams[0].worktrees = true;
            (1..4).for_each(|id| w.place(id, Place::Ready(tree(id))));
            w.rest("Dev", true);
            assert_eq!(w.step(), [""; 0], "{policy:?}");
            assert_eq!(w.tells(), [("T-lead".into(), None)]);
            // Also after the app was restarted, though Dev has to be told then.
            (w.planner, w.board) = (Planner::default(), w.lists.board());
            w.start("Dev", "Dev 2");
            w.decide();
            w.rest("Dev", true);
            assert_eq!(w.decide(), []);
            let text = &w.planner.tells[0].2;
            assert!(text.contains("Your next task is #1, in this session. ") && text.contains(" Task #1 was begun in the team folder, "), "{text}");
            assert_eq!(w.tells(), dev("1"));
            assert_eq!((w.step(), w.places.has.len()), (vec![], 0));
            // The next one has a folder of its own. It keeps that when worktrees are turned off, and the one after it gets none.
            w.task(2, "pending", NONE);
            assert_eq!(w.done(1).len(), 1, "{policy:?}");
            assert_eq!(w.dev_in(), "/w/2");
            w.store.teams[0].worktrees = false;
            assert_eq!(w.step(), [""; 0]);
            assert_eq!(w.tells(), [("T-lead".into(), None)]);
            w.task(3, "pending", NONE);
            let back = w.done(2);
            assert!(back.len() == 1 && back[0].ends_with(", in the team folder"), "{back:?}");
            assert_eq!((w.dev().spot.clone(), w.places.has.len()), (None, 1));
            assert_eq!(w.tells(), []);
        }
        // The lead put #1 in progress, so Dev has not begun it.
        let mut w = World::apart("by-the-lead-apart", Fresh);
        w.task(1, "in_progress", NONE);
        w.place(1, Place::Ready(tree(1)));
        assert_eq!(w.step(), ["Fresh: task #1 starts in this session, in its worktree on branch b1"]);
        // Unless Dev was in a turn since.
        let mut w = World::with("by-the-lead-done-there", Fresh);
        assert_eq!(w.decide(), []);
        w.task(1, "in_progress", NONE);
        assert_eq!(w.decide(), []);
        w.rest("Dev", false);
        assert_eq!(w.decide(), []);
        w.rest("Dev", true);
        w.store.teams[0].worktrees = true;
        w.place(1, Place::Ready(tree(1)));
        w.step();
        assert_eq!((w.dev_in(), w.places.has.len()), (w.store.teams[0].working_dir(), 0));
    }

    #[test]
    fn a_task_begun_in_the_wrong_folder_is_moved_with_what_the_agent_knows() {
        for policy in [Fresh, Persistent, Adaptive] {
            let mut w = World::apart(&format!("astray-{}", policy.label()), policy);
            (1..3).for_each(|id| w.place(id, Place::Ready(tree(id))));
            w.task(1, "pending", NONE);
            w.step();
            // Dev goes on to #2 in the turn in which it completes #1. It is not ready at first.
            w.dev().at_rest = false;
            w.place(2, Place::Preparing);
            w.task(1, "completed", NONE);
            w.task(2, "in_progress", NONE);
            w.decide();
            w.rest("Dev", true);
            for _ in 0..PATIENCE + 2 {
                assert_eq!(w.decide(), [], "{policy:?}");
            }
            w.place(2, Place::Ready(tree(2)));
            let restarts = w.decide();
            assert_eq!(restarts[0].why, format!("{}: task #2 goes on in this session, in its worktree on branch b2", policy.label()));
            assert_eq!((restarts[0].resume.as_deref(), restarts.len()), (Some("Dev 1"), 1));
            let prompt = restarts[0].prompt.as_ref().unwrap();
            assert!(prompt.contains("Task #2 is to be done in /w/2, so you were moved there") && prompt.contains("anything for it in /w/1"), "{prompt}");
            w.carry_out(&restarts[0]);
            assert_eq!((w.step(), w.tells()), (vec![], vec![]));
        }
    }

    #[test]
    fn a_restart_by_hand_keeps_the_folder_of_the_task_only() {
        let settle = |w: &mut World, r: Restart| {
            let mut r = Restart { agent: "Dev".into(), ..r };
            w.planner.settle(&w.store.teams[0], &mut r, &w.seats, &w.board, &mut w.places);
            r
        };
        let for_task = |id: &str| Restart { task: Some(id.into()), prompt: Some("Go".into()), ..Restart::default() };
        let mut w = World::apart("by-hand", Persistent);
        (1..4).for_each(|id| w.place(id, Place::Ready(tree(id))));
        assert_eq!(settle(&mut w, Restart::default()).spot, None);
        w.task(1, "pending", NONE);
        w.step();
        let r = settle(&mut w, Restart::default());
        assert!(r.spot == Some(tree(1)) && r.task.as_deref() == Some("1") && r.prompt.unwrap().contains("Your next task is #1. This is a new session"));
        let r = settle(&mut w, Restart { resume: Some("Dev 1".into()), ..Restart::default() });
        assert_eq!((r.spot, r.task, r.prompt), (Some(tree(1)), None, None), "it remembers what it is on");
        // Offered another task: to the folder of that one, or it is not told of it yet.
        w.task(2, "pending", NONE);
        w.decide();
        let r = settle(&mut w, for_task("2"));
        assert_eq!((r.spot, r.prompt.as_deref()), (Some(tree(2)), Some("Go")));
        for place in [Place::Preparing, paused("Ann is there.", Help::Turn)] {
            w.place(2, place);
            let r = settle(&mut w, for_task("2"));
            assert_eq!((r.spot, r.prompt, r.task.as_deref()), (None, None, Some("2")));
        }
        // Its folder is gone, or it is done there.
        w.place(1, Place::Preparing);
        assert_eq!(settle(&mut w, Restart::default()).spot, None);
        w.place(1, Place::Ready(tree(1)));
        w.done(1);
        assert_eq!(settle(&mut w, Restart::default()).spot, None);
        // Without worktrees nothing is asked, and the task stays.
        let mut w = World::with("by-hand-off", Persistent);
        w.task(1, "pending", NONE);
        w.decide();
        let r = settle(&mut w, for_task("1"));
        assert_eq!((r.spot, r.prompt.as_deref()), (None, Some("Go")));
    }

    /// A check in the folder of task `id`, of `commit`.
    fn check(id: u32, commit: &str) -> Place {
        Place::Ready(Spot { name: format!("on commit {commit}"), ..tree(id) })
    }

    #[test]
    fn a_check_left_open_is_told_again_once_there_is_something_new_to_check() {
        for policy in SessionPolicy::ALL {
            let mut w = World::apart(&format!("left-open-{}", policy.label()), policy);
            let reviews = serde_json::json!({ "metadata": { "reviews": "9" } });
            w.task(1, "pending", reviews.clone());
            w.place(1, check(1, "one"));
            assert_eq!(w.step().len(), 1);
            let begin = |w: &mut World| {
                w.dev().at_rest = false;
                w.task(1, "in_progress", reviews.clone());
                w.decide();
                w.verdict("Dev", 9, false);
                w.rest("Dev", true);
            };
            begin(&mut w);
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "{policy:?}: it has judged that");
            w.place(1, paused("#9 is not completed yet.", Help::Task("9".into())));
            assert_eq!((w.step(), w.tells()), (vec![], vec![]));
            w.place(1, check(1, "two"));
            assert_eq!((w.decide(), w.tells()), (vec![], dev("1")), "{policy:?}");
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "once");
            // Set back by the lead: again, of the same commit. Set back by itself: it does not want to.
            begin(&mut w);
            assert_eq!((w.step(), w.tells()), (vec![], vec![]));
            w.task(1, "pending", reviews.clone());
            assert_eq!((w.decide(), w.tells()), (vec![], dev("1")), "{policy:?}");
            begin(&mut w);
            w.dev().at_rest = false;
            w.decide();
            w.task(1, "pending", reviews.clone());
            w.rest("Dev", true);
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "{policy:?}");
            // Judged, it does not keep the agent from other work, and comes back after that.
            begin(&mut w);
            w.task(2, "pending", NONE);
            w.place(2, Place::Ready(tree(2)));
            assert_eq!(w.step().len(), 1);
            assert_eq!(w.dev_in(), "/w/2", "{policy:?}");
            w.done(2);
            w.tells();
            assert_ne!(w.dev_in(), "/w/1");
            w.place(1, check(1, "three"));
            let restarts = w.decide();
            assert!(restarts.len() == 1 && restarts[0].task.as_deref() == Some("1") && !restarts[0].prompt.as_ref().unwrap().contains("bring that over"), "{policy:?}: {restarts:?}");
        }
    }

    #[test]
    fn a_task_that_the_lead_set_back_is_told_again() {
        for policy in SessionPolicy::ALL {
            let mut w = World::apart(&format!("set-back-{}", policy.label()), policy);
            w.task(1, "pending", NONE);
            w.place(1, Place::Ready(tree(1)));
            assert_eq!(w.step().len(), 1);
            w.dev().at_rest = false;
            w.task(1, "in_progress", NONE);
            w.decide();
            w.rest("Dev", true);
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "{policy:?}: it stopped halfway");
            w.task(1, "pending", NONE);
            assert_eq!((w.decide(), w.tells()), (vec![], dev("1")), "{policy:?}");
            assert_eq!((w.step(), w.tells()), (vec![], vec![]), "once");
        }
    }

    #[test]
    fn a_task_that_has_to_wait_lets_its_agent_do_another_one() {
        // The lead has it wait for #3, or it is somebody else's turn in its folder.
        for (policy, blocked) in SessionPolicy::ALL.into_iter().flat_map(|p| [(p, true), (p, false)]) {
            let mut w = World::apart(&format!("has-to-wait-{}-{blocked}", policy.label()), policy);
            (1..3).for_each(|id| w.place(id, Place::Ready(tree(id))));
            w.lists.put(&w.store.teams[0], 3, "first", "pending", Some("QA-ab12"));
            w.place(3, Place::Preparing);
            w.task(1, "pending", NONE);
            w.step();
            w.dev().at_rest = false;
            w.task(1, "in_progress", NONE);
            w.decide();
            w.rest("Dev", true);
            w.task(2, "pending", NONE);
            assert_eq!((w.step(), w.dev_in().as_str()), (vec![], "/w/1"), "not taken off it");
            if blocked {
                w.task(1, "in_progress", serde_json::json!({ "blockedBy": ["3"] }));
            } else {
                w.place(1, paused("QA is on it.", Help::Turn));
            }
            assert_eq!((w.step().len(), w.dev_in().as_str()), (1, "/w/2"), "{policy:?} {blocked}");
            // And back to it, told only then.
            w.done(2);
            assert_eq!(w.tells(), []);
            w.lists.put(&w.store.teams[0], 3, "first", "completed", Some("QA-ab12"));
            w.place(1, Place::Ready(tree(1)));
            let restarts = w.decide();
            assert!(restarts.len() == 1 && restarts[0].task.as_deref() == Some("1") && restarts[0].spot == Some(tree(1)), "{restarts:?}");
            assert!(!restarts[0].prompt.as_ref().unwrap().contains("bring that over"), "{restarts:?}");
        }
        // With nothing else to do it stays where it was, in the session that knows the task.
        let mut w = World::apart("waited-here", Adaptive);
        w.place(1, Place::Ready(tree(1)));
        w.task(1, "pending", NONE);
        w.step();
        w.dev().at_rest = false;
        w.task(1, "in_progress", NONE);
        w.decide();
        w.rest("Dev", true);
        w.place(1, paused("QA is on it.", Help::Turn));
        assert_eq!((w.step(), w.tells()), (vec![], vec![]));
        w.place(1, Place::Ready(tree(1)));
        assert_eq!((w.decide(), w.tells()), (vec![], dev("1")));
    }

    #[test]
    fn an_idle_agent_learns_that_worktrees_were_turned_on_or_off() {
        for policy in SessionPolicy::ALL {
            let mut w = World::with(&format!("switched-{}", policy.label()), policy);
            w.task(1, "pending", NONE);
            w.place(1, Place::Preparing);
            for (on, word) in [(true, "on"), (false, "off")] {
                w.store.teams[0].worktrees = on;
                w.places.has.clear();
                w.rest("Dev", false);
                assert_eq!(w.step(), [""; 0], "in a turn");
                w.rest("Dev", true);
                if on {
                    // Its task may be about to start in its own folder, which is a restart too.
                    assert_eq!(w.step(), [""; 0]);
                    w.place(1, paused("Not yet.", Help::Turn));
                }
                let restarts = w.decide();
                assert_eq!(restarts.len(), 1, "{policy:?} {on}");
                assert_eq!(restarts[0].why, format!("{}: same session, as worktrees were turned {word}", policy.label()));
                assert_eq!((restarts[0].resume.as_deref(), &restarts[0].prompt, &restarts[0].spot), (Some("Dev 1"), &None, &None), "nothing to answer");
                w.carry_out(&restarts[0]);
                assert_eq!(w.step(), [""; 0]);
            }
        }
    }

    #[test]
    fn nobody_is_moved_into_a_folder_where_a_teammate_is_at_work() {
        let mut w = World::apart("occupied", Fresh);
        let qa = ("T".to_string(), "QA".to_string());
        w.seats.get_mut(&qa).unwrap().spot = Some(tree(1));
        w.task(1, "pending", NONE);
        w.place(1, Place::Ready(tree(1)));
        for _ in 0..PATIENCE + 1 {
            assert_eq!(w.step(), [""; 0]);
        }
        // It does not wait for that with other work to do.
        w.task(2, "pending", NONE);
        w.place(2, Place::Ready(tree(2)));
        assert_eq!((w.step().len(), w.dev_in().as_str()), (1, "/w/2"));
        w.done(2);
        w.rest("QA", true);
        assert_eq!((w.step().len(), w.dev_in().as_str()), (1, "/w/1"));
        // Nor told to go on in the folder that it is in itself.
        w.done(1);
        w.dev().spot = Some(tree(1));
        w.rest("QA", false);
        w.task(1, "pending", NONE);
        assert_eq!((w.step(), w.tells()), (vec![], vec![]));
        w.rest("QA", true);
        assert_eq!((w.step().len() + w.tells().len(), w.dev_in().as_str()), (1, "/w/1"));
    }

    #[test]
    fn what_was_begun_in_the_team_folder_goes_on_there_whoever_does_it() {
        // Dev begins #1 and completes #2 without worktrees. Then they are turned on, and #1 goes to QA and #2 is reopened,
        // also after the team was started again.
        for again in [false, true] {
            let mut w = World::with(&format!("begun-by-another-{again}"), Persistent);
            w.store.teams[0].members[1] = Member::new("QA", Role::Developer);
            w.done(2);
            w.dev().at_rest = false;
            w.task(1, "in_progress", NONE);
            w.decide();
            w.store.teams[0].worktrees = true;
            (1..4).for_each(|id| w.place(id, Place::Ready(tree(id))));
            if again {
                (w.planner, w.board) = (Planner::default(), w.lists.board());
                ["T-lead", "Dev", "QA"].iter().for_each(|a| w.start(a, &format!("{a} 2")));
                w.decide();
            }
            w.task(1, "pending", serde_json::json!({ "owner": "QA-ab12" }));
            w.task(2, "pending", NONE);
            w.decide();
            w.rest("Dev", true);
            w.rest("QA", true);
            let restarts = w.decide();
            assert!(restarts.iter().all(|r| r.spot.as_ref().is_none_or(|s| s.name == "in the team folder")), "{again}: {restarts:?}");
            let told: Vec<_> = w.tells().into_iter().filter(|(agent, _)| agent != "T-lead").collect();
            assert_eq!((told, w.places.has.len()), (vec![("Dev".into(), Some("2".into())), ("QA".into(), Some("1".into()))], 0), "{again}");
            // Work that nobody has begun gets its folder.
            w.task(3, "pending", NONE);
            w.task(2, "completed", NONE);
            w.dev().at_rest = false;
            w.decide();
            w.rest("Dev", true);
            w.step();
            assert_eq!(w.dev_in(), "/w/3");
        }
    }

    #[test]
    fn a_pause_that_comes_back_is_reported_again() {
        let mut w = World::apart("comes-back", Fresh);
        let (files, git) = (paused("Task #7: uncommitted files: 3.", Help::Lead), paused("Not merged.", Help::Lead));
        w.lists.put(&w.store.teams[0], 3, "first", "completed", Some("QA-ab12"));
        w.task(1, "pending", serde_json::json!({ "blockedBy": ["3"] }));
        let told = |w: &mut World, place: &Place| {
            w.place(1, place.clone());
            w.decide();
            w.decide();
            w.tells().len()
        };
        assert_eq!([&files, &Place::Preparing, &files, &git, &files].map(|p| told(&mut w, p)), [1, 0, 0, 1, 1]);
        // It had to wait for something else meanwhile.
        for (status, news) in [("pending", 0), ("completed", 1)] {
            w.lists.put(&w.store.teams[0], 3, "first", status, Some("QA-ab12"));
            assert_eq!(told(&mut w, &files), news, "{status}");
        }
    }

    #[test]
    fn the_lead_is_told_when_the_team_waits_for_itself() {
        let mut w = World::apart("deadlock", Fresh);
        w.task(1, "pending", NONE);
        w.place(1, paused("Task #4 is not completed yet.", Help::Task("4".into())));
        w.rest("T-lead", true);
        let wait = |w: &mut World| (0..PATIENCE + 2).for_each(|_| assert_eq!(w.decide(), []));
        wait(&mut w);
        assert_eq!(w.tells(), [], "QA is at work");
        w.rest("QA", true);
        wait(&mut w);
        let text = w.planner.tells[0].2.clone();
        assert!(text.starts_with("[Crewdinator] Not started: task #1 of Dev. Task #4 is not completed yet.\nNobody in the team is at work") && text.contains("Have task #4 completed.") && !text.contains("`addBlockedBy`"), "{text}");
        assert_eq!(w.tells().len(), 1);
        wait(&mut w);
        assert_eq!(w.tells(), [], "once");
        // What it says of one that is completed, but failed its check, is enough.
        w.put(4, "four", "completed", None);
        w.place(1, paused("The work of task #4 failed its check: reopen it.", Help::Task("4".into())));
        wait(&mut w);
        let text = w.planner.tells[0].2.clone();
        assert!(text.contains("failed its check: reopen it.\nNobody in the team is at work, so that does not end by itself. The app"), "{text}");
        w.delete(4);
        w.place(1, paused("Task #4 is not completed yet.", Help::Task("4".into())));
        wait(&mut w);
        w.tells();
        // Another task that waits for the same is no news. Two that wait for each other in one worktree are something else.
        w.task(2, "pending", NONE);
        w.place(2, paused("Task #4 is not completed yet.", Help::Task("4".into())));
        wait(&mut w);
        assert_eq!(w.tells(), []);
        w.place(2, paused("QA is on task #5 in the same worktree.", Help::Turn));
        wait(&mut w);
        assert!(w.planner.tells[0].2.contains("task #2 of Dev.") && w.planner.tells[0].2.contains("`addBlockedBy`"), "{:?}", w.planner.tells);
        assert_eq!(w.tells().len(), 1);
    }

    #[test]
    fn agents_are_started_on_tasks_only_next_to_a_running_lead() {
        let mut w = World::apart("alone", Fresh);
        w.task(1, "pending", NONE);
        w.place(1, Place::Ready(tree(1)));
        let lead = w.seats.remove(&("T".to_string(), "T-lead".to_string())).unwrap();
        assert_eq!((w.step(), w.tells()), (vec![], vec![]));
        w.seats.insert(("T".into(), "T-lead".into()), Seat { exited: true, ..lead.clone() });
        assert_eq!((w.step(), w.tells()), (vec![], vec![]));
        w.seats.insert(("T".into(), "T-lead".into()), lead);
        assert_eq!(w.step().len(), 1);
    }

    #[test]
    fn the_lead_is_told_of_a_task_that_nobody_was_started_on() {
        let mut w = World::apart("nobodys", Fresh);
        w.put(1, "one", "pending", None);
        w.put(2, "two", "pending", Some("Gone"));
        w.put(3, "three", "pending", Some("T-lead"));
        w.put(4, "four", "in_progress", None);
        w.lists.write(&w.store.teams[0], 5, r#"{"id":"5","subject":"later","status":"pending","blockedBy":["1"]}"#);
        let wait = |w: &mut World| (0..PATIENCE + 2).for_each(|_| assert_eq!(w.decide(), []));
        ["Dev", "QA"].iter().for_each(|a| w.rest(a, true));
        wait(&mut w);
        assert_eq!(w.tells(), [], "the lead may be about to set the owner");
        (w.rest("T-lead", true), w.rest("QA", false));
        wait(&mut w);
        assert_eq!(w.tells(), [], "nor is QA done with what it may be about to do");
        w.rest("QA", true);
        w.decide();
        assert_eq!(w.tells(), [], "a moment later");
        wait(&mut w);
        let texts: Vec<String> = w.planner.tells.iter().map(|(.., text)| text.lines().next().unwrap().into()).collect();
        assert_eq!(texts, ["[Crewdinator] Not started: task #1. It has no owner: set one with TaskUpdate.", "[Crewdinator] Not started: task #2. Its owner Gone is not in the team: set another one with TaskUpdate."]);
        w.tells();
        wait(&mut w);
        assert_eq!(w.tells(), [], "once");
        // One reopened without an owner is for who completed it, and without worktrees the lead hands over the tasks itself.
        let mut w = World::apart("nobodys-reopened", Fresh);
        w.done(1);
        w.rest("T-lead", true);
        w.place(1, Place::Ready(tree(1)));
        w.put(1, "task 1", "pending", None);
        w.step();
        assert!(w.tells().iter().all(|(agent, _)| agent == "Dev"));
        let mut w = World::with("nobodys-off", Fresh);
        ["T-lead", "QA"].iter().for_each(|a| w.rest(a, true));
        w.put(1, "one", "pending", None);
        wait(&mut w);
        assert_eq!(w.tells(), []);
    }

    #[test]
    fn adaptive_says_when_an_agent_was_quicker_than_the_app() {
        let begin = |w: &mut World, id: u32, more: serde_json::Value| {
            w.dev().at_rest = false;
            w.decide();
            w.task(id, "in_progress", more);
            w.decide();
            w.rest("Dev", true);
            assert_eq!(w.step(), [""; 0]);
            w.planner.notes.drain(..).map(|(_, text)| text).collect::<Vec<_>>()
        };
        for policy in SessionPolicy::ALL {
            let mut w = World::with(&format!("quicker-{}", policy.label()), policy);
            assert_eq!(begin(&mut w, 1, NONE), [""; 0], "{policy:?}: the first one here");
            assert_eq!(begin(&mut w, 2, serde_json::json!({ "metadata": { "follows": "7" } })), if policy == Adaptive { vec!["Adaptive: task #2 was begun in this session before the app could start a new one"] } else { vec![] });
        }
        // One that goes on with what was done here belongs here.
        let mut w = World::with("quicker-follow-up", Adaptive);
        w.done(1);
        assert_eq!(begin(&mut w, 2, serde_json::json!({ "metadata": { "follows": "1" } })), [""; 0]);
    }

    #[test]
    fn a_verdict_is_passed_on_with_the_folder_it_was_found_in() {
        let mut w = World::with("verdict-folder", Adaptive);
        w.done(1);
        w.verdict("QA", 1, false);
        w.decide();
        assert_eq!(w.places.verdicts, [("QA".to_string(), "/at/QA".to_string(), "1".to_string(), false)]);
        assert_eq!(w.store.teams[0].worktrees, false);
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
    fn the_lead_is_told_once_of_finished_work_that_is_not_ready_to_be_merged() {
        let mut w = World::apart("unready", Persistent);
        w.done(1);
        w.planner.tells.clear();
        let news = |w: &mut World| {
            w.decide();
            std::mem::take(&mut w.planner.tells).into_iter().map(|(to, _, text)| (to.1, text)).collect::<Vec<_>>()
        };
        w.places.unready.insert("1".into(), "uncommitted files: 2".into());
        // Dev may be about to commit.
        w.rest("Dev", false);
        assert_eq!(news(&mut w), []);
        w.rest("Dev", true);
        let told = news(&mut w);
        assert!(matches!(&told[..], [(to, text)] if to == "T-lead" && text.starts_with("[Crewdinator] Task #1 of Dev is completed, but not ready to be checked or merged: uncommitted files: 2.\n")), "{told:?}");
        // Another number of files, or a turn of Dev in between, is not news.
        w.places.unready.insert("1".into(), "uncommitted files: 1".into());
        w.rest("Dev", false);
        assert_eq!(news(&mut w), []);
        w.rest("Dev", true);
        assert_eq!(news(&mut w), []);
        // Once it was put right, it is news when it comes back; but what waits for it says so itself.
        w.places.unready.clear();
        w.task(2, "pending", serde_json::json!({ "owner": "QA-ab12", "blockedBy": ["1"] }));
        w.places.places.insert("2".into(), Place::Preparing);
        assert_eq!(news(&mut w), []);
        w.places.unready.insert("1".into(), "uncommitted files: 1".into());
        assert_eq!(news(&mut w), []);
        w.places.unready.clear();
        w.delete(2);
        assert_eq!(news(&mut w), []);
        w.places.unready.insert("1".into(), "uncommitted files: 1".into());
        assert_eq!(news(&mut w).len(), 1);
    }

    #[test]
    fn a_notification_of_a_pause_goes_when_the_pause_is_over() {
        let mut w = World::apart("over", Fresh);
        w.task(1, "pending", NONE);
        w.places.places.insert("1".into(), Place::Paused { why: "Its worktree is not set up: no space left on 2.".into(), help: Help::User });
        w.decide();
        let alerts = std::mem::take(&mut w.planner.alerts);
        let [(team, text)] = &alerts[..] else { panic!("{alerts:?}") };
        assert!(w.planner.holds(team, text) && !w.planner.holds("U", text));
        w.places.places.insert("1".into(), Place::Preparing);
        w.decide();
        assert!(w.planner.holds(team, text));
        w.places.places.insert("1".into(), Place::Ready(tree(1)));
        w.decide();
        assert!(!w.planner.holds(team, text));
    }

    #[test]
    fn a_completed_task_with_the_number_of_the_one_an_agent_was_on_is_not_its_work() {
        let mut w = World::with("same-number", Fresh);
        let dev = w.dev();
        (dev.at_rest, dev.conversation) = (false, dev.session.clone());
        w.task(1, "in_progress", NONE);
        assert_eq!(w.decide(), []);
        // The list was cleared and begun again since it was last read.
        w.task(1, "completed", serde_json::json!({ "subject": "another" }));
        w.rest("Dev", true);
        w.decide();
        assert_eq!(w.remembered(), 0);
    }

    #[test]
    fn a_task_that_somebody_else_completed_is_not_the_owners_work() {
        // The lead puts it on the list as done, or marks it so while Dev has not begun it, or before Dev's first answer.
        for policy in SessionPolicy::ALL {
            for case in ["created", "marked", "no answer"] {
                let mut w = World::with(&format!("credit-{}-{case}", policy.label()), policy);
                w.rest("Dev", false);
                if case != "created" {
                    w.task(1, if case == "marked" { "pending" } else { "in_progress" }, NONE);
                    if case == "no answer" {
                        w.dev().conversation = None;
                    }
                    assert_eq!(w.decide(), []);
                }
                w.task(1, "completed", NONE);
                assert_eq!(w.decide(), []);
                w.rest("Dev", true);
                // It gets the new session all the same: the work may have been done there without the list saying so.
                let new = if policy == Fresh { vec!["Fresh: task completed, new session for the next task"] } else { vec![] };
                assert_eq!((w.step(), w.remembered()), (new.into_iter().map(String::from).collect(), 0), "{policy:?} {case}");
                // Reopened, it is like a new one.
                w.task(1, "pending", NONE);
                let went: Vec<String> = w.step();
                assert!(went.iter().all(|why| !why.contains("completed")), "{policy:?} {case}: {went:?}");
                assert_eq!(w.planner.offers(&("T".into(), "Dev".into())), []);
            }
        }
    }

    #[test]
    fn a_task_that_the_lead_began_and_completed_for_an_agent_is_the_agents_work() {
        let mut w = World::with("led", Fresh);
        // It was at rest when the task was put in progress, so it was not Dev that did that.
        assert_eq!(w.decide(), []);
        w.task(1, "in_progress", NONE);
        assert_eq!(w.decide(), []);
        // Dev does it on a message of the lead.
        let dev = w.dev();
        (dev.at_rest, dev.conversation) = (false, dev.session.clone());
        assert_eq!(w.decide(), []);
        w.task(1, "completed", NONE);
        assert_eq!(w.decide(), []);
        w.rest("Dev", true);
        assert_eq!((w.step(), w.remembered()), (vec!["Fresh: task completed, new session for the next task".to_string()], 1));
        w.task(1, "pending", NONE);
        assert_eq!(w.step(), ["Fresh: task #1 reopened, back on the session that completed it"]);
    }

    #[test]
    fn a_task_reopened_as_soon_as_it_was_completed_is_told_again() {
        for policy in SessionPolicy::ALL {
            let mut w = World::apart(&format!("at-once-{}", policy.label()), policy);
            w.task(1, "pending", NONE);
            w.place(1, Place::Ready(tree(1)));
            w.step();
            w.tells();
            w.rest("Dev", false);
            assert_eq!(w.decide(), []);
            // Begun, completed by Dev and reopened by the lead since the list was last read.
            w.planner.memory.get_mut(&("T".to_string(), "Dev".to_string())).unwrap().ended.insert("1".into());
            assert_eq!((w.decide(), w.tells()), (vec![], vec![]), "in a turn");
            w.rest("Dev", true);
            assert_eq!((w.decide(), w.tells()), (vec![], dev("1")), "{policy:?}");
            assert_eq!((w.decide(), w.tells()), (vec![], vec![]), "{policy:?}: once");
        }
    }

    #[test]
    fn a_session_that_is_not_there_any_more_gives_way_to_a_new_one_once() {
        let missing = |w: &mut World| {
            let dev = w.dev();
            (dev.missing, dev.exited, dev.at_rest, dev.conversation) = (true, true, false, None);
        };
        let mut w = World::with("missing", Fresh);
        w.done(1);
        assert_ne!(w.dev_on().0, "Dev 1");
        w.task(1, "pending", NONE);
        w.step();
        assert_eq!(w.dev_on().0, "Dev 1");
        missing(&mut w);
        let r = w.decide().pop().unwrap();
        assert_eq!((r.agent.as_str(), r.resume.clone(), r.task.as_deref(), r.why.as_str()), ("Dev", None, Some("1"), "Fresh: the session to go back to is not there any more, new session for task #1"));
        assert!(r.prompt.as_ref().unwrap().contains("Your next task is #1. This is a new session"));
        w.carry_out(&r);
        // It is on that task, and nothing goes back to the other session.
        assert_eq!((w.step(), w.remembered()), (vec![], 0));
        assert!(w.planner.memory[&("T".to_string(), "Dev".to_string())].started.contains("1"));
        missing(&mut w);
        assert_eq!(w.decide(), [], "never twice");

        // Chosen by the user for a task, that goes on too, or starts later if it has no folder yet.
        let key = ("T".to_string(), "Dev".to_string());
        for (task, why) in [(None, ""), (Some("1"), " for task #1")] {
            let mut w = World::with(&format!("missing-by-hand-{task:?}"), Persistent);
            w.task(1, "pending", NONE);
            w.step();
            w.planner.chosen(&key, task, Some(&"gone".into()));
            w.start("Dev", "gone");
            missing(&mut w);
            let r = w.decide().pop().unwrap();
            assert_eq!((r.why, r.resume, r.prompt), (format!("Persistent: the session to go back to is not there any more, new session{why}"), None, task.map(next_prompt)));
            w.carry_out(&Restart { agent: "Dev".into(), ..Restart::default() });
            missing(&mut w);
            assert_eq!(w.decide(), [], "never twice");
        }

        // By then the task can be done, a teammate's, or one that waits: the new session is not for that one.
        for (i, (status, more)) in [("completed", NONE), ("pending", serde_json::json!({ "owner": "QA-ab12" })), ("pending", serde_json::json!({ "blockedBy": ["2"] }))].into_iter().enumerate() {
            let mut w = World::with(&format!("missing-changed-{i}"), Fresh);
            w.done(1);
            w.task(2, "pending", serde_json::json!({ "owner": "QA-ab12" }));
            w.task(1, "pending", NONE);
            w.step();
            assert_eq!(w.dev_on().0, "Dev 1");
            missing(&mut w);
            w.task(1, status, more);
            let r = w.decide().pop().unwrap();
            assert_eq!((r.why.as_str(), r.task, r.prompt, r.resume), ("Fresh: the session to go back to is not there any more, new session", None, None, None), "{i}");
        }

        // Nor is one it was sent back to earlier any reason when another is not there.
        let mut w = World::with("missing-later", Fresh);
        w.done(1);
        w.task(1, "pending", NONE);
        w.step();
        w.start("Dev", "Dev later");
        missing(&mut w);
        assert_eq!(w.decide(), []);
        assert_eq!(w.session_of("1"), Some("Dev 1"));
    }

    #[test]
    fn a_task_reopened_before_the_team_was_started_again_holds_back_no_other() {
        let mut w = World::with("held", Fresh);
        w.done(1);
        let second = w.dev_on().0;
        w.done(2);
        w.task(1, "pending", NONE);
        assert_eq!(w.step(), ["Fresh: task #1 reopened, back on the session that completed it"]);
        w.task(1, "in_progress", NONE);
        assert_eq!(w.step(), [""; 0]);
        // Stop team and Start team, or New session.
        w.start("Dev", "Dev new");
        w.rest("Dev", true);
        assert_eq!(w.step(), [""; 0]);
        w.task(2, "pending", NONE);
        assert_eq!((w.step(), w.dev_on().0), (vec!["Fresh: task #2 reopened, back on the session that completed it".to_string()], second));
    }

    #[test]
    fn tasks_that_one_session_completed_are_reopened_together() {
        let mut w = World::with("together", Fresh);
        w.rest("Dev", false);
        w.task(1, "in_progress", NONE);
        w.task(3, "in_progress", NONE);
        w.step();
        w.dev().conversation = Some("Dev 1".into());
        w.task(3, "completed", NONE);
        assert_eq!(w.done(1).len(), 1);
        w.done(2);
        [1, 2, 3].iter().for_each(|id| w.task(*id, "pending", NONE));
        let r = w.decide().pop().unwrap();
        assert_eq!((r.task.as_deref(), r.resume.as_deref()), (Some("1"), Some("Dev 1")));
        let prompt = r.prompt.unwrap();
        assert!(prompt.contains("Also reopened, and completed in this session too: #3. Go on with that after #1. Also reopened: #2. Finish #1"), "{prompt}");
    }

    #[test]
    fn a_reopening_that_no_longer_applies_resumes_nothing() {
        // While Dev is busy, the task is completed again, given to QA, deleted, or replaced by another.
        let changes: [&dyn Fn(&mut World); 4] = [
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
            change(&mut w);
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

        // Nor does a verdict that was not on record yet count for the new one.
        let mut w = World::new("reused-verdict");
        w.dev_completed_one();
        w.lists.write(&w.store.teams[0], 3, "{");
        w.verdict("QA", 1, false);
        w.refresh();
        assert!(w.clear().is_empty());
        w.put(1, "one", "completed", Some("Dev-ab12"));
        w.refresh();
        assert!(w.store.checked.iter().all(|c| c.failures == 0), "{:?}", w.store.checked);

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
        w.planner.chosen(&key, None, None);
        w.carry_out(&Restart { agent: "Dev".into(), ..Restart::default() });
        assert_eq!(w.step(), [""; 0]);
        let offer = Offer { task: "1".into(), done: "1".into(), session: "Dev 1".into(), raised: false };
        assert_eq!(w.planner.offers(&key), std::slice::from_ref(&offer));
        // Taken: it is on that session, and nothing is offered any more.
        w.planner.chosen(&key, Some("1"), None);
        let restart = take_offer(&w.store.teams[0], "Dev", &offer);
        assert!(restart.resume.as_deref() == Some("Dev 1") && restart.prompt.as_ref().unwrap().contains("Task #1, which you completed in this session"));
        w.carry_out(&restart);
        assert_eq!(w.step(), [""; 0]);
        assert!(w.planner.offers(&key).is_empty());
        // What follows it belongs there too, until it is begun elsewhere.
        w.done(1);
        w.planner.chosen(&key, None, None);
        w.carry_out(&Restart { agent: "Dev".into(), ..Restart::default() });
        w.task(3, "pending", serde_json::json!({ "metadata": { "follows": "1" } }));
        assert_eq!(w.step(), [""; 0]);
        let offer = Offer { task: "3".into(), done: "1".into(), session: "Dev 1".into(), raised: false };
        assert_eq!(w.planner.offers(&key), std::slice::from_ref(&offer));
        let restart = take_offer(&w.store.teams[0], "Dev", &offer);
        assert!(restart.resume.as_deref() == Some("Dev 1") && restart.prompt.as_ref().unwrap().contains("Your next task is #3. It follows task #1"), "{restart:?}");
        w.dev().at_rest = false;
        w.task(3, "in_progress", serde_json::json!({ "metadata": { "follows": "1" } }));
        w.decide();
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
            restart_by_hand(&team, restart(), None, running, &mut HashMap::new(), &mut w.planner, &mut records.ledger(), &w.board, &mut w.places);
            assert_eq!(w.planner.verdicts, [("T".to_string(), "Dev".to_string(), String::new(), Verdict { task: "3".into(), pass: false })]);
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
            w.planner.chosen(&key, None, None);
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
            ("a permission request", vec![json!({ "type": "control_request", "request_id": "p1", "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } } })], vec![json!({ "type": "control_cancel_request", "request_id": "p1" })]),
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
                say(&[use_tool(json!({ "type": "tool_use", "id": "u1", "name": "TaskUpdate", "input": { "taskId": "1", "status": "completed" } }))]);
                say(&[json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "u1", "content": "Updated task #1 status" }] } })]);
                w.planner.collect(&running);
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
            let restart = Restart { team: "T".into(), agent: "Dev".into(), resume: resume.clone(), raised: true, why: "Why".into(), task: Some("1".into()), prompt: Some("Do #1".into()), spot: None };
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
        assert!(!reopened_prompt("1", &[], &[]).contains("Also reopened"));
        assert!(reopened_prompt("1", &[], &[&"2".into(), &"5".into()]).contains("Also reopened: #2, #5. Finish #1"));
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
    pub struct Rng(pub u64);

    impl Rng {
        pub fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % n as u64) as usize
        }

        pub fn pick<T: Clone>(&mut self, of: &[T]) -> Option<T> {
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
        /// The id of the one it waits for.
        after: Option<u32>,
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
        /// The ids of the tasks that anybody has begun.
        touched: HashSet<String>,
        /// With worktrees: what each agent has begun itself, or was told to, in its session.
        on: HashMap<(String, u32), Begun>,
        worktrees: bool,
        /// The agents started since the list was last read, and the tasks in progress then.
        fresh: HashSet<String>,
        in_progress: HashSet<u32>,
        /// What each process was told to start, as (its id, uid, how often it was reopened by then).
        told: HashSet<(u32, usize, usize)>,
        /// The pauses each lead was told of, as (its process, uid, how often it was reopened, reason).
        reported: HashSet<(u32, usize, usize, String)>,
        /// What the agents marked completed themselves, as (agent, task id), until the app sees that.
        updates: Vec<(String, String)>,
    }

    /// A task that an agent has begun.
    struct Begun {
        /// The agent was seen in a turn since. Else it looks as if somebody else put the task in progress.
        busy: bool,
        /// And the list was read since.
        known: bool,
    }

    impl Truth {
        /// The user, the lead or Git changes something about the workspaces.
        fn place_event(&mut self, w: &mut World, rng: &mut Rng) {
            if rng.below(12) == 0 {
                w.store.teams[0].worktrees ^= true;
                // Without them nothing is paused, so what is afterwards is news.
                self.reported.clear();
            }
            // The lead sets a task back, or has it wait for another one, or not any more.
            if let Some(id) = rng.pick(&self.ids(|t| t.status != "completed")).filter(|_| rng.below(3) == 0) {
                let before = rng.pick(&self.ids(|t| t.status != "completed")).filter(|b| *b != id && rng.below(2) == 0);
                let t = self.tasks.get_mut(&id).unwrap();
                (t.status, t.after) = ("pending", before);
                *self.reopened.entry(t.uid).or_default() += 1;
                self.on.retain(|(_, on), _| *on != id);
                self.write(w, rng, id);
            }
            for id in self.ids(|t| t.status != "completed") {
                if !w.places.places.contains_key(&id.to_string()) || rng.below(4) == 0 {
                    let t = &self.tasks[&id];
                    let place = match rng.below(10) {
                        0 => Place::Off,
                        1..3 => Place::Preparing,
                        3 => paused(&format!("#{id} waits for the lead."), Help::Lead),
                        4 => paused(&format!("#{id} waits for the user."), Help::User),
                        5 => paused("It waits.", Help::Turn),
                        6 => Place::Ready(Spot { cwd: w.store.teams[0].working_dir(), note: "Here".into(), name: "in the team folder".into() }),
                        // Or in the folder of another one, which may be done.
                        7 => Place::Ready(tree(t.uid.saturating_sub(1) as u32)),
                        _ => Place::Ready(tree(t.uid as u32)),
                    };
                    // After a pause the agent is told again, and the lead when it comes back.
                    if matches!(place, Place::Paused { .. }) {
                        self.told.retain(|(_, uid, _)| *uid != t.uid);
                    }
                    self.reported.retain(|(_, uid, ..)| *uid != t.uid);
                    w.place(id, place);
                }
            }
        }

        /// The task `id` is deleted: another one may take its id.
        fn forget(w: &mut World, id: u32) {
            w.places.places.remove(&id.to_string());
            w.places.has.remove(&id.to_string());
        }

        /// The agent goes on with the task, unless it was quicker than the app.
        fn begin(&mut self, agent: &str, id: u32) {
            if self.tasks.get(&id).is_some_and(|t| t.status != "completed") {
                self.on.insert((agent.into(), id), Begun { busy: true, known: true });
            }
        }

        /// The agent, on `seat`, is told to start the task.
        fn tell(&mut self, agent: &str, seat: &Seat, id: u32, uid: usize) {
            let new = self.told.insert((seat.pid, uid, self.reopened.get(&uid).copied().unwrap_or_default()));
            assert!(new, "{agent} was told of #{id} twice");
            self.begin(agent, id);
        }
        fn write(&mut self, w: &World, rng: &mut Rng, id: u32) {
            let t = &self.tasks[&id];
            let owner = t.owner.map(|o| format!("{o}{}", ["-ab12", "-71d1", ""][rng.below(3)]));
            let metadata = t.follows.map(|id| serde_json::json!({ "follows": id.to_string() }));
            let after: Vec<String> = t.after.iter().map(u32::to_string).collect();
            let task = serde_json::json!({ "id": id.to_string(), "subject": t.subject, "status": t.status, "owner": owner, "metadata": metadata, "blockedBy": after });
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
            let Some(seat) = w.seats.get_mut(&("T".into(), agent.into())).filter(|s| !s.exited) else { return };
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
                    // One that somebody else put in progress already looks the same after that, and what is in progress when
                    // an agent is first seen may be somebody else's doing.
                    if self.tasks[&id].status == "pending" && !self.fresh.contains(agent) && !self.in_progress.contains(&id) {
                        self.on.entry((agent.into(), id)).or_insert(Begun { busy: false, known: false });
                    }
                    seat.conversation = Some(session.clone());
                    seat.context = [None, Some(20_000), Some(20_000), Some(200_000)][rng.below(4)];
                    let t = self.tasks.get_mut(&id).unwrap();
                    (t.status, t.owner) = ("in_progress", Some(agent));
                    // Sometimes done before anybody looked.
                    if rng.below(if adaptive { 2 } else { 4 }) == 0 {
                        t.status = "completed";
                        self.updates.push((agent.into(), id.to_string()));
                        seat.at_rest = adaptive;
                        self.completed.insert((t.uid, agent.into(), session));
                        self.on.retain(|(_, on), _| *on != id);
                    }
                    self.write(w, rng, id);
                }
                1 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status == "in_progress" && t.owner == Some(agent))) else { return };
                    let Some(session) = seat.session.clone().filter(|_| !seat.at_rest) else { return };
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.status = "completed";
                    // It can also be the lead that notes what the agent did.
                    if rng.below(4) > 0 {
                        self.updates.push((agent.into(), id.to_string()));
                    }
                    seat.at_rest = adaptive;
                    self.completed.insert((t.uid, agent.into(), session));
                    self.on.retain(|(_, on), _| *on != id);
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
                    // One can be put on the list as done: its owner knows nothing of it.
                    let status = ["pending", "pending", "pending", "completed"][rng.below(4)];
                    self.tasks.insert(id, Real { uid: self.uids, subject: self.subject(rng, id), status, owner, follows: None, after: None });
                    if status == "completed" {
                        self.touched.insert(id.to_string());
                    }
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
                    // What waits for it is held up again, and starts again after it.
                    let waiting: Vec<usize> = self.tasks.values().filter(|t| t.after == Some(id)).map(|t| t.uid).collect();
                    self.told.retain(|(_, uid, _)| !waiting.contains(uid));
                    self.reported.retain(|(_, uid, ..)| !waiting.contains(uid));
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
                        Self::forget(w, id);
                        self.on.retain(|(_, on), _| *on != id);
                        self.tasks.remove(&id);
                        self.broken.remove(&id);
                        w.planner.verdicts.retain(|(.., v)| v.task != id.to_string());
                        self.updates.retain(|(_, on)| *on != id.to_string());
                    }
                    if self.tasks.is_empty() {
                        self.next_id = 0;
                    }
                }
                18 => {
                    if *displayed == 0 && w.board.can_clear(&w.store.teams[0]) {
                        assert!(w.clear().is_empty());
                        (w.places.places, w.places.has, self.on) = Default::default();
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
                    let mut r = Restart { agent: agent.into(), resume: session.clone(), ..Restart::default() };
                    if let Some(seat) = w.seats.get(&key) {
                        let (team, spot) = (w.store.teams[0].clone(), seat.spot.clone());
                        w.planner.settle(&team, &mut r, &w.seats, &w.board, &mut w.places);
                        assert!(r.spot.is_none() || folder(&team, r.spot.as_ref()) == folder(&team, spot.as_ref()));
                    }
                    // Or started again where it was.
                    if session.is_none() || w.seats.get(&key).is_none_or(|s| s.conversation != session) {
                        w.planner.chosen(&key, None, None);
                    }
                    // What the planner had not seen yet it takes for the lead's.
                    self.on.retain(|(on, _), begun| on != agent || begun.known);
                    self.restart(w, agent, session, w.planner.raised(&key), true, r.spot);
                }
                21 => {
                    // Stop team, or Start team.
                    if w.seats.is_empty() {
                        self.begun.clear();
                        self.on.clear();
                        for agent in ["T-lead", "Dev", "QA"] {
                            let raised = w.planner.raised(&("T".into(), agent.into()));
                            self.restart(w, agent, None, raised, true, None);
                        }
                    } else {
                        // After a last look, as the app has.
                        self.collect(w);
                        self.look(w, *displayed);
                        w.planner.record(&mut w.store, &w.board, &w.seats, &mut w.places);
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
                self.on.retain(|(agent, _), _| *agent != r.agent);
            }
            self.begun.extend(r.task.clone().map(|id| (r.agent.clone(), id)));
            self.touched.extend(r.task.clone());
            self.restart(w, &r.agent, r.resume, r.raised, at_rest, r.spot);
            if let Some(id) = r.task.and_then(|id| id.parse().ok()) {
                let begun = r.why.contains("goes on");
                self.begin(&r.agent, id);
                // It goes on with that one, else it is told to start it.
                if let Some(uid) = self.tasks.get(&id).map(|t| t.uid).filter(|_| self.worktrees && !begun) {
                    let seat = w.seats[&("T".to_string(), r.agent.clone())].clone();
                    self.tell(&r.agent, &seat, id, uid);
                }
            }
        }

        fn restart(&mut self, w: &mut World, agent: &str, session: Option<String>, raised: bool, at_rest: bool, spot: Option<Spot>) {
            w.pids += 1;
            self.fresh.insert(agent.into());
            let worktrees = w.store.teams[0].worktrees;
            w.seats.insert(("T".into(), agent.into()), Seat { pid: w.pids, conversation: session.clone(), session, at_rest, raised, spot, worktrees, ..Seat::default() });
        }

        /// Checks where the agents go and what they are told of, with the workspaces that were there before.
        fn check_places(&mut self, w: &mut World, seats: &Seats, had: &HashSet<String>, restarts: &[Restart], real: &std::collections::BTreeMap<u32, Real>) {
            let team = w.store.teams[0].clone();
            let place = |id: &str| if team.worktrees || had.contains(id) { w.places.places.get(id).cloned().unwrap_or(Place::Off) } else { Place::Off };
            // Begun in the team folder before it could have a folder of its own.
            self.touched.extend(self.begun.iter().map(|(_, id)| id.clone()));
            let touched = self.touched.clone();
            // One that has to wait is left, and begun anew after that.
            if w.board.valid(&team).is_some() {
                self.on.retain(|(_, id), _| !real.get(id).and_then(|t| t.after).is_some_and(|id| real.get(&id).is_some_and(|t| t.status != "completed")));
            }
            let begun_there = |id: &str| team.worktrees && !had.contains(id) && (real[&id.parse().unwrap()].status == "in_progress" || touched.contains(id));
            let goes_to = |id: &str, spot: Option<&Spot>| match (place(id), spot) {
                (Place::Ready(at), Some(spot)) if at == *spot => {}
                (Place::Off, None) => {}
                (_, Some(spot)) if spot.name == "in the team folder" && begun_there(id) => {}
                (place, spot) => panic!("#{id} is started in {spot:?}, not in {place:?}"),
            };
            // One agent at a time in each folder but the team's.
            let taken = |agent: &str, cwd: &str| {
                let there = |((_, name), s): (&(String, String), &Seat)| name != agent && !s.at_rest && !s.exited && folder(&team, s.spot.as_ref()) == cwd;
                cwd != team.working_dir() && seats.iter().any(there)
            };
            for r in restarts {
                assert!(!taken(&r.agent, &folder(&team, r.spot.as_ref())), "{} joins a teammate: {}", r.agent, r.why);
                match &r.task {
                    Some(id) => goes_to(id, r.spot.as_ref()),
                    None => assert_eq!(r.spot, None, "{}", r.why),
                }
                let seat = &seats[&("T".to_string(), r.agent.clone())];
                let here = folder(&team, seat.spot.as_ref());
                // Nor is it held to a folder that a teammate is at work in.
                if folder(&team, r.spot.as_ref()) == here || taken(&r.agent, &here) {
                    continue;
                }
                for ((_, id), _) in self.on.iter().filter(|((agent, id), b)| *agent == r.agent && b.known && real.get(id).is_some_and(|t| t.status == "in_progress" && t.owner.is_some_and(|o| o == r.agent))) {
                    let home = match place(&id.to_string()) {
                        // It goes back to where it was begun before.
                        _ if begun_there(&id.to_string()) && (here == team.working_dir() || r.task.as_ref() == Some(&id.to_string())) => Some(team.working_dir()),
                        Place::Ready(at) => Some(at.cwd),
                        Place::Off => Some(team.working_dir()),
                        // It is left for another one meanwhile.
                        Place::Paused { .. } => continue,
                        Place::Preparing => None,
                    };
                    assert!(home.is_some_and(|home| home != here), "#{id} is under way in {here}: {}", r.why);
                }
            }
            for ((_, agent), task, text) in std::mem::take(&mut w.planner.tells) {
                let seat = seats[&("T".to_string(), agent.clone())].clone();
                let Some(id) = task else {
                    assert_eq!(agent, "T-lead");
                    let Some((tasks, why)) = text.strip_prefix("[Crewdinator] Not started: ").map(|t| t.split_once(". ").unwrap()) else { continue };
                    for id in tasks.split('#').skip(1).map(|t| t.split([' ', ',']).next().unwrap().parse::<u32>().unwrap()) {
                        let uid = real[&id].uid;
                        let reopened = self.reopened.get(&uid).copied().unwrap_or_default();
                        assert!(self.reported.insert((seat.pid, uid, reopened, why.into())), "#{id} reported twice: {why}");
                    }
                    continue;
                };
                assert!(seat.at_rest && restarts.iter().all(|r| r.agent != agent), "{agent} is not there to be told of #{id}");
                let here = folder(&team, seat.spot.as_ref());
                let there = matches!(place(&id), Place::Ready(at) if at.cwd == here) || begun_there(&id) && here == team.working_dir();
                assert!(there, "{agent} was told of #{id} in {here}, which is in {:?}", place(&id));
                assert!(!taken(&agent, &here), "{agent} was told of #{id} next to a teammate");
                let id = id.parse().unwrap();
                self.tell(&agent, &seat, id, real[&id].uid);
            }
        }

        /// Reads the lists.
        fn look(&mut self, w: &mut World, displayed: usize) {
            w.board.refresh(&w.store.teams, displayed, &w.seats, &HashMap::from([("T".into(), "ab12".into())]));
            w.record_sessions();
            if w.board.valid(&w.store.teams[0]).is_some() {
                self.taken = self.tasks.iter().map(|(id, t)| (*id, t.subject.clone())).collect();
                self.in_progress = self.ids(|t| t.status == "in_progress").into_iter().collect();
            }
        }

        fn collect(&mut self, w: &mut World) {
            for (agent, id) in self.updates.drain(..) {
                w.planner.memory.entry(("T".into(), agent)).or_default().ended.insert(id);
            }
        }

        /// One refresh of the app, checking each restart against what really happened. Returns (resumed, new) sessions.
        fn refresh(&mut self, w: &mut World, rng: &mut Rng, displayed: usize) -> (usize, usize) {
            let scans = |w: &World| [0, 1].map(|i| w.lists.scans(&w.store.teams[i]));
            let before = scans(w);
            let mut seats = w.seats.clone();
            self.collect(w);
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
            let whole = w.board.valid(&w.store.teams[0]).is_some();
            self.on.retain(|(agent, id), begun| {
                begun.busy |= seats.get(&("T".to_string(), agent.clone())).is_some_and(|s| !s.at_rest);
                let read = whole && real.get(id).is_some_and(|t| t.status == "in_progress" && t.owner == Some(if agent == "Dev" { "Dev" } else { "QA" }));
                begun.known |= read && begun.busy;
                begun.known || !read
            });
            if whole {
                self.fresh.clear();
                self.in_progress = real.iter().filter(|(_, t)| t.status == "in_progress").map(|(id, _)| *id).collect();
            }
            let had = w.places.has.clone();
            let restarts = w.planner.decide(&mut w.store, &w.board, &seats, &mut w.places);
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
            self.check_places(w, &seats, &had, &restarts, &real);
            let mut restarted = HashSet::new();
            let mut counts = (0, 0);
            for r in restarts {
                assert!(restarted.insert(r.agent.clone()), "{} restarted twice", r.agent);
                let seat = &seats[&("T".to_string(), r.agent.clone())];
                assert!(seat.at_rest || seat.missing);
                let task = r.task.as_ref().map(|id| &real[&id.parse::<u32>().unwrap()]);
                let open = |t: &Real| t.status != "completed" && t.owner.is_none_or(|o| o == r.agent);
                assert!(task.is_none_or(open), "#{:?} is not {}'s to go on with", r.task, r.agent);
                // Idle, with a prompt that says how the team worked before.
                let moved = seat.missing || r.raised != seat.raised || folder(&team, r.spot.as_ref()) != folder(&team, seat.spot.as_ref()) || seat.worktrees != team.worktrees;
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
                        if policy == Fresh && team.escalate_to.is_empty() && !self.worktrees {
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
                // Claude does not have every session any more.
                if let Some(session) = r.resume.clone().filter(|_| rng.below(3) == 0) {
                    self.begun.retain(|(agent, _)| *agent != r.agent);
                    self.on.retain(|(agent, _), _| *agent != r.agent);
                    self.touched.extend(r.task);
                    self.restart(w, &r.agent, Some(session), r.raised, false, r.spot);
                    let seat = w.seats.get_mut(&("T".to_string(), r.agent)).unwrap();
                    (seat.conversation, seat.exited, seat.missing) = (None, true, true);
                    continue;
                }
                let resumed = r.resume.is_some();
                self.carry_out(w, r, !resumed);
            }
            counts
        }

        /// Everybody comes to rest and nothing else happens: each event was good for one restart, and the agents are on
        /// the models they belong on.
        fn settle(&mut self, w: &mut World, displayed: usize) {
            let mut acted: HashMap<String, usize> = HashMap::new();
            // Turned off, an agent that comes back to the team folder is then where the rules without worktrees apply.
            let limit = if self.worktrees && !w.store.teams[0].worktrees { 2 } else { 1 };
            // One whose session is not there first gets a new one.
            let lost: HashSet<String> = w.seats.iter().filter(|(_, s)| s.missing).map(|((_, agent), _)| agent.clone()).collect();
            let more = usize::from(!lost.is_empty());
            let rounds = if self.worktrees { PATIENCE as usize + 3 } else { 2 } + more;
            for round in 0..rounds {
                w.seats.values_mut().for_each(|s| s.at_rest = !s.exited);
                self.collect(w);
                w.board.refresh(&w.store.teams, displayed, &w.seats, &HashMap::from([("T".into(), "ab12".into())]));
                w.record_sessions();
                let (seats, had, real) = (w.seats.clone(), w.places.has.clone(), self.tasks.clone());
                let restarts = w.planner.decide(&mut w.store, &w.board, &seats, &mut w.places);
                assert!(round <= more || restarts.is_empty() || self.worktrees && round + 1 < rounds, "restarted again: {restarts:?}");
                let told: Vec<String> = w.planner.tells.iter().filter(|(_, task, _)| task.is_some()).map(|((_, agent), ..)| agent.clone()).collect();
                for agent in restarts.iter().map(|r| r.agent.clone()).chain(told) {
                    let times = acted.entry(agent.clone()).or_default();
                    *times += 1;
                    assert!(*times <= limit + usize::from(lost.contains(&agent)), "{agent} got more than one restart or message: {restarts:?}");
                }
                self.on.values_mut().for_each(|b| b.known = b.busy);
                self.check_places(w, &seats, &had, &restarts, &real);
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
                // One that waits for a folder waits on the model it is on.
                if self.worktrees {
                    // Whatever can start has started.
                    let free = |t: &&&Task| !t.waits(&list.tasks) && matches!(w.places.places.get(&t.id), Some(Place::Ready(_)) | None);
                    let off = open.iter().any(|t| matches!(w.places.places.get(&t.id), Some(Place::Off)) || !w.places.has.contains(&t.id));
                    let started = &w.planner.memory[&(team.name.clone(), m.name.clone())].started;
                    let mine = open_tasks(&w.store, team, list, &m.name);
                    let waits = mine.iter().any(|t| matches!(w.places.places.get(&t.id), Some(Place::Preparing)));
                    let on_it = mine.iter().any(|t| started.contains(&t.id) && !t.waits(&list.tasks));
                    // Those that the user started without the lead are the user's.
                    let alone = !w.seats.contains_key(&(team.name.clone(), team.lead_name()));
                    assert!(alone || off || waits || on_it || !mine.iter().any(|t| free(&t)), "{} is left without {mine:?}", m.name);
                    continue;
                }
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
    fn sequences(policy: SessionPolicy, escalate_to: &str, worktrees: bool) -> (usize, usize, usize) {
        let (mut resumed, mut new, mut raised) = (0, 0, 0);
        for seed in 0..1000 {
            let mut rng = Rng(seed);
            let mut w = World::new(&format!("sequences-{}-{escalate_to}-{worktrees}", policy.label()));
            let team = &mut w.store.teams[0];
            team.worktrees = worktrees;
            (team.sessions, team.escalate_to, team.lead_model) = (policy, escalate_to.into(), "sonnet".into());
            if seed % 2 == 1 {
                team.members[1].model = "haiku".into();
            }
            w.lists.put(&w.store.teams[1], 1, "of the other team", "pending", None);
            w.seats.values_mut().for_each(|s| s.session = None);
            let (mut truth, mut displayed) = (Truth { worktrees, ..Truth::default() }, 0);
            for _ in 0..150 {
                if worktrees && rng.below(4) == 0 {
                    truth.place_event(&mut w, &mut rng);
                }
                match rng.below(10) {
                    0..4 => truth.agent_event(&mut w, &mut rng),
                    4..6 => truth.other_event(&mut w, &mut rng, &mut displayed),
                    _ => {
                        let (r, n) = truth.refresh(&mut w, &mut rng, displayed);
                        resumed += r;
                        new += n;
                        if (w.judged() || worktrees) && rng.below(8) == 0 {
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
        let (resumed, new, raised) = sequences(Fresh, "opus", false);
        assert!(resumed > 500 && new > 1000 && raised > 100, "{resumed} resumed, {new} new sessions, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_persistent_sessions() {
        let (resumed, _, raised) = sequences(Persistent, "opus", false);
        assert!(resumed > 100 && raised > 100, "{resumed} resumed, {raised} moved up");
        assert_eq!(sequences(Persistent, "", false), (0, 0, 0), "without escalation nothing restarts");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_adaptive_sessions() {
        let (resumed, new, raised) = sequences(Adaptive, "opus", false);
        assert!(resumed > 50 && new > 1000 && raised > 100, "{resumed} resumed, {new} new sessions, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_adaptive_sessions_and_no_escalation() {
        let (resumed, new, raised) = sequences(Adaptive, "", false);
        assert!(resumed > 50 && new > 1000 && raised == 0, "{resumed} resumed, {new} new sessions");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_worktrees() {
        let (resumed, new, _) = sequences(Fresh, "", true);
        assert!(resumed > 500 && new > 1000, "{resumed} resumed, {new} new sessions");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_worktrees_and_persistent_sessions() {
        let (resumed, _, raised) = sequences(Persistent, "opus", true);
        assert!(resumed > 200 && raised > 50, "{resumed} resumed, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_with_worktrees_and_adaptive_sessions() {
        let (resumed, new, raised) = sequences(Adaptive, "opus", true);
        assert!(resumed > 100 && new > 500 && raised > 50, "{resumed} resumed, {new} new sessions, {raised} moved up");
    }

    #[test]
    fn a_thousand_scripted_sequences_resume_no_wrong_session() {
        let (resumed, new, _) = sequences(Fresh, "", false);
        // The sequences do reach what they check.
        assert!(resumed > 500 && new > 1000, "{resumed} resumed, {new} new sessions");
    }
}
