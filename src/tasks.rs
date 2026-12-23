use crate::sessions::Seats;
use crate::team::Team;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};

/// One entry of a Claude Code shared task list: `~/.claude/tasks/<list id>/<id>.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub subject: String,
    #[serde(default)]
    pub description: String,
    pub status: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// What agents attached to the task with TaskCreate or TaskUpdate; null when they attached nothing.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

impl Task {
    pub fn in_progress(&self) -> bool {
        self.status == "in_progress"
    }

    pub fn done(&self) -> bool {
        self.status == "completed"
    }

    /// The task id an agent put in the metadata under `name`.
    pub fn linked(&self, name: &str) -> Option<String> {
        let value = &self.metadata[name];
        let id = value.as_str().map_or_else(|| value.as_u64().map(|n| n.to_string()), |s| Some(s.trim().trim_start_matches('#').into()));
        id.filter(|id| !id.is_empty())
    }

    /// Whether it waits for another task on `list`.
    pub fn waits(&self, list: &[Task]) -> bool {
        list.iter().any(|t| !t.done() && self.blocked_by.contains(&t.id))
    }
}

/// A team's task list as of one refresh, shared by everything that shows it or decides from it.
#[derive(Clone, Debug, Default)]
pub struct List {
    /// In id order. An owner that is one of the team's seats is its plain name, whatever launch tag the file has.
    pub tasks: Vec<Task>,
    /// Never the same for two different contents, whatever the team; 0 = never read whole.
    pub version: u64,
    /// Why the last read was partial; `tasks` is then the last whole list, and nothing may be decided from it.
    pub stale: Option<String>,
    /// What could be read of a stale list, only to see who completes what: a task that is not in it may still exist.
    pub partial: Vec<Task>,
}

/// Every team's list, read once per refresh. Nothing else reads the task files.
pub struct Board {
    /// `~/.claude/tasks`.
    root: PathBuf,
    /// The lists read at the last refresh, by (team id, list id), so a renamed team never shows the list of its old name.
    lists: HashMap<(String, String), Arc<List>>,
    /// Each team's list as of its last whole read, kept while the team is not read, for when it next reads partially.
    whole: HashMap<(String, String), Arc<List>>,
    versions: u64,
    /// The ids of the teams whose last Clear failed and whose list was not read whole since.
    clear_failed: HashSet<String>,
}

impl Board {
    pub fn new(root: PathBuf) -> Self {
        Self { root, lists: HashMap::new(), whole: HashMap::new(), versions: 0, clear_failed: HashSet::new() }
    }

    /// The team's list; None until it is first read.
    pub fn list(&self, team: &Team) -> Option<&Arc<List>> {
        self.lists.get(&(team.id.clone(), team.task_list_id()))
    }

    /// The team's list if it can be decided from: read whole at the last refresh.
    pub fn valid(&self, team: &Team) -> Option<&Arc<List>> {
        self.list(team).filter(|l| l.stale.is_none())
    }

    /// Reads the lists of the teams that run, are displayed or have a remote link, once each. The others' are then unread.
    pub fn refresh(&mut self, teams: &[Team], displayed: usize, seats: &Seats, tags: &HashMap<String, String>) {
        self.lists.clear();
        self.whole.retain(|k, _| teams.iter().any(|t| t.id == k.0 && t.task_list_id() == k.1));
        for (i, team) in teams.iter().enumerate() {
            let linked = team.remote.mode != crate::remote::Mode::Off;
            if i != displayed && !linked && !seats.keys().any(|(t, _)| *t == team.name) {
                continue;
            }
            let key = (team.id.clone(), team.task_list_id());
            let last = self.whole.get(&key).cloned().unwrap_or_default();
            let (mut tasks, stale) = read(&self.root.join(&key.1));
            // Agents set themselves as owner under their tagged session name, of this launch or an earlier one.
            let tag = tags.get(&team.name).map_or("", String::as_str);
            for t in &mut tasks {
                // An empty owner is a task given back.
                let owner = t.owner.take().filter(|o| !o.is_empty());
                t.owner = owner.map(|o| crate::seat_of(team, &o, tag).unwrap_or(o));
            }
            if stale.is_some() {
                let list = List { tasks: last.tasks.clone(), version: last.version, stale, partial: tasks };
                self.lists.insert(key, Arc::new(list));
                continue;
            }
            self.clear_failed.remove(&team.id);
            let version = if last.version > 0 && last.tasks == tasks {
                last.version
            } else {
                self.versions += 1;
                self.versions
            };
            let list = Arc::new(List { tasks, version, ..List::default() });
            self.whole.insert(key.clone(), list.clone());
            self.lists.insert(key, list);
        }
    }

