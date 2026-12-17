//! Team secrets: teams.json keeps only their names, the values live in the OS keychain under the team's id.
//! Agents read them with `crewloom secret get <name>`.

use crate::team::{Store, Team};

/// The keychain service every entry is filed under; the account is `<team id>/<secret name>`.
const SERVICE: &str = "crewloom";

/// Set on every agent the app starts: the id of its team, so `secret get` reads that team's secrets only.
pub const TEAM_ENV: &str = "CREWLOOM_TEAM";

/// Where secret values are kept; tests use an in-memory one instead of the real keychain.
pub trait SecretStore {
    fn set(&self, team_id: &str, name: &str, value: &str) -> Result<(), String>;
    /// None when there is no such entry.
    fn get(&self, team_id: &str, name: &str) -> Result<Option<String>, String>;
    /// Succeeds when there was no such entry.
    fn delete(&self, team_id: &str, name: &str) -> Result<(), String>;
}

/// The OS keychain.
pub struct Keychain;

impl Keychain {
    fn entry(team_id: &str, name: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(SERVICE, &format!("{team_id}/{name}")).map_err(keychain_error)
    }
}

fn keychain_error(e: keyring::Error) -> String {
    format!("OS keychain: {e}")
}

impl SecretStore for Keychain {
    fn set(&self, team_id: &str, name: &str, value: &str) -> Result<(), String> {
        Self::entry(team_id, name)?.set_password(value).map_err(keychain_error)
    }

    fn get(&self, team_id: &str, name: &str) -> Result<Option<String>, String> {
        match Self::entry(team_id, name)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keychain_error(e)),
        }
    }

    fn delete(&self, team_id: &str, name: &str) -> Result<(), String> {
        match Self::entry(team_id, name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keychain_error(e)),
        }
    }
}

/// Moves every team's secrets from the keychain service `old` to this one; returns the first failure.
pub fn migrate_service(old: &str, store: &Store) -> Result<(), String> {
    let mut first = Ok(());
    for team in &store.teams {
        for name in &team.secrets {
            let moved = (|| {
                let legacy = keyring::Entry::new(old, &format!("{}/{name}", team.id)).map_err(keychain_error)?;
                match legacy.get_password() {
                    Ok(value) => Keychain.set(&team.id, name, &value)?,
                    Err(keyring::Error::NoEntry) => return Ok(()),
                    Err(e) => return Err(keychain_error(e)),
                }
                legacy.delete_credential().map_err(keychain_error)
            })();
            if let Err(e) = moved
                && first.is_ok()
            {
                first = Err(format!("secret {name} of {}: {e}", team.name));
            }
        }
    }
    first
}

/// Names agents type on a command line: letters, digits, `_`, `-` and `.`, at most 64.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Stores `value` as the team's secret `name`, adding the name to the team if it is new.
pub fn put(store: &dyn SecretStore, team: &mut Team, name: &str, value: &str) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!("\"{name}\" is not a valid secret name: use letters, digits, _, - and ."));
    }
    store.set(&team.id, name, value)?;
    if !team.secrets.iter().any(|s| s == name) {
        team.secrets.push(name.into());
    }
    Ok(())
}

/// Removes the team's secret `name` from the keychain and the team.
pub fn remove(store: &dyn SecretStore, team: &mut Team, name: &str) -> Result<(), String> {
    store.delete(&team.id, name)?;
    team.secrets.retain(|s| s != name);
    Ok(())
}

/// Removes every secret of a team that is being deleted; returns the first failure but tries them all.
pub fn remove_all(store: &dyn SecretStore, team: &Team) -> Result<(), String> {
    team.secrets.iter().map(|name| store.delete(&team.id, name)).fold(Ok(()), Result::and)
}

/// The team a `secret` command acts for: the one the app started the agent in (TEAM_ENV), else the team the
/// SessionStart hook gives sessions in `cwd`. An agent of one team never resolves to another.
pub fn caller_team<'a>(store: &'a Store, team_env: Option<&str>, cwd: &str) -> Result<&'a Team, String> {
    match team_env.filter(|id| !id.is_empty()) {
        Some(id) => store.teams.iter().find(|t| t.id == id).ok_or_else(|| "this agent's team no longer exists".to_string()),
        None => store.team_for_dir(cwd).ok_or_else(|| format!("no Crewloom team applies to {cwd}")),
    }
}

/// The value of the team's secret `name`.
pub fn fetch(store: &dyn SecretStore, team: &Team, name: &str) -> Result<String, String> {
    let unknown = || {
        let known = if team.secrets.is_empty() { "it has none".to_string() } else { format!("it has: {}", team.secrets.join(", ")) };
        format!("team \"{}\" has no secret named \"{name}\" ({known})", team.name)
    };
    if !team.secrets.iter().any(|s| s == name) {
        return Err(unknown());
    }
    store.get(&team.id, name)?.ok_or_else(|| format!("secret \"{name}\" is missing from the OS keychain; set it again in Crewloom"))
}

