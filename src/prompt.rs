use crate::team::{Member, SessionPolicy, Team};
use crate::worktree::Spot;
use std::fmt::Write;

/// Tells an agent which secrets the team has and how to fetch them; empty when it has none.
fn secrets_section(team: &Team) -> String {
    if team.secrets.is_empty() {
        return String::new();
    }
    let names: Vec<String> = team.secrets.iter().map(|s| format!("`{s}`")).collect();
    format!(
        "## Secrets\n\
         The user stored these secrets for this team in the OS keychain: {}. When a password, token or other \
         credential is needed, fetch it with `{cmd} secret get <name>`, which prints only the value, and pass it \
         straight to where it is needed, e.g. `--password \"$({cmd} secret get NAME)\"`. Never write a secret's value \
         into the chat, messages to teammates, files, commits or logs, and do not print it on its own.\n\n",
        names.join(", "),
        cmd = crate::secrets::command(),
    )
}

/// The text Claude receives at session start for this team.
pub fn render(team: &Team) -> String {
    let mut out = format!("# Agent team: {}\n\n", team.name);
    if !team.rules.trim().is_empty() {
        let _ = write!(out, "## Team rules\n{}\n\n", team.rules.trim());
    }
    out += &secrets_section(team);
    if team.members.is_empty() {
        return out;
    }
    out.push_str(
        "## Roster\n\
         You are the team lead. When work calls for the team, spawn these teammates with the Agent tool, \
         setting `name` exactly as written. Reuse a teammate with SendMessage instead of spawning a duplicate, \
         and do not spawn teammates outside this roster unless the user asks.\n",
    );
    for m in &team.members {
        let _ = write!(out, "- **{}**: {}", m.name.trim(), m.role_label());
        let model = Some(team.own_model(m)).filter(|v| !v.is_empty()).map(|v| format!("model: {v}"));
        let effort = Some(team.own_effort(m)).filter(|v| !v.is_empty()).map(|v| format!("effort: {v}"));
        let settings: Vec<String> = model.into_iter().chain(effort).collect();
        if !settings.is_empty() {
            let _ = write!(out, " ({})", settings.join(", "));
        }
        if !m.prompt(&team.roles).trim().is_empty() {
            let _ = write!(out, ". {}", m.prompt(&team.roles).trim());
        }
        out.push('\n');
    }
    out
}

/// The system prompt of one teammate the app runs as its own session.
/// `tag` is appended to every session name (`<name>-<tag>`) so names stay unique on the machine. `spot`: the folder it is
/// started in, if that is for a task.
pub fn render_member(team: &Team, me: &Member, tag: &str, spot: Option<&Spot>) -> String {
    let mut out = format!("# Agent team: {}\n\n", team.name);
    if !team.rules.trim().is_empty() {
        let _ = write!(out, "## Team rules\n{}\n\n", team.rules.trim());
    }
    out += &secrets_section(team);
    let _ = write!(out, "## You\nYou are **{}**, the {} of this team.", tagged(me.name.trim(), tag), me.role_label());
    if !me.prompt(&team.roles).trim().is_empty() {
        let _ = write!(out, " {}", me.prompt(&team.roles).trim());
    }
    out.push_str(" The user talks to you directly from the Crewloom app.\n");
    out.push_str(
        "\n## Shared task list\n\
         The team shares one task list, which the user watches. When you start a task, TaskUpdate it to \
         `in_progress` with `owner` set to your name; mark it `completed` when it is done. ",
    );
    let worktrees = team.worktrees || spot.is_some();
    out.push_str(if worktrees {
        "The app starts you on your tasks, one at a time: do not take one from the list yourself.\n"
    } else {
        "Check TaskList for unblocked tasks that are yours.\n"
    });
    out.push_str(verdict_section(team, worktrees));
    out.push_str(
        "\n## Your teammates\n\
         Each teammate is a separate Claude Code session on this machine. Reach one with the SendMessage tool, \
         using the exact name below as `to`. Their messages reach you the same way; reply to the sender when \
         they ask for something. Do not spawn subagents to play a teammate's role.\n",
    );
    let _ = writeln!(out, "- **{}**: Team lead. Assigns work; report back to it when you finish.", tagged(&team.lead_name(), tag));
    // Only a summary of what each does: their full instructions are in their own prompt and the lead's.
    for m in team.members.iter().filter(|m| m.name.trim() != me.name.trim()) {
        let _ = write!(out, "- **{}**: {}", tagged(m.name.trim(), tag), m.role_label());
        let summary = m.role_summary(&team.roles).trim();
        if !summary.is_empty() {
            let _ = write!(out, ". {summary}");
        }
        out.push('\n');
    }
    out += &crate::worktree::member_section(team, spot);
    out
}

