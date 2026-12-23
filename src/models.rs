//! The models and effort levels the installed Claude Code offers. It lists them in its answer to `initialize`, which
//! starts no turn and so costs nothing.
use crate::Running;
use crate::runner::{AGENT_ENV, INITIALIZE, Status};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

/// How long Claude Code gets to answer. It takes a second or two; after a login or an update it can take longer.
const WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    /// What `--model` takes; "default" is the one without the flag.
    pub name: String,
    /// The full id that name stands for, which `--model` takes too.
    pub id: String,
    /// The `--effort` levels it takes; empty = none.
    pub efforts: Vec<String>,
}

/// The models, or why they are not known.
pub type Catalogue = Result<Vec<Model>, String>;

/// The models in the answer to `initialize`; None for any other event, and from a Claude Code that lists none.
pub fn listed(event: &Value) -> Option<Vec<Model>> {
    let efforts = |m: &Value| m["supportedEffortLevels"].as_array().into_iter().flatten().filter_map(|e| Some(e.as_str()?.into())).collect();
    let models: Vec<Model> = event["response"]["response"]["models"]
        .as_array()?
        .iter()
        .filter_map(|m| Some(Model { name: m["value"].as_str()?.into(), id: m["resolvedModel"].as_str().unwrap_or("").into(), efforts: efforts(m) }))
        .collect();
    (!models.is_empty()).then_some(models)
}

/// The effort levels of `model` (empty = Claude Code's default); None when it is not on the list.
pub fn efforts<'a>(models: &'a [Model], model: &str) -> Option<&'a [String]> {
    let name = if model.is_empty() { "default" } else { model };
    models.iter().find(|m| m.name == name || m.id == name).map(|m| m.efforts.as_slice())
}

/// The full id of the model Claude Code uses when it is not told which; empty when it does not say.
pub fn default_id(models: &[Model]) -> String {
    models.iter().find(|m| m.name == "default").map_or_else(String::new, |m| m.id.clone())
}

/// What is wrong with an agent on `model` at `effort`, either of them empty for Claude Code's default. `inherited`:
/// the effort is the lead's, which cannot be taken off an agent whose model has no levels, so that is no problem.
pub fn problem(models: &[Model], model: &str, effort: &str, inherited: bool) -> Option<String> {
    let name = if model.is_empty() { "The default model" } else { model };
    match efforts(models, model) {
        None if model.is_empty() => None,
        None => Some(format!("The installed Claude Code does not offer {model}.")),
        Some(levels) if effort.is_empty() || levels.iter().any(|l| l == effort) => None,
        Some([]) if inherited => None,
        Some([]) => Some(format!("{name} has no effort levels.")),
        Some(levels) => Some(format!("{name} does not take {effort} effort, only {}.", levels.join(", "))),
    }
}

/// Why model `to` is no step up from `from` (empty = not known); None when it is one, or when nothing says that it is
/// not. `models` is empty when it is not known what Claude Code offers.
pub fn no_upgrade(models: &[Model], from: &str, to: &str) -> Option<String> {
    const WEAKEST_FIRST: [&str; 3] = ["haiku", "sonnet", "opus"];
    if !models.is_empty() && efforts(models, to).is_none() {
        return Some(format!("The installed Claude Code does not offer {to}"));
    }
    let id = |name: &str| models.iter().find(|m| m.name == name && !m.id.is_empty()).map_or(name.to_string(), |m| m.id.clone());
    let (a, b) = (id(from), id(to));
    let strength = |id: &str| WEAKEST_FIRST.iter().position(|m| id.contains(m));
    // Without the version that a short name stands for, it is taken for the same one.
    let same = a == b || strength(&a) == strength(&b) && strength(&a).is_some() && [&a, &b].iter().any(|m| WEAKEST_FIRST.contains(&m.as_str()));
    match (strength(&a), strength(&b)) {
        _ if same => Some(format!("It already runs on {from}")),
        (Some(x), Some(y)) if y < x => Some(format!("{to} is weaker than {from}, which it runs on")),
        _ => None,
    }
}

