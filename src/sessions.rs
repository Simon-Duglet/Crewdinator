//! The session manager: decides when an agent goes on to another session, and restarts it. The planner works only on
//! what it is given, so it runs in tests without agents.
use crate::Running;
use crate::chat_log::Log;
use crate::ledger::Ledger;
use crate::runner::{Agent, Entry, Status};
use crate::tasks::{Board, List, Task};
use crate::team::{Store, Team};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What the planner knows of a running agent.
pub struct Seat {
    /// Its process: another one means the agent was restarted.
    pub pid: u32,
    pub session: Option<String>,
    pub at_rest: bool,
    pub exited: bool,
}

/// The running agents by (team, agent), as in `Running`.
pub type Seats = HashMap<(String, String), Seat>;

/// What each running agent is doing now.
pub fn seats(running: &Running) -> Seats {
    let seat = |a: &Agent| Seat { pid: a.pid(), session: a.session_id(), at_rest: a.at_rest(), exited: a.status() == Status::Exited };
    running.iter().map(|(k, a)| (k.clone(), seat(a))).collect()
}

/// An agent to restart under its name.
#[derive(Debug, PartialEq)]
pub struct Restart {
    pub team: String,
    pub agent: String,
    /// The session to go back to; None = a new one.
    pub resume: Option<String>,
    /// The reason, shown in the agent's chat.
    pub why: String,
    /// What to tell the agent once it is back.
    pub prompt: Option<String>,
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
}

impl Planner {
    /// Which members to restart, once per refresh. A completion is on record in `store` before its owner is restarted.
    pub fn decide(&mut self, store: &mut Store, board: &Board, seats: &Seats) -> Vec<Restart> {
        self.record(store, board, seats);
        self.plan(store, board, seats)
    }

