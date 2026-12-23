//! The MCP servers an agent can load, and the `claude` flags that limit it to some of them.
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// One MCP server Claude Code would load in a directory.
#[derive(Clone, Debug)]
pub struct Server {
    pub name: String,
    /// "user", "local", "project" or "claude.ai".
    pub source: &'static str,
    /// The server's entry in its config file; None for claude.ai connectors, which only Claude Code can start.
    pub config: Option<Value>,
}

impl Server {
    fn connector(&self) -> bool {
        self.config.is_none()
    }
}

/// The servers a session started in `cwd` loads: user and local scope from ~/.claude.json, project scope from
/// `cwd`/.mcp.json, and the claude.ai connectors this account has connected. A later scope wins a name clash.
pub fn available(cwd: &str) -> Vec<Server> {
    let home = dirs::home_dir().unwrap_or_default();
    let read = |p: &Path| fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    from_configs(&read(&home.join(".claude.json")), &read(&Path::new(cwd).join(".mcp.json")), cwd)
}

/// `available`, re-read at most every few seconds: the UI asks every frame and ~/.claude.json can be large.
pub fn available_cached(cwd: &str) -> Vec<Server> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(String, Instant, Vec<Server>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    match &*cache {
        Some((dir, at, list)) if dir == cwd && at.elapsed() < Duration::from_secs(5) => list.clone(),
        _ => {
            let list = available(cwd);
            *cache = Some((cwd.into(), Instant::now(), list.clone()));
            list
        }
    }
}

fn from_configs(claude_json: &Value, mcp_json: &Value, cwd: &str) -> Vec<Server> {
    let mut out: Vec<Server> = Vec::new();
    let mut add = |servers: &Value, source: &'static str| {
        for (name, config) in servers.as_object().into_iter().flatten() {
            out.retain(|s| s.name != *name);
            out.push(Server { name: name.clone(), source, config: Some(config.clone()) });
        }
    };
    add(&claude_json["mcpServers"], "user");
    add(&mcp_json["mcpServers"], "project");
    let cwd = cwd.trim_end_matches(crate::os::is_sep);
    // Claude keys Windows projects with forward slashes ("C:/src/app").
    let projects = &claude_json["projects"];
    let local = if projects[cwd].is_null() { &projects[cwd.replace('\\', "/")] } else { &projects[cwd] };
    add(&local["mcpServers"], "local");
    for name in claude_json["claudeAiMcpEverConnected"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !out.iter().any(|s| s.name == name) {
            out.push(Server { name: name.into(), source: "claude.ai", config: None });
        }
    }
    out
}

/// What limits or adds to the MCP servers of a session; the default changes nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args {
    /// Flags without secrets: every local user can read a command line.
    pub flags: Vec<String>,
    /// For `--mcp-config`, in a `ConfigFile`: it can hold tokens and keys.
    pub config: Option<Value>,
}

impl Args {
    /// The flags to start `claude` with, and the file in `dir` that they name, to keep while it runs.
    pub fn write(self, dir: &Path) -> io::Result<(Vec<String>, Option<ConfigFile>)> {
        let mut flags = self.flags;
        let file = self.config.map(|c| ConfigFile::new(dir, &c)).transpose()?;
        if let Some(f) = &file {
            flags.extend(["--mcp-config".into(), f.path.display().to_string()]);
        }
        Ok((flags, file))
    }
}

/// An agent's `--mcp-config` file, which only the user can read. It is there until this drops, since Claude can read it
/// again later in the session. The lock on it, which ends with the app even in a crash, tells `clear_leftovers` that it
/// is in use.
pub struct ConfigFile {
    pub path: PathBuf,
    lock: fs::File,
}

/// Where the config files are.
pub fn config_dir() -> PathBuf {
    crate::team::data_dir().join("mcp")
}

impl ConfigFile {
    pub fn new(dir: &Path, config: &Value) -> io::Result<Self> {
        let path = dir.join(format!("{}.json", crate::team::new_id()));
        Self::create(dir, &path, config).map_err(|e| io::Error::new(e.kind(), format!("could not write its MCP servers to {}: {e}", path.display())))
    }

    fn create(dir: &Path, path: &Path, config: &Value) -> io::Result<Self> {
        let mut folder = fs::DirBuilder::new();
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            folder.mode(0o700);
            options.mode(0o600);
        }
        folder.recursive(true).create(dir)?;
        let file = options.write(true).create_new(true).open(path)?;
        // From here on the file goes away again if a step fails.
        let mut made = Self { path: path.into(), lock: file };
        made.lock.write_all(config.to_string().as_bytes())?;
        // Shared, because on Windows an exclusive lock would keep Claude from reading it. After the write, which it
        // would block there too.
        made.lock.lock_shared()?;
        Ok(made)
    }
}