    /// Whether Clear may be offered: not after one that failed, until the list was read whole again.
    pub fn can_clear(&self, team: &Team) -> bool {
        !self.clear_failed.contains(&team.id)
    }

    /// Deletes every task of the team's list and returns the ids of those that remain; Err when the list cannot be
    /// opened. Any other file Claude keeps there (such as its lock) is left alone. The list is then unread until the
    /// next refresh.
    pub fn clear(&mut self, team: &Team) -> io::Result<Vec<String>> {
        let key = (team.id.clone(), team.task_list_id());
        self.lists.remove(&key);
        let left = files(&self.root.join(team.task_list_id())).map(|files| {
            let kept = |p: &PathBuf| fs::remove_file(p).is_err_and(|e| e.kind() != io::ErrorKind::NotFound);
            let mut left: Vec<PathBuf> = files.into_iter().filter(kept).collect();
            left.sort();
            left.iter().filter_map(|p| Some(p.file_stem()?.to_string_lossy().into_owned())).collect::<Vec<_>>()
        });
        // Not opened: nothing was deleted, so what was last read is still the last whole list.
        if left.is_ok() {
            self.whole.remove(&key);
        }
        if !left.as_ref().is_ok_and(Vec::is_empty) {
            self.clear_failed.insert(team.id.clone());
        }
        left
    }
}

#[cfg(test)]
thread_local! {
    /// How often each list's folder was read, so tests can check that a refresh reads it once.
    pub static SCANS: std::cell::RefCell<HashMap<PathBuf, usize>> = Default::default();
}

/// The tasks of the list in `dir` that could be read, and if not all of them could, why.
fn read(dir: &Path) -> (Vec<Task>, Option<String>) {
    #[cfg(test)]
    SCANS.with_borrow_mut(|s| *s.entry(dir.into()).or_default() += 1);
    let paths = match files(dir) {
        Ok(paths) => paths,
        Err(e) => return (Vec::new(), Some(e.to_string())),
    };
    let (mut tasks, mut why) = (Vec::new(), None);
    for path in paths {
        match fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
            Ok(task) => tasks.push(task),
            Err(e) => why = Some(format!("{}: {e}", path.file_name().unwrap_or_default().display())),
        }
    }
    tasks.sort_by_key(|t: &Task| (t.id.parse::<u64>().unwrap_or(u64::MAX), t.id.clone()));
    (tasks, why)
}

