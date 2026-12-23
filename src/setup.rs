use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::{fs, io};

pub const TEAMS_VAR: &str = "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS";
pub const PLUGIN_DIRS_VAR: &str = "CLAUDE_CODE_PLUGIN_DIRS";

/// Where the bundled mod is written, so the install doesn't depend on the repo staying in place.
pub fn mod_dir() -> String {
    crate::team::data_dir().join("mod").display().to_string()
}

/// Where older builds loaded the mod from; dropped from the plugin dirs on install.
const STALE_MOD_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/mod");

/// The app's earlier names, the latest first, as in its files and as shown: its data dir, keychain service, task list
/// prefix, menu entry and icon go by them.
pub const LEGACY_NAMES: [(&str, &str); 2] = [("crewloom", "Crewloom"), ("claude-factory", "Claude Factory")];

/// The data dir of the app under each of its earlier names.
pub fn legacy_data_dirs() -> impl Iterator<Item = PathBuf> {
    let home = dirs::home_dir().expect("no home directory");
    LEGACY_NAMES.iter().map(move |(name, _)| home.join(format!(".{name}")))
}

const MOD_FILES: [(&str, &str); 3] = [
    (".claude-plugin/plugin.json", include_str!("../mod/.claude-plugin/plugin.json")),
    ("hooks/hooks.json", include_str!("../mod/hooks/hooks.json")),
    ("hooks/register.js", include_str!("../mod/hooks/register.js")),
];

/// Writes the mod bundled in this binary to mod_dir(), so it always matches the binary.
pub fn write_mod() -> io::Result<()> {
    let dir = PathBuf::from(mod_dir());
    for (name, text) in MOD_FILES {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, text)?;
    }
    Ok(())
}

fn settings_path() -> PathBuf {
    dirs::home_dir().expect("no home directory").join(".claude/settings.json")
}

/// True when agent teams are on and the mod is loaded for every session.
pub fn is_installed() -> bool {
    let Ok(text) = fs::read_to_string(settings_path()) else { return false };
    let Ok(settings) = serde_json::from_str::<Value>(&text) else { return false };
    let env = &settings["env"];
    env[TEAMS_VAR] == "1" && env[PLUGIN_DIRS_VAR].as_str().is_some_and(|d| d.split(crate::os::PATH_LIST_SEP).any(|p| p == mod_dir()))
}

/// Turns agent teams on and loads the mod in every session, keeping the rest of the user's settings.
pub fn install() -> io::Result<()> {
    let path = settings_path();
    let original = fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut settings: Value = serde_json::from_str(&original).map_err(io::Error::other)?;
    let legacy: Vec<String> = legacy_data_dirs().map(|d| d.join("mod").display().to_string()).collect();
    let stale: Vec<&str> = legacy.iter().map(String::as_str).chain([STALE_MOD_DIR]).collect();
    patch(&mut settings, &mod_dir(), &stale);
    if path.exists() {
        fs::copy(&path, path.with_extension("json.bak-crewdinator"))?;
    } else {
        // Claude Code has never run on this machine.
        fs::create_dir_all(path.parent().unwrap())?;
    }
    fs::write(&path, serde_json::to_string_pretty(&settings)? + "\n")
}

fn patch(settings: &mut Value, mod_dir: &str, stale: &[&str]) {
    let root = settings.as_object_mut().expect("settings.json is not an object");
    let env = root.entry("env").or_insert_with(|| Value::Object(Map::new()));
    let env = env.as_object_mut().expect("settings.json env is not an object");
    env.insert(TEAMS_VAR.into(), "1".into());
    let dirs = env.get(PLUGIN_DIRS_VAR).and_then(Value::as_str).unwrap_or("");
    let mut dirs: Vec<&str> = dirs.split(crate::os::PATH_LIST_SEP).filter(|d| !d.is_empty() && !stale.contains(d)).collect();
    if !dirs.contains(&mod_dir) {
        dirs.push(mod_dir);
    }
    env.insert(PLUGIN_DIRS_VAR.into(), dirs.join(&crate::os::PATH_LIST_SEP.to_string()).into());
}

/// Moves what is in the data dir `old` to `new`, except teams.json. The folders of Git worktrees stay: Git and the
/// conversations held in them go by where they are. The mod and the live sessions are written anew. Can be done again after
/// it failed half way.
fn move_data(old: &Path, new: &Path) -> io::Result<()> {
    let worktrees = Path::new("worktrees");
    fs::create_dir_all(new.join(worktrees))?;
    for dir in [Path::new(""), worktrees] {
        for entry in fs::read_dir(old.join(dir)).into_iter().flatten() {
            let (path, name) = entry.map(|e| (e.path(), e.file_name()))?;
            let stays = if dir == worktrees { path.is_dir() } else { ["mod", "live", "worktrees", "teams.json"].iter().any(|n| name == *n) };
            if !stays {
                fs::rename(&path, new.join(dir).join(name))?;
            }
        }
    }
    Ok(())
}