impl Drop for ConfigFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Removes the config files that a crashed or killed app left in `dir`: those that no running app has locked.
pub fn clear_leftovers(dir: &Path) {
    for path in fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if fs::OpenOptions::new().write(true).open(&path).is_ok_and(|f| f.try_lock().is_ok()) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// What loads only the `selected` servers out of `all`.
/// Config-file servers go through `--strict-mcp-config --mcp-config`, which also drops every claude.ai connector,
/// so that the others never start. Connectors can't be passed that way: when one is selected, all servers load
/// and the unselected ones have their tools denied instead.
pub fn launch_args(all: &[Server], selected: &[String]) -> Args {
    let picked = |s: &&Server| selected.contains(&s.name);
    if !all.iter().filter(picked).any(Server::connector) {
        let servers: Map<String, Value> = all.iter().filter(picked).filter_map(|s| Some((s.name.clone(), s.config.clone()?))).collect();
        return Args { flags: vec!["--strict-mcp-config".into()], config: Some(json!({ "mcpServers": servers })) };
    }
    let denied: Vec<String> = all.iter().filter(|s| !selected.contains(&s.name)).map(|s| format!("mcp__{}", tool_prefix(&s.name))).collect();
    let flags = if denied.is_empty() { Vec::new() } else { std::iter::once("--disallowedTools".to_string()).chain(denied).collect() };
    Args { flags, config: None }
}

/// How Claude Code names a server in its tool names (`mcp__<prefix>__<tool>`).
fn tool_prefix(name: &str) -> String {
    let mut p: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if name.starts_with("claude.ai ") {
        while p.contains("__") {
            p = p.replace("__", "_");
        }
        p = p.trim_matches('_').to_string();
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> Vec<Server> {
        let claude_json = json!({
            "mcpServers": { "a": { "command": "a" }, "b": { "command": "b-user" } },
            "projects": { "/w": { "mcpServers": { "b": { "command": "b-local" } } } },
            "claudeAiMcpEverConnected": ["claude.ai Slack", "claude.ai Docs (Beta)"],
        });
        from_configs(&claude_json, &json!({ "mcpServers": { "p": { "command": "p" } } }), "/w/")
    }

    #[test]
    fn lists_every_scope_with_the_closest_winning() {
        let all = servers();
        let names: Vec<(&str, &str)> = all.iter().map(|s| (s.name.as_str(), s.source)).collect();
        assert_eq!(names, [("a", "user"), ("p", "project"), ("b", "local"), ("claude.ai Slack", "claude.ai"), ("claude.ai Docs (Beta)", "claude.ai")]);
        assert_eq!(all[2].config.as_ref().unwrap()["command"], "b-local");
    }

    #[test]
    fn strict_config_unless_a_connector_is_picked() {
        let all = servers();
        let args = launch_args(&all, &["b".into()]);
        assert_eq!(args.flags, ["--strict-mcp-config"]);
        assert_eq!(args.config, Some(json!({ "mcpServers": { "b": { "command": "b-local" } } })));
        assert_eq!(launch_args(&all, &[]).config, Some(json!({ "mcpServers": {} })));
        let args = launch_args(&all, &["a".into(), "claude.ai Slack".into()]);
        assert_eq!(args.flags, ["--disallowedTools", "mcp__p", "mcp__b", "mcp__claude_ai_Docs_Beta"]);
        assert_eq!(args.config, None);
    }

    /// An empty folder for `test`, not made yet.
    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crewdinator-mcp-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_config_file_is_private_and_goes_with_its_agent() {
        let dir = folder("file");
        let config = json!({ "mcpServers": { "a": { "env": { "KEY": "made-up" } } } });
        let file = ConfigFile::new(&dir, &config).unwrap();
        // Read while it is locked, as Claude does.
        assert_eq!(serde_json::from_str::<Value>(&fs::read_to_string(&file.path).unwrap()).unwrap(), config);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&dir), mode(&file.path)), (0o700, 0o600));
        }
        let path = file.path.clone();
        drop(file);
        assert!(!path.exists());
        // Its folder cannot be made below a file.
        fs::write(dir.join("taken"), "").unwrap();
        let error = ConfigFile::new(&dir.join("taken"), &config).err().unwrap().to_string();
        assert!(error.contains("could not write its MCP servers") && !error.contains("made-up"), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_command_line_holds_no_secret() {
        let dir = folder("flags");
        let all = [Server { name: "a".into(), source: "user", config: Some(json!({ "command": "a", "args": ["made-up"], "env": { "KEY": "made-up" } })) }];
        for args in [launch_args(&all, &["a".into()]), crate::queue_mcp::launch_args("http://h:1", "made-up", "m", true)] {
            let (flags, file) = args.write(&dir).unwrap();
            let file = file.unwrap();
            assert_eq!(flags[flags.len() - 2..], ["--mcp-config".to_string(), file.path.display().to_string()]);
            assert!(!flags.concat().contains("made-up") && fs::read_to_string(&file.path).unwrap().contains("made-up"));
        }
        // Without a config there is nothing to write.
        fs::remove_dir_all(&dir).unwrap();
        let (flags, file) = Args::default().write(&dir).unwrap();
        assert!(flags.is_empty() && file.is_none() && !dir.exists());
    }

    #[test]
    fn only_the_files_of_a_dead_app_are_cleared() {
        let dir = folder("leftovers");
        clear_leftovers(&dir);
        let used = ConfigFile::new(&dir, &json!({})).unwrap();
        fs::write(dir.join("left.json"), "{}").unwrap();
        clear_leftovers(&dir);
        assert!(used.path.exists() && !dir.join("left.json").exists());
        drop(used);
        fs::remove_dir_all(dir).unwrap();
    }
}