/// The task files in `dir`; none when Claude has not created it yet.
fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let paths = entries.map(|e| Ok(e?.path())).collect::<io::Result<Vec<_>>>()?;
    Ok(paths.into_iter().filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sessions::Seat;

    /// Task lists in a temporary folder, removed at the end of the test.
    pub struct Lists(PathBuf);

    impl Lists {
        pub fn new(test: &str) -> Self {
            let root = std::env::temp_dir().join(format!("crewdinator-tasks-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            Self(root)
        }

        pub fn board(&self) -> Board {
            Board::new(self.0.clone())
        }

        pub fn dir(&self, team: &Team) -> PathBuf {
            self.0.join(team.task_list_id())
        }

        pub fn write(&self, team: &Team, id: impl std::fmt::Display, text: &str) {
            fs::create_dir_all(self.dir(team)).unwrap();
            fs::write(self.dir(team).join(format!("{id}.json")), text).unwrap();
        }

        pub fn put(&self, team: &Team, id: impl std::fmt::Display, subject: &str, status: &str, owner: Option<&str>) {
            let task = serde_json::json!({ "id": id.to_string(), "subject": subject, "description": "", "status": status, "owner": owner, "blocks": [], "blockedBy": [] });
            self.write(team, id, &task.to_string());
        }

        /// How often the team's list was read.
        pub fn scans(&self, team: &Team) -> usize {
            SCANS.with_borrow(|s| s.get(&self.dir(team)).copied().unwrap_or(0))
        }
    }

    impl Drop for Lists {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ids(list: &List) -> Vec<&str> {
        list.tasks.iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn a_partial_read_keeps_the_last_whole_list() {
        let lists = Lists::new("partial");
        let teams = [Team::new("T")];
        let t = &teams[0];
        let mut board = lists.board();
        let mut read = || {
            board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
            (board.list(t).unwrap().clone(), board.valid(t).is_some())
        };
        // Claude has not created the folder yet: a list with nothing on it.
        let (list, valid) = read();
        assert!(valid && list.tasks.is_empty() && list.version > 0);

        lists.put(t, 2, "two", "pending", None);
        lists.put(t, 10, "ten", "pending", None);
        let (whole, _) = read();
        assert_eq!(ids(&whole), ["2", "10"]);
        assert_ne!(whole.version, list.version);
        assert_eq!(read().0.version, whole.version, "nothing changed");

        // Caught while Claude writes it.
        lists.write(t, 10, r#"{"id":"10","subj"#);
        lists.put(t, 11, "eleven", "pending", None);
        let (partial, valid) = read();
        assert!(!valid && partial.stale.as_ref().unwrap().starts_with("10.json: "), "{:?}", partial.stale);
        assert_eq!((&partial.tasks, partial.version), (&whole.tasks, whole.version));
        assert_eq!(partial.partial.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["2", "11"]);
        lists.put(t, 10, "ten", "completed", None);
        let (list, valid) = read();
        assert!(valid && list.stale.is_none() && list.version > whole.version);
        assert_eq!(ids(&list), ["2", "10", "11"]);

        // A file that cannot be read at all.
        fs::create_dir(lists.dir(t).join("12.json")).unwrap();
        let (partial, valid) = read();
        assert!(!valid && partial.stale.as_ref().unwrap().starts_with("12.json: ") && partial.tasks == list.tasks);
    }

    #[test]
    fn the_last_whole_list_is_kept_while_another_team_is_displayed() {
        let lists = Lists::new("kept");
        let mut teams = vec![Team::new("A"), Team::new("B")];
        let mut board = lists.board();
        let show = |board: &mut Board, teams: &[Team], i: usize| board.refresh(teams, i, &Seats::new(), &HashMap::new());
        lists.put(&teams[0], 1, "one", "pending", None);
        show(&mut board, &teams, 0);
        let whole = board.list(&teams[0]).unwrap().clone();
        lists.write(&teams[0], 2, "{");
        for at in ["A", "B", "A"] {
            let i = teams.iter().position(|t| t.name == at).unwrap();
            show(&mut board, &teams, i);
            // Unread while B is displayed, so that coming back reads it again.
            assert_eq!(board.list(&teams[0]).is_some(), i == 0);
        }
        let list = board.list(&teams[0]).unwrap();
        assert!(list.stale.is_some() && list.tasks == whole.tasks && list.version == whole.version);
        // Emptied by Clear: not what an unreadable folder falls back on.
        assert!(board.clear(&teams[0]).unwrap().is_empty());
        lists.write(&teams[0], 1, "{");
        show(&mut board, &teams, 0);
        assert!(board.list(&teams[0]).unwrap().tasks.is_empty());
        teams.remove(0);
        show(&mut board, &teams, 0);
        assert_eq!(board.whole.len(), 1, "a deleted team's list is dropped");
    }

    #[test]
    fn a_list_that_was_never_read_whole_has_no_tasks_to_decide_from() {
        let lists = Lists::new("never");
        let teams = [Team::new("T")];
        let mut board = lists.board();
        lists.put(&teams[0], 1, "one", "pending", None);
        lists.write(&teams[0], 2, "");
        board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
        let list = board.list(&teams[0]).unwrap();
        assert!(list.version == 0 && list.tasks.is_empty() && list.stale.is_some());
        // A folder that cannot be opened is not a missing one.
        fs::remove_dir_all(lists.dir(&teams[0])).unwrap();
        fs::write(lists.dir(&teams[0]), "").unwrap();
        board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
        assert!(board.valid(&teams[0]).is_none());
    }

    #[test]
    fn owners_read_as_plain_seat_names_and_metadata_is_kept() {
        let lists = Lists::new("owners");
        let mut team = Team::new("T");
        team.members.push(crate::team::Member::new("Dev", crate::team::Role::Developer));
        let owners = [("1", "Dev-ab12"), ("2", "Dev-71d1"), ("3", "T-lead-ab12"), ("4", "Someone-else"), ("6", "")];
        owners.iter().for_each(|(id, owner)| lists.put(&team, id, "s", "pending", Some(owner)));
        lists.write(&team, 5, r#"{"id":"5","subject":"s","status":"pending","metadata":{"qa":"fail"}}"#);
        let mut board = lists.board();
        board.refresh(std::slice::from_ref(&team), 0, &Seats::new(), &HashMap::from([("T".into(), "ab12".into())]));
        let tasks = &board.valid(&team).unwrap().tasks;
        let read: Vec<Option<&str>> = tasks.iter().map(|t| t.owner.as_deref()).collect();
        assert_eq!(read, [Some("Dev"), Some("Dev"), Some("T-lead"), Some("Someone-else"), None, None]);
        assert!(tasks[0].metadata.is_null());
        assert_eq!(tasks[4].metadata["qa"], "fail");
    }

    #[test]
    fn a_refresh_reads_once_the_teams_on_screen_running_or_linked() {
        let lists = Lists::new("teams");
        let mut teams = ["A", "B", "Running", "Linked"].map(Team::new);
        teams[3].remote.mode = crate::remote::Mode::Worker;
        teams.iter().for_each(|t| lists.put(t, 1, &t.name, "pending", None));
        // Two agents, one team: still one read.
        let seat = |name: &str| (("Running".to_string(), name.to_string()), Seat { pid: 1, at_rest: true, ..Seat::default() });
        let seats = Seats::from([seat("Dev"), seat("QA")]);
        let mut board = lists.board();
        board.refresh(&teams, 0, &seats, &HashMap::new());
        assert_eq!(teams.each_ref().map(|t| lists.scans(t)), [1, 0, 1, 1]);
        let subject = |board: &Board, t: &Team| board.list(t).map(|l| l.tasks[0].subject.clone());
        assert_eq!(subject(&board, &teams[0]).as_deref(), Some("A"));
        // Switched to B: nothing to show until it is read, and never A's list.
        assert_eq!(subject(&board, &teams[1]), None);
        let a = board.list(&teams[0]).unwrap().version;
        board.refresh(&teams, 1, &seats, &HashMap::new());
        assert_eq!(teams.each_ref().map(|t| lists.scans(t)), [1, 1, 2, 2]);
        assert_eq!(subject(&board, &teams[1]).as_deref(), Some("B"));
        assert_ne!(board.list(&teams[1]).unwrap().version, a);
        assert_eq!(subject(&board, &teams[0]), None);
        // Renamed: it now has another list.
        teams[1].name = "C".into();
        assert_eq!(subject(&board, &teams[1]), None);
    }

    #[test]
    fn clear_empties_only_that_teams_list_and_leaves_claudes_own_files() {
        let lists = Lists::new("clear");
        let teams = ["A", "B"].map(Team::new);
        for t in &teams {
            (1..4).for_each(|id| lists.put(t, id, "s", "pending", None));
            [".lock", ".highwatermark"].iter().for_each(|f| fs::write(lists.dir(t).join(f), "3").unwrap());
        }
        let mut board = lists.board();
        board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
        assert_eq!(board.clear(&teams[0]).unwrap(), Vec::<String>::new());
        assert!(board.list(&teams[0]).is_none() && board.can_clear(&teams[0]));
        assert_eq!(fs::read_dir(lists.dir(&teams[0])).unwrap().count(), 2);
        assert_eq!(fs::read_dir(lists.dir(&teams[1])).unwrap().count(), 5);
        board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
        assert!(board.valid(&teams[0]).unwrap().tasks.is_empty());
        // A team that has no folder yet has nothing left either.
        assert!(board.clear(&Team::new("New")).unwrap().is_empty());
    }

    #[test]
    fn a_failed_clear_names_what_remains_and_waits_for_a_whole_read() {
        let lists = Lists::new("clear-failed");
        let teams = [Team::new("A")];
        let t = &teams[0];
        let mut board = lists.board();
        let refresh = |board: &mut Board| board.refresh(&teams, 0, &Seats::new(), &HashMap::new());
        lists.put(t, 1, "one", "pending", None);
        // A folder cannot be deleted as a file, on any system.
        let stuck = lists.dir(t).join("2.json");
        fs::create_dir(&stuck).unwrap();
        refresh(&mut board);
        assert!(board.can_clear(t), "a list that cannot be read whole can be cleared");
        assert_eq!(board.clear(t).unwrap(), ["2"]);
        assert!(!board.can_clear(t));
        refresh(&mut board);
        assert!(!board.can_clear(t), "still not read whole");
        fs::remove_dir(&stuck).unwrap();
        lists.put(t, 2, "two", "pending", None);
        refresh(&mut board);
        assert!(board.can_clear(t));
        assert_eq!(ids(board.valid(t).unwrap()), ["2"]);
        // The folder itself cannot be opened.
        fs::remove_dir_all(lists.dir(t)).unwrap();
        fs::write(lists.dir(t), "").unwrap();
        assert!(board.clear(t).is_err() && !board.can_clear(t));
        refresh(&mut board);
        assert_eq!(ids(board.list(t).unwrap()), ["2"], "nothing was deleted: still the last whole list");
    }
}