    /// Records the session that completed each task, and notes the tasks that were reopened. A team whose list is stale
    /// waits, but who completes what is noted: the agent may have been restarted by the time the list is whole again.
    fn record(&mut self, store: &mut Store, board: &Board, seats: &Seats) {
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
                if memory.pid.replace(seat.pid) != Some(seat.pid) {
                    (memory.since, memory.finished) = (self.refresh, None);
                }
                if whole {
                    memory.finished.get_or_insert_with(|| finished_by(list, &key.1));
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
            let Some(before) = self.seen.insert(team.name.clone(), seen) else { continue };
            for task in &list.tasks {
                let was = before.was_done(&task.id);
                if task.done() && (!was || before.open.contains_key(&task.id)) {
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
        }
    }

    /// Which members to restart now, each at most once. A member at rest whose completed task was reopened goes back
    /// to the session that completed it: the lead's message may come while it restarts and fail, so it is pointed at
    /// the task. One that completed a task gets a new session, so the next task doesn't pay for the old context.
    fn plan(&mut self, store: &Store, board: &Board, seats: &Seats) -> Vec<Restart> {
        let mut restarts = Vec::new();
        for team in &store.teams {
            let Some(list) = board.valid(team) else { continue };
            for m in &team.members {
                let key = (team.name.clone(), m.name.clone());
                let Some(seat) = seats.get(&key) else { continue };
                let memory = self.memory.entry(key).or_default();
                let done = finished_by(list, &m.name);
                let finished = memory.finished.get_or_insert_with(|| done.clone());
                // A reopened task counts as new when it is completed again.
                finished.retain(|id| done.contains(id));
                // None once it is completed again, deleted or handed to someone else.
                let session_for = |id: &String| {
                    let task = list.tasks.iter().find(|t| t.id == *id && !t.done())?;
                    resume_target(store, team, task).filter(|(agent, _)| *agent == m.name).map(|(_, session)| session)
                };
                memory.reopened.retain(|id| session_for(id).is_some());
                memory.back_for.take_if(|id| session_for(id).is_none());
                if !seat.at_rest {
                    continue;
                }
                let new = !done.is_subset(finished);
                memory.finished = Some(done);
                // It is not taken off a reopened task for the next one before it is done with it.
                let next = (new || memory.back_for.is_none()) && !memory.reopened.is_empty();
                if !next && !new {
                    continue;
                }
                memory.back_for = next.then(|| memory.reopened.remove(0));
                let (resume, why, prompt) = match &memory.back_for {
                    Some(id) => {
                        let session = session_for(id);
                        if seat.session == session {
                            continue;
                        }
                        let why = format!("Task #{id} reopened: back on the session that completed it");
                        (session, why, Some(reopened_prompt(id, &memory.reopened)))
                    }
                    None => (None, "Task completed: new session for the next task".into(), None),
                };
                restarts.push(Restart { team: team.name.clone(), agent: m.name.clone(), resume, why, prompt });
            }
        }
        restarts
    }

    /// Clears the team's task list and returns the ids of the tasks that remain, as `Board::clear`. Which sessions
    /// completed the deleted ones is forgotten: the ids may start over, and a new task #1 must not resume the session
    /// that did the old one.
    pub fn clear(&mut self, store: &mut Store, board: &mut Board, team: &Team) -> std::io::Result<Vec<String>> {
        let mut tasks = board.list(team).map(|l| l.tasks.clone()).unwrap_or_default();
        let left = board.clear(team)?;
        tasks.retain(|t| left.contains(&t.id));
        store.keep_tasks(&team.name, &tasks);
        if let Some(seen) = self.seen.get_mut(&team.name) {
            seen.completed.retain(|id, _| left.contains(id));
        }
        if left.is_empty() {
            self.seen.remove(&team.name);
            self.memory.retain(|(t, _), _| *t != team.name);
        }
        Ok(left)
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

/// Restarts one agent, the only way an agent is restarted. Its chat stays on screen, or `chat` replaces it (a past
/// conversation), with the reason below. The rest of the team keeps running; if it was stopped, only this agent
/// starts.
pub fn restart_seat(team: &Team, r: Restart, chat: Option<Log>, running: &mut Running, tags: &mut HashMap<String, String>, ledger: &mut Ledger) {
    let team_running = running.keys().any(|(t, _)| *t == team.name);
    let tag = tags.get(&team.name).filter(|_| team_running).cloned().unwrap_or_else(crate::new_tag);
    let key = (team.name.clone(), r.agent);
    let old = running.remove(&key);
    let mut chat = chat.or_else(|| old.as_ref().map(|a| a.log(Log::fork))).unwrap_or_default();
    if let Some(old) = &old {
        ledger.leave(&key, old);
        ledger.restarted(team, &key.1);
    }
    // Stop the old session first: two sessions must not share the name.
    drop(old);
    chat.push(Entry::Tool(r.why));
    if let Some(mut agent) = crate::start_seat(team, &key.1, &tag, r.resume.as_deref()) {
        agent.preload(chat);
        if let Some(prompt) = &r.prompt {
            agent.send(prompt, &[]);
        }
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
            self.seats.insert(("T".into(), agent.into()), Seat { pid: self.pids, session: Some(session.into()), at_rest: false, exited: false });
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
            self.board.refresh(&self.store.teams, 0, &self.seats, &HashMap::from([("T".into(), "ab12".into())]));
            self.record_sessions();
            self.planner.decide(&mut self.store, &self.board, &self.seats).into_iter().map(|r| (r.agent, r.resume)).collect()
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
        let restart = Restart { team: "T".into(), agent: "Gone".into(), resume: None, why: String::new(), prompt: None };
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
    }

    impl Truth {
        fn write(&mut self, w: &World, rng: &mut Rng, id: u32) {
            let t = &self.tasks[&id];
            let owner = t.owner.map(|o| format!("{o}{}", ["-ab12", "-71d1", ""][rng.below(3)]));
            w.put(id, &t.subject, t.status, owner.as_deref());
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
                    let t = self.tasks.get_mut(&id).unwrap();
                    (t.status, t.owner) = ("in_progress", Some(agent));
                    // Sometimes done before anybody looked.
                    if rng.below(4) == 0 {
                        t.status = "completed";
                        self.completed.insert((t.uid, agent.into(), session));
                    }
                    self.write(w, rng, id);
                }
                1 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status == "in_progress" && t.owner == Some(agent))) else { return };
                    let Some(session) = seat.session.clone().filter(|_| !seat.at_rest) else { return };
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.status = "completed";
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
                    self.tasks.insert(id, Real { uid: self.uids, subject: self.subject(rng, id), status: "pending", owner });
                    self.write(w, rng, id);
                }
                4..16 => {
                    let Some(id) = rng.pick(&self.ids(|t| t.status == "completed")) else { return };
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.status = ["pending", "in_progress"][rng.below(2)];
                    if rng.below(3) == 0 {
                        t.owner = [None, Some("Dev"), Some("QA")][rng.below(3)];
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
                    self.restart(w, agent, session, true);
                }
                21 => {
                    // Stop team, or Start team.
                    if w.seats.is_empty() {
                        ["T-lead", "Dev", "QA"].iter().for_each(|a| self.restart(w, a, None, true));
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

        fn restart(&mut self, w: &mut World, agent: &str, session: Option<String>, at_rest: bool) {
            w.pids += 1;
            w.seats.insert(("T".into(), agent.into()), Seat { pid: w.pids, session, at_rest, exited: false });
        }

        /// One refresh of the app, checking each restart against what really happened. Returns (resumed, new) sessions.
        fn refresh(&mut self, w: &mut World, rng: &mut Rng, displayed: usize) -> (usize, usize) {
            let scans = |w: &World| [0, 1].map(|i| w.lists.scans(&w.store.teams[i]));
            let before = scans(w);
            let mut seats: Seats =
                w.seats.iter().map(|(k, s)| (k.clone(), Seat { pid: s.pid, session: s.session.clone(), at_rest: s.at_rest, exited: false })).collect();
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

            let mut restarted = HashSet::new();
            let mut counts = (0, 0);
            for r in restarts {
                assert!(restarted.insert(r.agent.clone()), "{} restarted twice", r.agent);
                let seat = &seats[&("T".to_string(), r.agent.clone())];
                assert!(seat.at_rest);
                if let Some(session) = &r.resume {
                    let id: u32 = r.why.strip_prefix("Task #").and_then(|t| t.split(' ').next()).unwrap().parse().unwrap();
                    let t = &real[&id];
                    assert!(self.completed.contains(&(t.uid, r.agent.clone(), session.clone())), "#{id} was not completed by {session}");
                    assert!(t.status != "completed" && t.owner.is_none_or(|o| o == r.agent), "#{id} is not {}'s to go on with", r.agent);
                    assert_ne!(seat.session.as_ref(), Some(session));
                    let resumed = self.resumed.entry(t.uid).or_default();
                    *resumed += 1;
                    assert!(*resumed <= self.reopened[&t.uid], "#{id} resumed more often than it was reopened");
                    counts.0 += 1;
                } else {
                    assert!(real.values().any(|t| t.status == "completed" && t.owner == Some(if r.agent == "Dev" { "Dev" } else { "QA" })));
                    counts.1 += 1;
                }
                let resumed = r.resume.is_some();
                self.restart(w, &r.agent, r.resume, !resumed);
            }
            counts
        }
    }

    #[test]
    fn a_thousand_scripted_sequences_resume_no_wrong_session() {
        let (mut resumed, mut new) = (0, 0);
        for seed in 0..1000 {
            let mut rng = Rng(seed);
            let mut w = World::new("sequences");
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
                    }
                }
            }
        }
        // The sequences do reach what they check.
        assert!(resumed > 500 && new > 1000, "{resumed} resumed, {new} new sessions");
    }
}