/// Carries an install under an earlier name over, once: the teams' task lists, its data dir (teams, history, usage), and
/// the mod's entry in Claude's settings. teams.json goes last and tells that all of it is done: after an error the app is
/// not to start, and goes on from there the next time. Returns what to show in the status line.
pub fn migrate_from_legacy() -> Result<Option<String>, String> {
    let new = crate::team::data_dir();
    let earlier = LEGACY_NAMES.iter().zip(legacy_data_dirs()).find(|(_, dir)| dir.join("teams.json").is_file());
    let Some(((name, shown), old)) = earlier.filter(|_| !new.join("teams.json").exists()) else { return Ok(None) };
    let failed = |what: String, e: io::Error| format!("Could not move your {shown} teams: {what}: {e}. Close {shown} and what else uses {}, then start again.", old.display());
    let store: crate::team::Store = fs::read_to_string(old.join("teams.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    // Claude Code keeps each task list in ~/.claude/tasks/<list id>, and the id starts with the app's name.
    let tasks = dirs::home_dir().expect("no home directory").join(".claude").join("tasks");
    for team in &store.teams {
        let list = team.task_list_id();
        let legacy = tasks.join(list.replacen(crate::team::TASK_LIST_PREFIX, name, 1));
        if legacy.is_dir() && !tasks.join(&list).exists() {
            fs::rename(&legacy, tasks.join(&list)).map_err(|e| failed(legacy.display().to_string(), e))?;
        }
    }
    move_data(&old, &new).map_err(|e| failed(old.display().to_string(), e))?;
    let legacy_mod = old.join("mod").display().to_string();
    let uses_legacy_mod = fs::read_to_string(settings_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|s| s["env"][PLUGIN_DIRS_VAR].as_str().is_some_and(|d| d.split(crate::os::PATH_LIST_SEP).any(|p| p == legacy_mod)));
    if uses_legacy_mod {
        write_mod().and_then(|()| install()).map_err(|e| failed(settings_path().display().to_string(), e))?;
    }
    fs::rename(old.join("teams.json"), new.join("teams.json")).map_err(|e| failed("teams.json".into(), e))?;
    // What the app wrote there itself; the folder stays when it holds worktrees.
    let _ = (fs::remove_dir_all(old.join("mod")), fs::remove_dir_all(old.join("live")), fs::remove_dir(old.join("worktrees")), fs::remove_dir(&old));
    Ok(Some(format!("Moved your {shown} teams to {}", new.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patch_keeps_existing_settings_and_is_idempotent() {
        let mut s = json!({ "model": "opus", "env": { "FOO": "1", PLUGIN_DIRS_VAR: "/other" } });
        patch(&mut s, "/m", &["/old"]);
        patch(&mut s, "/m", &["/old"]);
        assert_eq!(s["model"], "opus");
        assert_eq!(s["env"]["FOO"], "1");
        assert_eq!(s["env"][TEAMS_VAR], "1");
        assert_eq!(s["env"][PLUGIN_DIRS_VAR], "/other:/m");
    }

    #[test]
    fn patch_drops_every_stale_dir() {
        let mut s = json!({ "env": { PLUGIN_DIRS_VAR: "/a:/old:/legacy" } });
        patch(&mut s, "/m", &["/old", "/legacy"]);
        assert_eq!(s["env"][PLUGIN_DIRS_VAR], "/a:/m");
    }

    #[test]
    fn the_data_moves_also_when_it_failed_half_way_and_git_worktrees_stay_where_git_knows_them() {
        let root = std::env::temp_dir().join(format!("crewdinator-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (old, new) = (root.join("old"), root.join("new"));
        let write = |dir: &Path, file: &str| {
            fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
            fs::write(dir.join(file), file).unwrap();
        };
        let moved = ["setup.json", "usage/a.json", "worktrees/a.json"];
        let stay = ["teams.json", "mod/hooks/hooks.json", "worktrees/a/task-1/.git"];
        moved.iter().chain(&stay).for_each(|file| write(&old, file));
        // Something is in the way of the usage.
        write(&new, "usage/other.json");
        assert!(move_data(&old, &new).is_err());
        assert!(old.join("usage/a.json").is_file() && old.join("teams.json").is_file());

        fs::remove_dir_all(new.join("usage")).unwrap();
        move_data(&old, &new).unwrap();
        assert!(moved.iter().all(|f| new.join(f).is_file() && !old.join(f).exists()));
        assert!(stay.iter().all(|f| old.join(f).is_file() && !new.join(f).exists()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn patch_creates_env() {
        let mut s = json!({});
        patch(&mut s, "/m", &["/old"]);
        assert_eq!(s["env"][PLUGIN_DIRS_VAR], "/m");
    }
}