/// The system prompt of the lead the app runs: the user talks to it, and it delegates to the members.
pub fn render_lead(team: &Team, tag: &str) -> String {
    let mut out = format!("# Agent team: {}\n\n", team.name);
    if !team.rules.trim().is_empty() {
        let _ = write!(out, "## Team rules\n{}\n\n", team.rules.trim());
    }
    out += &secrets_section(team);
    out.push_str(
        "## You\n\
         You are the team lead. The user talks to you from the Crewloom app. Break their requests into work \
         for your teammates, hand it over, follow up, enforce the team rules, and report the outcome to the user. \
         Do not do a teammate's work yourself and do not spawn subagents or teammates for it.\n\n\
         ## Shared task list\n\
         The whole team shares one task list. Plan with it: TaskCreate one task per piece of work, with `owner` set \
         to the teammate who does it and `blockedBy` for ordering (QA after the developer)",
    );
    // With worktrees the app does that.
    out.push_str(if team.worktrees { "" } else { ", then give the teammate the task id when you hand it over" });
    out.push_str(". Keep the list true: it is what the user watches.\n\n");
    out.push_str(if team.worktrees { worktree_sessions_section(team.sessions) } else { sessions_section(team.sessions) });
    if team.worktrees {
        out.push_str(
            "When you do message a teammate, for example to answer a question, the app may just be restarting it, which \
             takes a few seconds: if SendMessage says the teammate is not reachable, call ListAgents and send it again \
             only once it lists the teammate's exact name. If it does not, end your turn: the app tells you when the \
             teammate is ready.\n\n",
        );
    }
    out.push_str(
        "## Notifications\n\
         When an event matches a notification rule in the team rules (for example \"notify me when a PR is \
         created\"), call the PushNotification tool (load it with ToolSearch if it is deferred) with a one-line \
         message saying what happened. The app shows it to the user even when the tool reports it was not sent. \
         Without such a rule, do not notify.\n\n\
         ## Asking the user\n\
         When you need a decision only the user can make, call the AskUserQuestion tool with 2-4 options. The app \
         shows it with clickable choices and an \"Other\" field, and the tool result is the user's answer: wait for \
         it, do not guess.\n\n\
         ## Your teammates\n\
         Each teammate is already running as a separate Claude Code session on this machine. Reach one with the \
         SendMessage tool, using the exact name below as `to`. Their replies arrive as messages and start a new \
         turn for you, so end your turn after delegating instead of waiting.\n",
    );
    for m in &team.members {
        let _ = write!(out, "- **{}**: {}", tagged(m.name.trim(), tag), m.role_label());
        if !m.prompt(&team.roles).trim().is_empty() {
            let _ = write!(out, ". {}", m.prompt(&team.roles).trim());
        }
        out.push('\n');
    }
    out += &crate::worktree::lead_section(team);
    out += &remote_section(team);
    out
}

/// What the lead must know of its teammates' sessions.
fn sessions_section(policy: SessionPolicy) -> &'static str {
    match policy {
        SessionPolicy::Fresh => {
            "Each teammate starts a new session after it completes a task, so it does not remember earlier tasks. For \
             a change to work a teammate already completed, do not create a new task: reopen that same task first \
             (TaskUpdate its status back to `pending` and add what to change to its description), then message the \
             teammate. The app puts the teammate back on the session that completed the task, so it keeps that \
             context, and points it at the task. The restart takes a few seconds: if SendMessage says the teammate \
             is not reachable, call ListAgents and send it again only once it lists the teammate's exact name. If it \
             does not, end your turn: the app tells you when the teammate is ready.\n\n"
        }
        SessionPolicy::Persistent => {
            "Each teammate keeps its session from task to task, so it remembers its earlier work until the user gives \
             it a new session. For a change to work a teammate already completed, do not create a new task: reopen \
             that same task first (TaskUpdate its status back to `pending` and add what to change to its \
             description), then message the teammate. The app may restart a teammate now and then, which takes a few \
             seconds: if SendMessage says the teammate is not reachable, call ListAgents and send it again only once \
             it lists the teammate's exact name. If it does not, end your turn: the app tells you when the teammate \
             is ready.\n\n"
        }
        SessionPolicy::Adaptive => {
            "The app picks the session for each teammate's next task from the task list. For a reopened task, and for \
             one that is linked to a task the same teammate completed, it is the session that did the earlier work, \
             so the teammate remembers it. For any other task it is a new session, which remembers nothing. For a \
             change to work a teammate already completed, do not create a new task: reopen that same task first \
             (TaskUpdate its status back to `pending` and add what to change to its description). For new work that \
             builds on a completed task, give it to the same teammate and link it, with TaskCreate or TaskUpdate \
             metadata `{\"follows\": \"<task id>\"}`. Set the link before the task has an owner, or in the same call: \
             the app picks the session as soon as it has one. Do not link work that is only about the same project. \
             Create, link or reopen the task first and message the teammate in a later step, not in the same one: the app \
             may restart the teammate in between, and then points it at the task. The restart takes a few seconds: \
             if SendMessage says the teammate is not reachable, call ListAgents and send it again only once it lists \
             the teammate's exact name. If it does not, end your turn: the app tells you when the teammate is \
             ready.\n\n"
        }
    }
}