/// How agents call this binary; its full path, so it works without it being on PATH.
pub fn command() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "crewloom".into());
    if exe.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) { exe } else { format!("'{}'", exe.replace('\'', r"'\''")) }
}

/// `crewloom secret get <name>` / `crewloom secret list`: prints the value (only) or the names.
/// Returns the process exit code.
pub fn cli(args: &[String]) -> i32 {
    let usage = "usage: crewloom secret get <name> | crewloom secret list";
    let store = Store::load();
    let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    let team = match caller_team(&store, std::env::var(TEAM_ENV).ok().as_deref(), &cwd) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("crewloom secret: {e}");
            return 1;
        }
    };
    match args {
        [cmd, name] if cmd == "get" => match fetch(&Keychain, team, name) {
            Ok(value) => {
                // No newline: the value is exactly what was stored, for pipes as well as $(…).
                print!("{value}");
                0
            }
            Err(e) => {
                eprintln!("crewloom secret: {e}");
                1
            }
        },
        [cmd] if cmd == "list" => {
            for name in &team.secrets {
                println!("{name}");
            }
            0
        }
        _ => {
            eprintln!("{usage}");
            2
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    pub struct Memory(pub RefCell<HashMap<(String, String), String>>);

    impl SecretStore for Memory {
        fn set(&self, team_id: &str, name: &str, value: &str) -> Result<(), String> {
            self.0.borrow_mut().insert((team_id.into(), name.into()), value.into());
            Ok(())
        }
        fn get(&self, team_id: &str, name: &str) -> Result<Option<String>, String> {
            Ok(self.0.borrow().get(&(team_id.into(), name.into())).cloned())
        }
        fn delete(&self, team_id: &str, name: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(&(team_id.into(), name.into()));
            Ok(())
        }
    }

    #[test]
    fn names_are_shell_safe() {
        assert!(valid_name("GITHUB_TOKEN") && valid_name("db.pass-2"));
        assert!(!valid_name("") && !valid_name("a b") && !valid_name("$(x)") && !valid_name("a/b") && !valid_name(&"x".repeat(65)));
    }

    #[test]
    fn values_stay_out_of_the_team_and_are_keyed_by_team_id() {
        let mem = Memory::default();
        let mut a = Team::new("A");
        let mut b = Team::new("B");
        assert_ne!(a.id, b.id);
        put(&mem, &mut a, "TOKEN", "hunter2").unwrap();
        put(&mem, &mut a, "TOKEN", "hunter3").unwrap();
        put(&mem, &mut b, "TOKEN", "other").unwrap();
        assert_eq!(a.secrets, ["TOKEN"]);
        assert!(!serde_json::to_string(&a).unwrap().contains("hunter"));
        assert_eq!(fetch(&mem, &a, "TOKEN").unwrap(), "hunter3");
        assert_eq!(fetch(&mem, &b, "TOKEN").unwrap(), "other");
        assert!(put(&mem, &mut a, "bad name", "x").is_err());
        assert_eq!(a.secrets, ["TOKEN"]);
    }

    #[test]
    fn unknown_and_missing_secrets_are_clear_errors() {
        let mem = Memory::default();
        let mut team = Team::new("T");
        assert!(fetch(&mem, &team, "X").unwrap_err().contains("has no secret named \"X\" (it has none)"));
        put(&mem, &mut team, "A", "1").unwrap();
        assert!(fetch(&mem, &team, "X").unwrap_err().contains("it has: A"));
        // Named in teams.json but gone from the keychain.
        mem.0.borrow_mut().clear();
        assert!(fetch(&mem, &team, "A").unwrap_err().contains("missing from the OS keychain"));
    }

    #[test]
    fn removing_a_secret_or_team_clears_the_keychain() {
        let mem = Memory::default();
        let mut team = Team::new("T");
        put(&mem, &mut team, "A", "1").unwrap();
        put(&mem, &mut team, "B", "2").unwrap();
        remove(&mem, &mut team, "A").unwrap();
        assert_eq!(team.secrets, ["B"]);
        assert_eq!(mem.0.borrow().len(), 1);
        remove_all(&mem, &team).unwrap();
        assert!(mem.0.borrow().is_empty());
    }

    #[test]
    fn agents_only_resolve_their_own_team() {
        let mut a = Team::new("A");
        a.directory = "/src/a".into();
        let b = Team::new("B");
        let store = Store { teams: vec![a, b], ..Store::default() };
        let (a_id, b_id) = (store.teams[0].id.clone(), store.teams[1].id.clone());
        // The app's agents carry their team id, whatever their cwd.
        assert_eq!(caller_team(&store, Some(&b_id), "/src/a").unwrap().name, "B");
        assert_eq!(caller_team(&store, Some(&a_id), "/elsewhere").unwrap().name, "A");
        // A stale id never falls back to another team.
        assert!(caller_team(&store, Some("gone"), "/src/a").is_err());
        // Terminal sessions get the team of their directory, as with the SessionStart hook.
        assert_eq!(caller_team(&store, None, "/src/a/x").unwrap().name, "A");
        assert_eq!(caller_team(&store, Some(""), "/other").unwrap().name, "B");
    }
}