/// The models a running agent of `team` says Claude Code offers; empty when none does.
pub fn offered(team: &str, running: &Running) -> Vec<Model> {
    let agents = running.iter().filter(|((t, _), a)| t == team && a.status() != Status::Exited);
    agents.map(|(_, a)| a.models()).find(|m| !m.is_empty()).unwrap_or_default()
}

/// Asks the installed Claude Code on a thread; empty until it answered. In `cwd`, because a project's settings can
/// limit the models.
pub fn check(cwd: String) -> Arc<OnceLock<Catalogue>> {
    let found = Arc::new(OnceLock::new());
    let answer = found.clone();
    thread::spawn(move || {
        let mut claude = crate::os::command("claude");
        claude
            .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--no-session-persistence"])
            .args(["--settings", r#"{"disableAllHooks":true}"#])
            .args(["--strict-mcp-config", "--mcp-config", r#"{"mcpServers":{}}"#])
            .env(AGENT_ENV, "1")
            .current_dir(cwd);
        let _ = answer.set(ask(claude, WAIT));
    });
    found
}

/// Starts `claude`, sends it only `initialize` and closes it again.
fn ask(mut claude: Command, wait: Duration) -> Catalogue {
    let mut child = claude.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("claude did not start: {e}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tell, told) = mpsc::channel();
    // Reads to the end: claude would fail on a closed pipe instead of ending cleanly.
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(event) = serde_json::from_str::<Value>(&line)
                && event["type"] == "control_response"
            {
                let _ = tell.send(listed(&event));
            }
        }
    });
    let mut stdin = child.stdin.take().expect("piped stdin");
    let _ = writeln!(stdin, "{INITIALIZE}");
    let answer = told.recv_timeout(wait);
    // The end of its input ends the session; one that is still there after 2 s is killed.
    drop(stdin);
    thread::spawn(move || {
        for _ in 0..40 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    });
    match answer {
        Ok(models) => models.ok_or_else(|| "it does not list its models".into()),
        Err(RecvTimeoutError::Timeout) => Err(format!("it did not answer within {} s", wait.as_secs())),
        Err(RecvTimeoutError::Disconnected) => Err("it ended without an answer".into()),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// The answer of Claude Code 2.1.355, cut down: Haiku 4.5 has no effort levels, Opus 4.6 no xhigh.
    pub fn answer() -> Value {
        let all = json!(["low", "medium", "high", "xhigh", "max"]);
        json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "init", "response": { "commands": [], "models": [
            { "value": "default", "resolvedModel": "claude-opus-5-6", "displayName": "Default", "supportsEffort": true, "supportedEffortLevels": all },
            { "value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus", "supportsEffort": true, "supportedEffortLevels": all },
            { "value": "sonnet", "resolvedModel": "claude-sonnet-5-6", "displayName": "Sonnet", "supportsEffort": true, "supportedEffortLevels": all },
            { "value": "haiku", "resolvedModel": "claude-haiku-5-5", "displayName": "Haiku", "supportsEffort": true, "supportedEffortLevels": all },
            { "value": "claude-opus-4-6", "resolvedModel": "claude-opus-4-6", "displayName": "Opus 4.6", "supportsEffort": true, "supportedEffortLevels": ["low", "medium", "high", "max"] },
            { "value": "claude-haiku-4-5-20251001", "resolvedModel": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5" },
        ] } } })
    }

    #[test]
    fn reads_the_models_from_the_answer_only() {
        let models = listed(&answer()).unwrap();
        assert_eq!(models.len(), 6);
        assert_eq!(efforts(&models, "claude-opus-4-6").unwrap(), ["low", "medium", "high", "max"]);
        assert_eq!(efforts(&models, "claude-haiku-4-5-20251001"), Some(&[][..]));
        assert_eq!(efforts(&models, ""), efforts(&models, "default"));
        // The newest models are only listed under their short name.
        assert_eq!(efforts(&models, "claude-sonnet-5-6"), efforts(&models, "sonnet"));
        assert_eq!(efforts(&models, "fable"), None);
        // An answer to another request, and a list that would rule out every model.
        assert_eq!(listed(&json!({ "type": "control_response", "response": { "subtype": "success", "response": {} } })), None);
        assert_eq!(listed(&json!({ "type": "control_response", "response": { "response": { "models": [] } } })), None);
    }

    #[test]
    fn says_what_is_wrong_with_a_combination() {
        let models = listed(&answer()).unwrap();
        let problem = |model, effort, inherited| problem(&models, model, effort, inherited);
        for (model, effort) in [("opus", "xhigh"), ("opus", ""), ("", "max"), ("", ""), ("claude-opus-4-6", "max")] {
            assert_eq!(problem(model, effort, false), None, "{model} {effort}");
        }
        assert!(problem("fable", "", false).unwrap().contains("does not offer fable"));
        for inherited in [false, true] {
            assert!(problem("claude-opus-4-6", "xhigh", inherited).unwrap().contains("only low, medium, high, max"));
        }
        assert!(problem("claude-haiku-4-5-20251001", "medium", false).unwrap().contains("no effort levels"));
        assert_eq!(problem("claude-haiku-4-5-20251001", "high", true), None);
        // A list without the default entry says nothing about the default.
        assert_eq!(super::problem(&models[1..], "", "high", false), None);
    }

    #[test]
    fn a_model_is_a_step_up_unless_it_is_known_not_to_be() {
        let models = listed(&answer()).unwrap();
        for list in [&models[..], &[]] {
            for (from, to) in [("sonnet", "opus"), ("haiku", "sonnet"), ("claude-sonnet-5-6", "opus"), ("sonnet", "claude-opus-4-6"), ("fancy", "opus")] {
                assert_eq!(no_upgrade(list, from, to), None, "{from} to {to}");
            }
            for (from, to) in [("opus", "opus"), ("claude-opus-5-6", "opus"), ("opus", "claude-opus-5-6")] {
                assert!(no_upgrade(list, from, to).unwrap().starts_with("It already runs on"), "{from} to {to}");
            }
            assert!(no_upgrade(list, "claude-opus-4-6", "sonnet").unwrap().contains("weaker"));
        }
        // Only the list tells that these two differ, or what is not on offer.
        assert_eq!(no_upgrade(&models, "claude-opus-4-6", "opus"), None);
        assert!(no_upgrade(&models, "sonnet", "fable").unwrap().contains("does not offer fable"));
        assert_eq!(no_upgrade(&[], "sonnet", "fable"), None);
        // The default is what the list says it is; without a list it is not known.
        assert!(no_upgrade(&models, &default_id(&models), "opus").unwrap().starts_with("It already runs on claude-opus-5-6"));
        assert!(no_upgrade(&models, &default_id(&models), "sonnet").unwrap().contains("weaker"));
        assert_eq!((default_id(&models[1..]).as_str(), default_id(&[]).as_str(), no_upgrade(&[], "", "opus")), ("", "", None));
    }

    #[test]
    fn a_missing_claude_is_unknown() {
        assert!(ask(Command::new("crewdinator-no-such-program"), WAIT).unwrap_err().contains("did not start"));
    }

    #[cfg(unix)]
    #[test]
    fn asks_once_and_gives_up_on_silence() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]).env("ANSWER", answer().to_string());
            cmd
        };
        // Answers only the exact request, after an event that is not the answer.
        let script = format!(r#"read -r l; [ "$l" = '{INITIALIZE}' ] && echo '{{"type":"system"}}' && echo "$ANSWER""#);
        assert_eq!(ask(sh(&script), WAIT), Ok(listed(&answer()).unwrap()));
        assert!(ask(sh("read -r l"), WAIT).unwrap_err().contains("without an answer"));
        assert!(ask(sh(r#"echo '{"type":"control_response"}'"#), WAIT).unwrap_err().contains("does not list"));
        // Stays until its input ends, and never answers.
        assert!(ask(Command::new("cat"), Duration::ZERO).unwrap_err().contains("did not answer"));
    }
}