/// The same with worktrees, where the app itself starts a teammate on a new or reopened task.
fn worktree_sessions_section(policy: SessionPolicy) -> &'static str {
    match policy {
        SessionPolicy::Fresh => {
            "Each teammate starts a new session after it completes a task, so it does not remember earlier tasks. For a \
             change to work a teammate already completed, do not create a new task: reopen that same task (TaskUpdate its \
             status back to `pending` and add what to change to its description) and end your turn. The app puts the \
             teammate back on the session that completed the task, so it keeps that context, and points it at the task. "
        }
        SessionPolicy::Persistent => {
            "Each teammate keeps its session from task to task, so it remembers its earlier work until the user gives it a \
             new session. For a change to work a teammate already completed, do not create a new task: reopen that same \
             task (TaskUpdate its status back to `pending` and add what to change to its description) and end your turn. \
             The app points the teammate at it. "
        }
        SessionPolicy::Adaptive => {
            "The app picks the session for each teammate's next task from the task list. For a reopened task, and for one \
             that is linked to a task the same teammate completed, it is the session that did the earlier work, so the \
             teammate remembers it. For any other task it is a new session, which remembers nothing. For a change to work a \
             teammate already completed, do not create a new task: reopen that same task (TaskUpdate its status back to \
             `pending` and add what to change to its description) and end your turn. For new work that builds on a completed \
             task, give it to the same teammate and link it, with TaskCreate or TaskUpdate metadata `{\"follows\": \
             \"<task id>\"}`. Set the link before the task has an owner, or in the same call: the app picks the session as \
             soon as it has one. Do not link work that is only about the same project. "
        }
    }
}

/// How a member records what it found of another's task; empty when nothing depends on it. With worktrees, the note of
/// its folder says on which task and how.
fn verdict_section(team: &Team, worktrees: bool) -> &'static str {
    if worktrees {
        return "When you check a task that another agent did, record your verdict before you report the result, once for \
                each time you checked it, and only for a result you saw. When the check itself could not run (the \
                network, the build machine, a tool error), record nothing and report that instead.\n";
    }
    if team.sessions != SessionPolicy::Adaptive && team.escalate_to.trim().is_empty() {
        return "";
    }
    "When you verified a task that another agent did, record the result on that task, not on your own: TaskUpdate \
     its metadata with `{\"qa\": \"pass\"}` or `{\"qa\": \"fail\"}`. Do it before you report the result, once for \
     each time you verified it, and only for a result you saw. When the check itself could not run (the network, the \
     build machine, a tool error), record nothing and report that instead.\n"
}

/// How the lead uses the remote queue (the crewloom-queue MCP tools); empty when the team's remote link is off.
fn remote_section(team: &Team) -> String {
    use crate::remote::Mode;
    let mut out = String::new();
    if team.remote.mode == Mode::Off {
        return out;
    }
    out.push_str(
        "\n## Remote queue\n\
         This team is linked to Crewloom teams on other machines through a shared work queue. The `queue_task`, \
         `complete_task` and `queue_status` tools (MCP server `crewloom-queue`) reach it.\n",
    );
    if team.remote.mode == Mode::Master {
        out.push_str(
            "- When new work comes in while every developer is busy, do not wait: call `queue_task` and a team on \
             another machine takes it as soon as one is free. The description must stand on its own, since that \
             team has none of your context: the repository, to branch from origin/master, what to change, and the \
             acceptance criteria. Tell the user it was queued.\n\
             - A message starting \"[Remote task <id> completed by ...]\" is the result of work you queued: review \
             the branch it names, merge it if it meets the acceptance criteria, and report to the user.\n\
             - Queued work only moves when a worker team is started and idle. After `queue_task`, or whenever \
             `queue_status` shows queued tasks, call `remote_teams`. If a connected team is stopped (`running` false) \
             and has `remote_control` on, call `start_remote_team`: once its lead is up and idle it claims the next \
             queued task on its own. If its `remote_control` is off, tell the user that team has to be started by hand \
             on its machine. If a started team stays without a task for a few minutes while tasks are still queued, \
             nudge its lead with `message_remote_lead`. Stop a worker team (`stop_remote_team`) only when the user \
             asks.\n",
        );
    }
    out.push_str(
        "- A message starting \"[Remote task <id> from ...]\" is work from the queue: plan it with your team as \
         usual. Have the work pushed to a new branch, never directly to master, then call `complete_task` with that \
         id and a result that names the branch.\n",
    );
    out
}

/// The session name of `name` in a launch tagged `tag`.
pub fn tagged(name: &str, tag: &str) -> String {
    if tag.is_empty() { name.into() } else { format!("{name}-{tag}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::Role;

    #[test]
    fn member_prompt_names_self_and_lists_only_others() {
        let mut team = Team::new("MyApp");
        team.rules = "Never create PRs.".into();
        team.members.push(Member::new("Alice", Role::Developer));
        team.members.push(Member::new("Bob", Role::Qa));

        let text = render_member(&team, &team.members[0], "", None);
        assert!(text.contains("You are **Alice**, the Developer"));
        assert!(text.contains("Never create PRs."));
        assert!(text.contains("- **Bob**: QA"));
        assert!(text.contains("- **MyApp-lead**: Team lead"));
        assert!(!text.contains("- **Alice**"));

        let lead = render_lead(&team, "");
        assert!(lead.contains("You are the team lead"));
        assert!(lead.contains("Shared task list") && text.contains("Shared task list"));
        assert!(lead.contains("reopen that same task first") && !text.contains("reopen that same task"));
        assert!(lead.contains("call ListAgents and send it again only once") && !lead.contains("sleep"));
        assert!(lead.contains("PushNotification") && !text.contains("PushNotification"));
        assert!(lead.contains("AskUserQuestion") && !text.contains("AskUserQuestion"));
        assert!(lead.contains("- **Alice**: Developer") && lead.contains("- **Bob**: QA"));
    }

    #[test]
    fn a_team_with_the_default_sessions_has_the_same_prompts_as_before() {
        let mut team = Team::new("T");
        team.members.extend([Member::new("Alice", Role::Developer), Member::new("Bob", Role::Qa)]);
        let lead = render_lead(&team, "x1");
        // As in the version before the session policies, to the letter.
        let fresh = "Keep the list true: it is what the user watches.\n\nEach teammate starts a new session after it completes a task, so it does not remember earlier tasks. For a change to work a teammate already completed, do not create a new task: reopen that same task first (TaskUpdate its status back to `pending` and add what to change to its description), then message the teammate. The app puts the teammate back on the session that completed the task, so it keeps that context, and points it at the task. The restart takes a few seconds: if SendMessage says the teammate is not reachable, call ListAgents and send it again only once it lists the teammate's exact name. If it does not, end your turn: the app tells you when the teammate is ready.\n\n## Notifications\nWhen an event";
        assert!(lead.contains(fresh), "{lead}");
        let members: Vec<String> = team.members.iter().map(|m| render_member(&team, m, "x1", None)).collect();
        for text in members.iter().chain([&lead]) {
            assert!(!text.contains("metadata") && !text.contains("follows"), "{text}");
        }
        assert!(members[0].contains("unblocked tasks that are yours.\n\n## Your teammates"));
    }

    #[test]
    fn the_prompts_explain_the_teams_session_policy() {
        let mut team = Team::new("T");
        team.members.extend([Member::new("Alice", Role::Developer), Member::new("Bob", Role::Qa)]);
        let verdict = r#"`{"qa": "pass"}` or `{"qa": "fail"}`"#;
        let texts = |team: &Team| (render_lead(team, ""), render_member(team, &team.members[1], "", None));
        team.sessions = SessionPolicy::Persistent;
        let (lead, qa) = texts(&team);
        assert!(lead.contains("keeps its session from task to task") && lead.contains("reopen that same task first") && !lead.contains("starts a new session after"));
        assert!(!lead.contains("follows") && !qa.contains(verdict));
        team.sessions = SessionPolicy::Adaptive;
        let (lead, qa) = texts(&team);
        assert!(lead.contains(r#"metadata `{"follows": "<task id>"}`"#) && !lead.contains("starts a new session after"));
        assert!(lead.contains("Set the link before the task has an owner, or in the same call"));
        assert!(qa.contains(verdict) && qa.contains("record nothing") && qa.contains("on that task, not on your own"));
        // Escalation needs the verdicts whatever the policy is.
        (team.sessions, team.escalate_to) = (SessionPolicy::Fresh, "opus".into());
        let (lead, qa) = texts(&team);
        assert!(qa.contains(verdict) && lead.contains("starts a new session after") && !lead.contains("follows"));
    }

    /// Ten members in ten roles, each role's prompt 1,000 common words (about as many tokens) that hold its own noun
    /// 100 times. The last role has no summary.
    fn ten_role_team() -> (Team, [&'static str; 10]) {
        let nouns = ["apple", "river", "table", "window", "garden", "bridge", "camera", "engine", "forest", "market"];
        let mut team = Team::new("Big Team");
        team.rules = "Never create PRs.".into();
        for (i, noun) in nouns.into_iter().enumerate() {
            let mut role = crate::team::TeamRole::new(&format!("Role {i}"), &vec![format!("Always check the {noun} part of the app with care"); 100].join(" "));
            assert_eq!(role.prompt.split_whitespace().count(), 1000);
            if i < 9 {
                role.summary = format!("Does job {i} and reports what it found to the lead.");
            }
            team.members.push(Member { team_role: role.name.clone(), ..Member::new(&format!("Agent {i}"), Role::Custom) });
            team.roles.push(role);
        }
        (team, nouns)
    }

    #[test]
    fn full_role_text_is_only_in_the_lead_prompt_and_its_owners() {
        let (team, nouns) = ten_role_team();
        let members: Vec<String> = team.members.iter().map(|m| render_member(&team, m, "x1", None)).collect();
        for (i, noun) in nouns.iter().enumerate() {
            let prompt = &team.roles[i].prompt;
            for lead in [render_lead(&team, "x1"), render(&team)] {
                assert_eq!((lead.matches(prompt.as_str()).count(), lead.matches(noun).count()), (1, 100), "role {i} in the lead's");
            }
            for (j, text) in members.iter().enumerate() {
                let expected = if i == j { (1, 100) } else { (0, 0) };
                assert_eq!((text.matches(prompt.as_str()).count(), text.matches(noun).count()), expected, "role {i} in prompt {j}");
            }
        }
        for (j, text) in members.iter().enumerate() {
            assert!(text.contains("Never create PRs.") && text.contains("Shared task list") && text.contains("- **Big-Team-lead-x1**: Team lead"));
            assert!(text.contains(&format!("You are **Agent {j}-x1**, the Role {j} of this team.")));
            for i in 0..10 {
                let line = if i == 9 { "- **Agent 9-x1**: Role 9\n".into() } else { format!("- **Agent {i}-x1**: Role {i}. {}\n", team.roles[i].summary) };
                assert_eq!(text.matches(&line).count(), usize::from(i != j), "peer {i} in prompt {j}");
            }
        }
    }

    #[test]
    fn a_concise_roster_halves_the_prompts_of_a_big_team() {
        let (team, _) = ten_role_team();
        // Before summaries, a member's prompt gave each peer's full prompt after its role.
        let old_member = |me: &Member| {
            let mut text = render_member(&team, me, "x1", None);
            for m in team.members.iter().filter(|m| m.name != me.name) {
                let start = format!("- **{}-x1**: {}", m.name, m.role_label());
                let summary = m.role_summary(&team.roles);
                let now = if summary.is_empty() { format!("{start}\n") } else { format!("{start}. {summary}\n") };
                assert_eq!(text.matches(&now).count(), 1);
                text = text.replace(&now, &format!("{start}. {}\n", m.prompt(&team.roles)));
            }
            text
        };
        let lead = render_lead(&team, "x1").chars().count();
        let old = lead + team.members.iter().map(|m| old_member(m).chars().count()).sum::<usize>();
        let new = lead + team.members.iter().map(|m| render_member(&team, m, "x1", None).chars().count()).sum::<usize>();
        println!("eleven complete prompts: {old} characters before, {new} now ({:.1}% fewer)", 100.0 * (old - new) as f64 / old as f64);
        assert!(new * 2 <= old, "{old} -> {new}");
    }

    #[test]
    fn teammates_get_the_summary_of_an_overridden_prompt() {
        let mut team = Team::new("T");
        team.members.push(Member::new("Alice", Role::Developer));
        let mut bob = Member { override_prompt: true, instructions: "Test on Windows only.".into(), ..Member::new("Bob", Role::Qa) };
        team.members.push(bob.clone());
        let text = render_member(&team, &team.members[0], "", None);
        assert!(text.contains("- **Bob**: QA\n") && !text.contains("Windows"));
        bob.summary = " Tests on Windows. ".into();
        team.members[1] = bob;
        assert!(render_member(&team, &team.members[0], "", None).contains("- **Bob**: QA. Tests on Windows.\n"));
        assert!(render_member(&team, &team.members[1], "", None).contains("the QA of this team. Test on Windows only."));
        assert!(render_member(&team, &team.members[1], "", None).contains(&format!("- **Alice**: Developer. {}\n", Role::Developer.default_summary())));
        assert!(render_lead(&team, "").contains("- **Bob**: QA. Test on Windows only.\n"));
    }

    #[test]
    fn renders_rules_and_roster() {
        let mut team = Team::new("Linux MyApp");
        team.rules = "All developer work is tested by QA. Never create PRs.".into();
        team.members.push(Member::new("Alice", Role::Developer));
        let mut qa = Member::new("Bob", Role::Qa);
        qa.model = "sonnet".into();
        team.members.push(qa);

        let mut tester = crate::team::TeamRole::new("Tester", "");
        tester.effort = "high".into();
        team.roles.push(tester);
        let mut carol = Member::new("Carol", Role::Custom);
        carol.team_role = "Tester".into();
        team.members.push(carol);

        let text = render(&team);
        assert!(text.contains("- **Carol**: Tester (effort: high)\n"));
        assert!(text.starts_with("# Agent team: Linux MyApp\n"));
        assert!(text.contains("Never create PRs."));
        assert!(text.contains("- **Alice**: Developer. Implements"));
        assert!(text.contains("- **Bob**: QA (model: sonnet). Tests"));
    }

    #[test]
    fn prompts_list_secret_names_and_how_to_fetch_them() {
        let mut team = Team::new("T");
        team.members.push(Member::new("Alice", Role::Developer));
        assert!(!render_lead(&team, "").contains("## Secrets"));
        team.secrets = vec!["GITHUB_TOKEN".into(), "DB_PASS".into()];
        for text in [render(&team), render_lead(&team, "x"), render_member(&team, &team.members[0], "x", None)] {
            assert!(text.contains("## Secrets") && text.contains("`GITHUB_TOKEN`, `DB_PASS`"));
            assert!(text.contains(" secret get <name>`") && text.contains("Never write a secret's value"));
        }
    }

    #[test]
    fn lead_prompt_explains_the_remote_queue_only_when_linked() {
        use crate::remote::Mode;
        let mut team = Team::new("T");
        team.members.push(Member::new("Alice", Role::Developer));
        assert!(!render_lead(&team, "").contains("Remote queue"));
        team.remote.mode = Mode::Worker;
        let worker = render_lead(&team, "");
        assert!(worker.contains("## Remote queue") && worker.contains("[Remote task <id> from ...]") && worker.contains("complete_task"));
        assert!(!worker.contains("completed by ...]"));
        team.remote.mode = Mode::Master;
        let master = render_lead(&team, "");
        assert!(master.contains("call `queue_task`") && master.contains("[Remote task <id> completed by ...]"));
        assert!(master.contains("[Remote task <id> from ...]"));
        assert!(master.contains("call `remote_teams`") && master.contains("`start_remote_team`") && master.contains("`message_remote_lead`"));
        assert!(master.contains("started by hand"));
        assert!(!worker.contains("remote_teams") && !worker.contains("start_remote_team"));
        assert!(!render_member(&team, &team.members[0], "", None).contains("Remote queue"));
    }

    #[test]
    fn empty_team_has_no_roster() {
        assert!(!render(&Team::new("x")).contains("Roster"));
    }
}
