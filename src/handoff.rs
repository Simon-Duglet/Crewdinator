//! Messages between teammates: what became of each SendMessage, and asking for another try when one failed.
//!
//! The log is append-only and the only record: an attempt is one entry, its outcome a later one, and an attempt
//! without an outcome is pending.

use crate::chat_log::Log;
use crate::runner::{Agent, Entry, Status};
use crate::{Running, history, theme};
use bevy_egui::egui;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// One SendMessage call, identified by the sender's session and Claude's tool-use id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub session: String,
    pub id: String,
    pub to: String,
    pub text: String,
    /// The id of the failed or unconfirmed attempt this one sends again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub session: String,
    pub id: String,
    /// The attempt's recipient, for a log cut between the two.
    pub to: String,
    pub state: SendState,
    /// Claude's reason; empty when sent.
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendState {
    /// In the recipient's inbox, which is no proof it was read.
    Sent,
    Failed,
    /// Nobody knows whether it arrived.
    Unconfirmed,
}

impl SendState {
    /// The colour of what is said about it.
    pub fn color(self, ui: &egui::Ui) -> egui::Color32 {
        match self {
            SendState::Sent => ui.visuals().weak_text_color(),
            SendState::Failed => ui.visuals().error_fg_color,
            SendState::Unconfirmed => ui.visuals().warn_fg_color,
        }
    }
}

/// A failed or unconfirmed attempt the app asked an agent to send again, until it does or its turn ends.
pub struct Asked {
    pub id: String,
    /// The session name the agent was given.
    pub to: String,
    /// Turn ends left before it no longer counts: a busy agent first finishes the turn it is in.
    pub turns: u8,
}

impl Attempt {
    /// The attempt a `tool_use` block makes; None for any other tool, and for SendMessage's structured messages.
    pub fn of(session: &str, block: &Value) -> Option<Self> {
        let input = &block["input"];
        Some(Self {
            session: session.into(),
            id: block["id"].as_str().filter(|_| block["name"] == "SendMessage")?.into(),
            to: input["to"].as_str()?.into(),
            text: input["message"].as_str()?.into(),
            retry_of: None,
        })
    }

    /// The line older versions show for it.
    pub fn summary(&self) -> String {
        format!("SendMessage: {}", self.to)
    }
}

impl Outcome {
    pub fn summary(&self) -> String {
        match self.state {
            SendState::Sent => format!("Message to {}: sent", self.to),
            SendState::Failed => format!("Message to {}: not sent. {}", self.to, first_line(&self.detail)),
            SendState::Unconfirmed => format!("Message to {}: not confirmed, it may have arrived. {}", self.to, first_line(&self.detail)),
        }
    }
}

fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or("")
}

/// Whether two session names are one teammate's, whatever launch each is from.
fn same_seat(a: &str, b: &str) -> bool {
    history::untag(a) == history::untag(b)
}

/// The attempts in a log and the latest outcome of each.
#[derive(Default)]
pub struct Sends<'a> {
    attempts: Vec<&'a Attempt>,
    outcomes: HashMap<(&'a str, &'a str), &'a Outcome>,
    known: HashSet<(&'a str, &'a str)>,
    retried: HashSet<&'a str>,
    /// The log can still grow; otherwise a pending attempt will never be settled.
    pub live: bool,
    /// The session name of the team's lead.
    pub lead: &'a str,
}

impl<'a> Sends<'a> {
    /// What the agent of session `name` is called in the app.
    pub fn title<'b>(&self, name: &'b str) -> &'b str {
        if name == self.lead { "Team lead" } else { name }
    }

    pub fn of(log: impl IntoIterator<Item = &'a Entry>) -> Self {
        let mut sends = Self { live: true, ..Self::default() };
        for entry in log {
            match entry {
                Entry::Send(a) => {
                    sends.attempts.push(a);
                    sends.known.insert((&a.session, &a.id));
                    sends.retried.extend(a.retry_of.as_deref());
                }
                Entry::Outcome(o) => {
                    sends.outcomes.insert((&o.session, &o.id), o);
                }
                _ => {}
            }
        }
        sends
    }

    fn outcome<'b>(&'b self, a: &'b Attempt) -> Option<&'b Outcome> {
        self.outcomes.get(&(a.session.as_str(), a.id.as_str())).copied()
    }

    /// The outcome of an attempt that did not go through for sure and was not sent again.
    fn open<'b>(&'b self, a: &'b Attempt) -> Option<&'b Outcome> {
        self.outcome(a).filter(|o| o.state != SendState::Sent && !self.retried.contains(a.id.as_str()))
    }

    /// Whether it stands in for one that failed, also when those sent in between are not confirmed.
    fn replaces_failed(&self, a: &'a Attempt) -> bool {
        let before = |a: &&Attempt| self.attempts.iter().copied().find(|b| a.retry_of.as_ref() == Some(&b.id));
        std::iter::successors(before(&a), before).any(|a| self.outcome(a).is_some_and(|o| o.state == SendState::Failed))
    }

    pub fn pending(&self) -> impl Iterator<Item = &&'a Attempt> {
        self.attempts.iter().filter(|a| self.outcome(a).is_none())
    }

    /// Whether the outcome's attempt is in the log, which then draws both.
    pub fn draws(&self, o: &Outcome) -> bool {
        self.known.contains(&(o.session.as_str(), o.id.as_str()))
    }
}

/// Appends an attempt, linked to the one it sends again, if any. A tool call seen twice is one attempt.
///
/// A failed message never arrived, so the sender's next one to that teammate stands in for it: agents nearly always
/// reword it. An unconfirmed one may have arrived, so only the same text, or the app having asked, makes a retry.
pub fn add(log: &mut Log, mut attempt: Attempt, asked: &mut Vec<Asked>) {
    let sends = Sends::of(log.iter());
    if sends.known.contains(&(attempt.session.as_str(), attempt.id.as_str())) {
        return;
    }
    let was_asked = |a: &Attempt| asked.iter().any(|q| q.id == a.id && same_seat(&q.to, &attempt.to));
    let again = |a: &Attempt, o: &Outcome| {
        was_asked(a) || (same_seat(&a.to, &attempt.to) && (a.text == attempt.text || o.state == SendState::Failed))
    };
    let retried = sends.attempts.iter().filter(|a| sends.open(a).is_some_and(|o| again(a, o)));
    let original = retried.min_by_key(|a| (a.text != attempt.text, !was_asked(a))).map(|a| a.id.clone());
    asked.retain(|q| Some(&q.id) != original.as_ref());
    attempt.retry_of = original;
    log.push(Entry::Send(attempt));
}

/// Appends the outcome of each attempt that a stream or transcript event has the result of, and returns those
/// attempts. Sent and Failed are final, so a result seen twice does nothing.
pub fn settle(log: &mut Log, session: &str, event: &Value) -> Vec<(Attempt, SendState)> {
    let content = event["message"]["content"].as_array();
    let results: Vec<&Value> = content.into_iter().flatten().filter(|b| b["type"] == "tool_result").collect();
    let mut settled = Vec::new();
    for result in &results {
        let Some(attempt) = log.iter().rev().find_map(|e| match e {
            Entry::Send(a) if result["tool_use_id"] == a.id && a.session == session => Some(a.clone()),
            _ => None,
        }) else {
            continue;
        };
        // The event's own copy of the result does not say which call it is for. Transcripts spell it in camel case.
        let copy = ["tool_use_result", "toolUseResult"].iter().map(|k| &event[*k]).find(|v| results.len() == 1 && !v.is_null());
        let (state, detail) = read_result(result, copy.unwrap_or(&Value::Null));
        let before = Sends::of(log.iter()).outcome(&attempt).map(|o| o.state);
        if before.is_some_and(|s| s != SendState::Unconfirmed || state == s) {
            continue;
        }
        log.push(outcome(&attempt, state, detail));
        settled.push((attempt, state));
    }
    settled
}

fn outcome(a: &Attempt, state: SendState, detail: String) -> Entry {
    Entry::Outcome(Outcome { session: a.session.clone(), id: a.id.clone(), to: a.to.clone(), state, detail })
}

/// Settles what is still pending as unconfirmed: whoever would have reported on it is gone.
pub fn unconfirm(log: &mut Log, why: &str) {
    let lost: Vec<Entry> = Sends::of(log.iter()).pending().map(|a| outcome(a, SendState::Unconfirmed, why.into())).collect();
    log.extend(lost);
}

/// What a SendMessage `tool_result` says. Its text is JSON with `success`; a refused or interrupted call has plain
/// text and `is_error` instead.
fn read_result(block: &Value, copy: &Value) -> (SendState, String) {
    let texts: Vec<&str> = match &block["content"] {
        Value::String(s) => vec![s],
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => Vec::new(),
    };
    let parsed = texts.iter().filter_map(|t| serde_json::from_str::<Value>(t).ok()).chain([copy.clone()]).find(|v| v["success"].is_boolean());
    let text = parsed.as_ref().map_or_else(|| texts.join("\n"), |v| v["message"].as_str().unwrap_or("").into());
    let text = text.trim().trim_start_matches("<tool_use_error>").trim_end_matches("</tool_use_error>").to_string();
    let has = |words: &[&str]| words.iter().any(|w| text.to_lowercase().contains(w));
    // Claude's own word for not knowing, as when the teammate's process does not answer.
    let doubt = parsed.as_ref().is_some_and(|v| v["delivery"] == "unconfirmed");
    let state = match (parsed.and_then(|v| v["success"].as_bool()), block["is_error"] == true) {
        (Some(true), false) if !doubt => return (SendState::Sent, String::new()),
        // Claude's words when it lost the answer to a send it had made.
        (Some(false), _) if !doubt && !has(&["may have arrived"]) => SendState::Failed,
        (None, true) if !has(&["may have arrived", "interrupt", "abort", "timed out", "timeout", "did not complete"]) => SendState::Failed,
        _ => SendState::Unconfirmed,
    };
    let text = match (text.is_empty(), state) {
        (false, _) => text,
        (true, SendState::Failed) => "Claude gave no reason.".into(),
        (true, _) => "Claude did not say whether it was sent.".into(),
    };
    (state, text)
}

/// The attempts that did not go through and were not sent again.
pub fn unsent(log: &Log) -> Vec<Attempt> {
    let sends = Sends::of(log.iter());
    sends.attempts.iter().filter(|a| sends.open(a).is_some()).map(|a| (*a).clone()).collect()
}

/// How long the app waits for a teammate a message failed to reach before it leaves the retry to the user.
pub const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// Delivers messages to the chats, and follows the ones that failed until their recipient can take another try.
#[derive(Default)]
pub struct Handoffs {
    /// The (team, name) of every agent that ran, stopped ones included: a message can be addressed to one.
    seats: HashSet<(String, String)>,
    /// Failed attempts whose recipient was not ready, by id, since when.
    waiting: HashMap<String, Instant>,
    /// The attempts that can be sent again, by id.
    open: HashMap<String, Resend>,
    /// The messages that name a task, by (team, task id), as (sent, failed).
    /// shortcut: since the app started, count them in the saved chats when the numbers have to outlive it.
    about: HashMap<(String, String), (u32, u32)>,
}

/// The ids of the tasks a message names, as in "#12" or "task 12".
fn named_tasks(text: &str) -> HashSet<&str> {
    let mut before = "";
    let words = text.split(|c: char| !c.is_alphanumeric() && c != '#').filter(|w| !w.is_empty());
    let ids = words.filter_map(|word| {
        let id = word.strip_prefix('#').or(before.eq_ignore_ascii_case("task").then_some(word));
        before = word;
        id.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    });
    ids.collect()
}

struct Resend {
    name: String,
    /// The recipient's session name.
    to: String,
    ready: bool,
}

impl Handoffs {
    /// How many messages of the team's agents named the task, as (sent, failed).
    pub fn about(&self, team: &str, task: &str) -> (u32, u32) {
        self.about.get(&(team.into(), task.into())).copied().unwrap_or_default()
    }

    /// The team's list was cleared, except for the tasks in `left`: another task may get the id of one that is gone.
    pub fn cleared(&mut self, team: &str, left: &[String]) {
        self.about.retain(|(t, task), _| t != team || left.contains(task));
    }

    /// The agent of `team` that `to` names, under the team's current launch tag or an earlier one.
    fn seat(&self, team: &str, to: &str, tags: &HashMap<String, String>) -> Option<String> {
        let current = tags.get(team).map_or_else(|| to.to_string(), |tag| crate::untag(to, tag));
        // Two teams can have agents of the same name: another team's tag is not an earlier one of ours.
        let theirs = tags.iter().any(|(t, tag)| t != team && to.ends_with(&format!("-{tag}")));
        let earlier = if theirs { to } else { history::untag(to) };
        [&current, earlier].into_iter().map(|n| (team.to_string(), n.to_string())).find(|s| self.seats.contains(s)).map(|(_, n)| n)
    }

    /// Copies each message Claude reported as sent into the recipient's chat, when the recipient is one of ours,
    /// and returns them as (team, from, to). Runs every frame.
    pub fn route_messages(
        &mut self,
        running: &Running,
        tags: &HashMap<String, String>,
        now: Instant,
        registered: impl Fn(&Agent) -> bool,
    ) -> Vec<(String, String, String)> {
        for seat in running.keys() {
            if !self.seats.contains(seat) {
                self.seats.insert(seat.clone());
            }
        }
        let mut delivered = Vec::new();
        for ((team, from), agent) in running {
            let (sent, failed) = agent.take_outbox();
            // The failed ones first: one of the others may be the retry of one.
            for (a, count) in failed.iter().map(|a| (a, (0, 1))).chain(sent.iter().map(|a| (a, (1, 0)))) {
                // Then that one is counted already.
                let again = agent.log(|log| Sends::of(log.iter()).replaces_failed(a));
                for task in named_tasks(&a.text) {
                    let sum = self.about.entry((team.clone(), task.into())).or_default();
                    let failed = if again { sum.1.saturating_sub(1) } else { sum.1 };
                    *sum = (sum.0 + count.0, failed + count.1);
                }
            }
            for a in sent {
                if let Some(name) = self.seat(team, &a.to, tags)
                    && let Some(target) = running.get(&(team.clone(), name.clone()))
                {
                    target.note_incoming(from, &a.text);
                    delivered.push((team.clone(), from.clone(), name));
                }
            }
            // With the recipient up, the failure has another cause, and trying again on our own would repeat it.
            for a in failed {
                if let Some(name) = self.seat(team, &a.to, tags)
                    && !running.get(&(team.clone(), name)).is_some_and(&registered)
                {
                    self.waiting.insert(a.id, now);
                }
            }
        }
        delivered
    }

    /// Once a second: tells each sender at rest, once, that the teammate its message failed to reach is ready.
    pub fn tick(&mut self, running: &mut Running, tags: &HashMap<String, String>, now: Instant, registered: impl Fn(&Agent) -> bool) {
        let mut open = HashMap::new();
        // Rebuilt, so an attempt that was sent again, or whose log is gone, is dropped.
        let mut waiting = HashMap::new();
        let mut asks = Vec::new();
        for (key, agent) in running.iter() {
            let team = &key.0;
            for attempt in agent.unsent() {
                let Some(name) = self.seat(team, &attempt.to, tags) else { continue };
                let ready = running.get(&(team.clone(), name.clone())).is_some_and(&registered);
                if let Some(since) = self.waiting.get(&attempt.id) {
                    if ready && agent.at_rest() && !crate::on_hold(running, team) {
                        asks.push((key.clone(), attempt.clone()));
                    } else if !ready && now.duration_since(*since) >= READY_TIMEOUT {
                        let secs = READY_TIMEOUT.as_secs();
                        agent.note(format!("{name} was still not ready {secs} s after the message to it failed. Retry it above once {name} is."));
                    } else {
                        waiting.insert(attempt.id.clone(), *since);
                    }
                }
                let to = crate::prompt::tagged(&name, tags.get(team).map_or("", String::as_str));
                open.insert(attempt.id, Resend { name, to, ready });
            }
        }
        (self.open, self.waiting) = (open, waiting);
        for (key, attempt) in asks {
            if let Some(agent) = running.get_mut(&key) {
                self.ask_again(agent, &attempt, SendState::Failed);
            }
        }
    }

    /// Asks the sender to send the message again itself: it may have changed its mind since. It is asked once, so the
    /// app no longer waits to do so.
    fn ask_again(&mut self, agent: &mut Agent, attempt: &Attempt, state: SendState) {
        let Some(Resend { name, to, .. }) = self.open.get(&attempt.id) else { return };
        self.waiting.remove(&attempt.id);
        let why = match state {
            SendState::Unconfirmed => format!("It is not known whether your earlier message to {name} arrived, and the user wants it sent again."),
            _ => format!("Your earlier message to {name} was not sent, and {name} is ready now."),
        };
        let text = format!("[Crewdinator] {why} Unless it is out of date, send it again with SendMessage, `to` exactly `{to}`:\n\n{}", attempt.text);
        agent.ask_again(&attempt.id, to, &text);
    }

    /// The button under a message that did not go through, in the chat of its sender `name`.
    pub fn retry_button(&mut self, ui: &mut egui::Ui, agent: &mut Agent, name: &str, attempt: &Attempt, sends: &Sends) {
        let Some(state) = sends.open(attempt).map(|o| o.state) else { return };
        ui.add_space(5.0);
        if agent.asked().contains(&attempt.id) {
            ui.label(theme::small(ui, format!("Asked {name} to send it again…")));
            return;
        }
        let why_not = match self.open.get(&attempt.id) {
            _ if agent.status() == Status::Exited => format!("{name} is stopped."),
            Some(r) if r.ready => String::new(),
            Some(r) => format!("{} is not ready yet.", r.name),
            None => "The recipient is not an agent of this team, so there is no telling whether it is ready.".into(),
        };
        let label = if state == SendState::Failed { "Retry" } else { "Send again anyway" };
        let button = ui
            .add_enabled(why_not.is_empty(), egui::Button::new(label))
            .on_hover_text(format!("Ask {name} to send this message again"))
            .on_disabled_hover_text(why_not);
        if button.clicked() {
            self.ask_again(agent, attempt, state);
        }
    }
}

/// Draws an attempt in its sender's chat, with what became of it.
pub fn show(ui: &mut egui::Ui, attempt: &Attempt, sends: &Sends, clean: &dyn Fn(&str) -> String) {
    let outcome = sends.outcome(attempt);
    let state = outcome.map(|o| o.state).or((!sends.live).then_some(SendState::Unconfirmed));
    let to = clean(&attempt.to);
    // Only what still has a tag, of an earlier launch: a member's own name can end like one ("QA-2024").
    let to = sends.title(if to == attempt.to { history::untag(&to) } else { &to });
    let what = if attempt.retry_of.is_some() { "Retry of a message" } else { "Message" };
    let (title, hint) = match state {
        None => (format!("{what} to {to}: sending…"), "Claude has not reported the result yet"),
        Some(SendState::Sent) if attempt.retry_of.is_some() => (format!("Message sent again to {to}"), IN_INBOX),
        Some(SendState::Sent) => (format!("Message sent to {to}"), IN_INBOX),
        Some(SendState::Failed) => (format!("{what} to {to}: not sent"), "Claude reported that the send failed"),
        Some(SendState::Unconfirmed) => (format!("{what} to {to}: not confirmed"), "It is not known whether the teammate got this message"),
    };
    let says = match state {
        Some(SendState::Failed) => "",
        Some(SendState::Unconfirmed) => "It may have arrived. ",
        _ => "",
    };
    theme::card(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let inside = egui::Frame::new().inner_margin(egui::Margin { left: 29, ..Default::default() });
        let title = inside.show(ui, |ui| {
            let text = theme::bold(ui, title);
            let title = ui.label(if state == Some(SendState::Failed) { text.color(ui.visuals().error_fg_color) } else { text });
            let text = clean(&attempt.text);
            crate::copy_menu(crate::markdown::show(ui, &text), text);
            if let Some(state) = state.filter(|s| *s != SendState::Sent) {
                let detail = outcome.map_or("The session ended before Claude said whether it was sent.", |o| o.detail.as_str());
                let again = if sends.retried.contains(attempt.id.as_str()) { " Tried again below." } else { "" };
                let line = clean(&format!("{says}{}{again}", first_line(detail)));
                ui.add_space(4.0);
                crate::chat_line(ui, line, egui::FontId::proportional(12.0), state.color(ui));
            }
            title.on_hover_text(hint)
        });
        let title = title.inner.rect;
        let at = egui::pos2(title.left() - 20.0, title.center().y);
        ui.painter().text(at, egui::Align2::CENTER_CENTER, theme::icon::CLOSED, egui::FontId::proportional(18.0), ui.visuals().hyperlink_color);
    });
}

const IN_INBOX: &str = "In the teammate's inbox. Claude does not say when it is read.";

#[cfg(test)]
mod tests {
    use super::*;
    use SendState::*;

    const SENT: &str = r#"{\"success\":true,\"message\":\"Message to Bob is in that session's inbox, not yet read\",\"msg_id\":\"x\"}"#;
    const UNREACHABLE: &str = r#"{\"success\":false,\"message\":\"No agent named 'Bob-ab12' is reachable.\\nUse ListAgents to see everyone you can message.\"}"#;
    const INTERRUPTED: &str = "[Request interrupted by user for tool use]";
    const TURN_START: &str = r#"{"type":"command_lifecycle","state":"started","session_id":"s1"}"#;
    const TURN_END: &str = r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s1"}"#;

    /// The stream line of a SendMessage call.
    fn call(id: &str, to: &str, text: &str) -> String {
        format!(
            r#"{{"type":"assistant","session_id":"s1","parent_tool_use_id":null,"message":{{"content":[{{"type":"tool_use","id":"{id}","name":"SendMessage","input":{{"to":"{to}","summary":"s","message":"{text}"}}}}]}}}}"#
        )
    }

    /// The stream line of its result; `text` is escaped JSON or plain text.
    fn result(id: &str, text: &str, is_error: bool) -> String {
        let flag = if is_error { r#","is_error":true"# } else { "" };
        format!(
            r#"{{"type":"user","session_id":"s1","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","content":[{{"type":"text","text":"{text}"}}]{flag}}}]}}}}"#
        )
    }

    /// The lead and Bob of team T, launched as "ab12", with the app's side of their messages.
    struct Team {
        running: Running,
        tags: HashMap<String, String>,
        handoffs: Handoffs,
        now: Instant,
        /// Whether the sessions of Bob and, where there is one, Alice are registered.
        up: bool,
        animations: usize,
    }

    fn seat(name: &str) -> (String, String) {
        ("T".into(), name.into())
    }

    fn entries(agent: &Agent) -> Vec<Entry> {
        agent.log(|log| log.iter().cloned().collect())
    }

    fn registered(up: bool) -> impl Fn(&Agent) -> bool {
        move |a| up || ![11, 13].contains(&a.pid())
    }

    impl Team {
        fn new() -> Self {
            let running = HashMap::from([(seat("T-lead"), Agent::fake(10, "T-lead-ab12")), (seat("Bob"), Agent::fake(11, "Bob-ab12"))]);
            let tags = HashMap::from([("T".to_string(), "ab12".to_string())]);
            Self { running, tags, handoffs: Handoffs::default(), now: Instant::now(), up: true, animations: 0 }
        }

        fn agent(&self, name: &str) -> &Agent {
            &self.running[&("T".to_string(), name.to_string())]
        }

        /// One frame of the app.
        fn frame(&mut self) {
            self.animations += self.handoffs.route_messages(&self.running, &self.tags, self.now, registered(self.up)).len();
        }

        /// The lead's session prints `lines` in a turn, with a frame after each. The turn is over only if they end it.
        fn lead(&mut self, lines: &[String]) {
            self.agent("T-lead").replay(Some(TURN_START));
            for line in lines {
                self.agent("T-lead").replay(Some(line));
                self.frame();
            }
        }

        fn tick(&mut self, secs: u64) {
            self.now += Duration::from_secs(secs);
            self.handoffs.tick(&mut self.running, &self.tags, self.now, registered(self.up));
        }

        /// What Bob's chat shows as coming from the lead.
        fn received(&self) -> Vec<String> {
            let entries = entries(self.agent("Bob")).into_iter();
            entries.filter_map(|e| if let Entry::Incoming { from, text } = e { (from == "T-lead").then_some(text) } else { None }).collect()
        }

        /// The lead's attempts as (id, what it retries, outcome).
        fn attempts(&self) -> Vec<(String, Option<String>, Option<SendState>)> {
            let log = entries(self.agent("T-lead"));
            let sends = Sends::of(&log);
            sends.attempts.iter().map(|a| (a.id.clone(), a.retry_of.clone(), sends.outcome(a).map(|o| o.state))).collect()
        }

        /// How often the app wrote to the lead.
        fn asks(&self) -> usize {
            entries(self.agent("T-lead")).iter().filter(|e| matches!(e, Entry::User(t) if t.starts_with("[Crewdinator]"))).count()
        }
    }

    fn attempt(id: &str, retry_of: Option<&str>, state: impl Into<Option<SendState>>) -> (String, Option<String>, Option<SendState>) {
        (id.into(), retry_of.map(Into::into), state.into())
    }

    #[test]
    fn a_message_is_delivered_once_claude_says_it_was_sent() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "task 17")]);
        assert_eq!((t.attempts(), t.received().len(), t.animations), (vec![attempt("m1", None, None)], 0, 0), "pending");
        assert!(!t.agent("T-lead").at_rest());
        t.lead(&[result("m1", SENT, false), TURN_END.into()]);
        assert_eq!(t.attempts(), [attempt("m1", None, Sent)]);
        assert_eq!((t.received(), t.animations), (vec!["task 17".to_string()], 1));
        assert!(t.agent("T-lead").at_rest());
    }

    #[test]
    fn the_app_asks_for_no_retry_while_the_user_has_an_agent_of_the_team_paused() {
        let mut t = Team::new();
        let ann = Agent::fake(12, "Ann-ab12");
        ann.replay(Some(TURN_START));
        ann.pause();
        t.running.insert(seat("Ann"), ann);
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "task 17"), result("m1", UNREACHABLE, false), TURN_END.into()]);
        t.up = true;
        t.tick(1);
        t.tick(1);
        assert_eq!(t.asks(), 0);
        t.running.get_mut(&seat("Ann")).unwrap().send("Go on", &[]);
        t.tick(1);
        assert_eq!(t.asks(), 1);
    }

    #[test]
    fn a_message_is_counted_for_each_task_it_names() {
        let found = |text| {
            let mut ids: Vec<_> = named_tasks(text).into_iter().collect();
            ids.sort();
            ids
        };
        assert_eq!(found("Task #1 is done (see #12's note), then task 3. #1 again, 4 files, # 5, #abc"), ["1", "12", "3"]);
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "#17 is yours"), result("m1", UNREACHABLE, false), call("m2", "Bob-ab12", "#17 is really yours"), result("m2", UNREACHABLE, false)]);
        assert_eq!((t.handoffs.about("T", "17"), t.handoffs.about("T", "1"), t.handoffs.about("U", "17")), ((0, 1), (0, 0), (0, 0)), "tried twice");
        t.lead(&[call("m3", "Bob-ab12", "Please do #17"), result("m3", SENT, false)]);
        assert_eq!(t.handoffs.about("T", "17"), (1, 0), "and then it was sent");
        // Nothing makes up for one that somebody else did not get. One that was not confirmed never counted as not sent.
        const UNKNOWN: &str = r#"{\"success\":true,\"message\":\"\",\"delivery\":\"unconfirmed\"}"#;
        t.lead(&[call("n1", "Bob-ab12", "#18, Bob"), result("n1", UNREACHABLE, false), call("n2", "Ann-ab12", "#18, Ann"), result("n2", UNKNOWN, false)]);
        t.lead(&[call("n3", "Ann-ab12", "#18, Ann"), result("n3", SENT, false)]);
        assert_eq!((t.attempts().pop().unwrap(), t.handoffs.about("T", "18")), (attempt("n3", Some("n2"), Sent), (1, 1)));
        t.lead(&[call("n4", "Bob-ab12", "#18, Bob"), result("n4", UNKNOWN, false), call("n5", "Bob-ab12", "#18, Bob"), result("n5", SENT, false)]);
        assert_eq!(t.handoffs.about("T", "18"), (2, 0), "also over one that was not confirmed");
        t.handoffs.cleared("T", &["17".into()]);
        assert_eq!(t.handoffs.about("T", "17"), (1, 0));
        t.handoffs.cleared("T", &[]);
        assert_eq!(t.handoffs.about("T", "17"), (0, 0));
    }

    #[test]
    fn a_failed_message_is_delivered_by_its_retry_only() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "task 17"), result("m1", UNREACHABLE, false)]);
        assert_eq!((t.received().len(), t.animations), (0, 0));
        t.lead(&[call("m2", "Bob-ab12", "task 17"), result("m2", SENT, false)]);
        assert_eq!(t.attempts(), [attempt("m1", None, Failed), attempt("m2", Some("m1"), Sent)]);
        assert_eq!((t.received(), t.animations), (vec!["task 17".to_string()], 1));
    }

    #[test]
    fn the_next_message_after_a_failed_one_is_its_retry_whatever_the_words() {
        let mut t = Team::new();
        // Bob's session of before a restart: a reply still goes to its inbox.
        Agent::fake(14, "Bob-ab12");
        t.lead(&[call("m1", "uds:/run/user/1000/cc-socks/14.sock", "cancel task 17"), result("m1", UNREACHABLE, false)]);
        t.lead(&[call("m2", "Bob-ab12", "Your session restarted. Cancel task 17."), result("m2", UNREACHABLE, false)]);
        t.lead(&[call("m3", "Eve", "hi"), call("m4", "Bob-ab12", "back?"), result("m4", SENT, false), call("m5", "Bob-ab12", "task 18"), result("m5", SENT, false)]);
        let links: Vec<_> = t.attempts().into_iter().map(|(id, of, _)| (id, of.unwrap_or_default())).collect();
        let want = [("m1", ""), ("m2", "m1"), ("m3", ""), ("m4", "m2"), ("m5", "")].map(|(id, of)| (id.to_string(), of.to_string()));
        assert_eq!(links, want);
        t.tick(1);
        assert!(!draw(&mut t, true, None).contains(&"Retry".to_string()));

        // An unconfirmed one may have arrived: other words are another message.
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "a"), TURN_END.into(), call("m2", "Bob-ab12", "b"), call("m3", "Bob-ab12", "a")]);
        assert_eq!(t.attempts(), [attempt("m1", None, Unconfirmed), attempt("m2", None, None), attempt("m3", Some("m1"), None)]);
    }

    #[test]
    fn a_result_or_call_seen_twice_changes_nothing() {
        let mut t = Team::new();
        let (sent, failed) = (result("m1", SENT, false), result("m1", UNREACHABLE, false));
        t.lead(&[call("m1", "Bob-ab12", "task 17"), call("m1", "Bob-ab12", "task 17"), sent.clone(), sent.clone(), failed]);
        t.lead(&[call("m1", "Bob-ab12", "task 17"), sent]);
        assert_eq!(t.attempts(), [attempt("m1", None, Sent)]);
        assert_eq!((t.received(), t.animations), (vec!["task 17".to_string()], 1));
    }

    #[test]
    fn an_interrupted_message_is_unconfirmed() {
        let cut = [vec![TURN_END.to_string()], vec![result("m1", INTERRUPTED, true), TURN_END.into()]];
        for end in cut {
            let mut t = Team::new();
            t.lead(&[call("m1", "Bob-ab12", "task 17")]);
            t.lead(&end);
            t.tick(1);
            t.tick(120);
            assert_eq!(t.attempts(), [attempt("m1", None, Unconfirmed)], "{end:?}");
            assert_eq!((t.received().len(), t.animations, t.asks()), (0, 0, 0), "{end:?}");
            // The result came late after all.
            t.lead(&[result("m1", SENT, false)]);
            assert_eq!((t.attempts(), t.animations), (vec![attempt("m1", None, Sent)], 1), "{end:?}");
        }
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "task 17")]);
        t.agent("T-lead").replay(None);
        t.frame();
        assert_eq!((t.attempts(), t.animations), (vec![attempt("m1", None, Unconfirmed)], 0), "the session ended");
    }

    #[test]
    fn the_same_text_sent_twice_on_purpose_arrives_twice() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "ping"), result("m1", SENT, false), call("m2", "Bob-ab12", "ping"), result("m2", SENT, false)]);
        assert_eq!(t.attempts(), [attempt("m1", None, Sent), attempt("m2", None, Sent)]);
        assert_eq!((t.received(), t.animations), (vec!["ping".to_string(); 2], 2));
        // And in one go, before either result.
        t.lead(&[call("m3", "Bob-ab12", "ping"), call("m4", "Bob-ab12", "ping"), result("m4", SENT, false), result("m3", SENT, false)]);
        assert_eq!((t.received().len(), t.animations), (4, 4));
        assert!(t.attempts().iter().all(|(_, retry_of, _)| retry_of.is_none()));
    }

    /// 1,000 made-up streams of calls, results, repeats and cuts, against a plain model of the rules.
    #[test]
    fn scripted_streams_deliver_exactly_what_was_sent() {
        let mut seed = 7_u32;
        let mut pick = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        for run in 0..1000 {
            let mut t = Team::new();
            let mut want: Vec<Option<SendState>> = Vec::new();
            let mut lines = Vec::new();
            for _ in 0..12 {
                let i = pick(4) as usize;
                let id = format!("m{i}");
                match pick(6) {
                    0 | 1 => {
                        // A new call or, for a known id, a repeat.
                        let id = format!("m{}", i.min(want.len()));
                        lines.push(call(&id, "Bob-ab12", "ping"));
                        if i >= want.len() {
                            want.push(None);
                        }
                    }
                    2 => {
                        lines.push(TURN_END.into());
                        want.iter_mut().for_each(|s| *s = s.or(Some(Unconfirmed)));
                    }
                    kind => {
                        let (text, error, state) = [(SENT, false, Sent), (UNREACHABLE, false, Failed), (INTERRUPTED, true, Unconfirmed)][kind as usize - 3];
                        lines.push(result(&id, text, error));
                        if let Some(s) = want.get_mut(i).filter(|s| matches!(s, None | Some(Unconfirmed))) {
                            *s = Some(state);
                        }
                    }
                }
            }
            t.lead(&lines);
            let states: Vec<_> = t.attempts().into_iter().map(|(_, _, s)| s).collect();
            assert_eq!(states, want, "run {run}: {lines:#?}");
            let sent = want.iter().filter(|s| **s == Some(Sent)).count();
            assert_eq!((t.received().len(), t.animations), (sent, sent), "run {run}: {lines:#?}");
        }
    }

    #[test]
    fn results_are_read_from_every_shape_claude_uses() {
        let read = |block: Value| read_result(&block, &Value::Null);
        let json = |v: Value| Value::String(v.to_string());
        assert_eq!(read(serde_json::json!({"content": json(serde_json::json!({"success": true}))})), (Sent, String::new()));
        assert_eq!(read(serde_json::json!({"is_error": true, "content": "Permission prompts are not available in this session."})).0, Failed);
        let (state, why) = read(serde_json::json!({"is_error": true, "content": "<tool_use_error>InputValidationError: to</tool_use_error>"}));
        assert_eq!((state, why.as_str()), (Failed, "InputValidationError: to"));
        assert_eq!(read(serde_json::json!({"is_error": true, "content": "The request timed out"})).0, Unconfirmed);
        assert_eq!(read(serde_json::json!({"content": "something else"})).0, Unconfirmed);
        assert_eq!(read(serde_json::json!({})).0, Unconfirmed);
        // A teammate's name is no reason to doubt a clear answer; Claude's own doubt is.
        let failed = |message: &str| read(serde_json::json!({"content": json(serde_json::json!({"success": false, "message": message}))})).0;
        assert_eq!(failed("No agent named 'Timeout tester' is reachable."), Failed);
        assert_eq!(failed("The answer was lost, so the message may have arrived. Do not send it again"), Unconfirmed);
        let doubt = serde_json::json!({"success": false, "message": "Failed to send to Bob-ab12.", "delivery": "unconfirmed"});
        assert_eq!(read(serde_json::json!({"content": json(doubt)})), (Unconfirmed, "Failed to send to Bob-ab12.".into()));
        // Without readable text, the event's own copy of the result decides: in a stream, then in a transcript.
        for key in ["tool_use_result", "toolUseResult"] {
            let mut log: Log = [Entry::Send(Attempt { session: "s".into(), id: "m1".into(), to: "Bob".into(), text: "a".into(), retry_of: None })].into_iter().collect();
            let event = serde_json::json!({key: {"success": true}, "message": {"content": [{"type": "tool_result", "tool_use_id": "m1", "content": []}]}});
            assert_eq!(settle(&mut log, "s", &event)[0].1, Sent, "{key}");
        }
    }

    #[test]
    fn a_reply_to_a_socket_reaches_the_agent_behind_it() {
        let mut t = Team::new();
        t.lead(&[call("m1", "uds:/run/user/1000/cc-socks/11.sock", "done"), result("m1", SENT, false)]);
        t.lead(&[call("m2", "uds:/run/user/1000/cc-socks/99.sock", "x"), result("m2", SENT, false), call("m3", "Eve", "x"), result("m3", SENT, false)]);
        assert_eq!((t.received(), t.animations), (vec!["done".to_string()], 1));
    }

    #[test]
    fn the_sender_is_told_once_when_the_teammate_is_back() {
        let mut t = Team::new();
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "task 17"), result("m1", UNREACHABLE, false)]);
        t.tick(1);
        t.up = true;
        t.tick(1);
        assert_eq!(t.asks(), 0, "mid-turn");
        t.lead(&[TURN_END.into()]);
        t.tick(1);
        t.tick(1);
        assert_eq!(t.asks(), 1);
        let asked = entries(t.agent("T-lead")).pop();
        assert!(matches!(&asked, Some(Entry::User(text)) if text.contains("`Bob-ab12`") && text.ends_with("task 17")), "{asked:?}");
        assert_eq!(t.agent("T-lead").asked(), ["m1"]);
        // Its next message to Bob is the retry, whatever the words; one to someone else is not.
        t.lead(&[call("m2", "Eve", "hello"), call("m3", "Bob-ab12", "task 17, take two"), result("m3", SENT, false), TURN_END.into()]);
        assert_eq!(t.attempts(), [attempt("m1", None, Failed), attempt("m2", None, Unconfirmed), attempt("m3", Some("m1"), Sent)]);
        t.tick(120);
        assert_eq!((t.asks(), t.received().len(), t.animations), (1, 1, 1));
    }

    #[test]
    fn each_message_that_failed_during_a_restart_is_asked_for_and_linked() {
        let mut t = Team::new();
        t.running.insert(seat("Alice"), Agent::fake(13, "Alice-ab12"));
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "task 17"), call("m2", "Bob-ab12", "and 18"), call("m3", "Alice-ab12", "test 17")]);
        t.lead(&[result("m1", UNREACHABLE, false), result("m2", UNREACHABLE, false), result("m3", UNREACHABLE, false), TURN_END.into()]);
        t.up = true;
        t.tick(1);
        assert_eq!((t.asks(), t.agent("T-lead").asked().len()), (3, 3));
        // The words decide between two messages to Bob, then their order.
        t.lead(&[call("m4", "Bob-ab12", "and 18"), result("m4", SENT, false), call("m5", "Bob-ab12", "start on 17"), result("m5", SENT, false)]);
        // Each request can get its own turn.
        t.lead(&[TURN_END.into(), TURN_END.into()]);
        assert_eq!(t.agent("T-lead").asked(), ["m3"]);
        t.lead(&[call("m6", "Alice-ab12", "test 17 now"), result("m6", SENT, false), TURN_END.into()]);
        assert_eq!(t.attempts()[3..], [attempt("m4", Some("m2"), Sent), attempt("m5", Some("m1"), Sent), attempt("m6", Some("m3"), Sent)]);
        t.tick(1);
        assert_eq!((t.asks(), t.agent("T-lead").asked().len(), t.animations), (3, 0, 3));
    }

    #[test]
    fn a_retry_the_user_asked_for_is_not_asked_for_again() {
        let mut t = Team::new();
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "task 17"), result("m1", UNREACHABLE, false)]);
        t.up = true;
        t.tick(1);
        draw(&mut t, true, Some("Retry"));
        assert_eq!(t.asks(), 1);
        // The lead finds it out of date, so it sends nothing.
        t.lead(&[TURN_END.into(), TURN_END.into()]);
        t.tick(1);
        assert_eq!((t.asks(), t.agent("T-lead").asked().len()), (1, 0));
    }

    #[test]
    fn a_message_of_an_earlier_launch_can_be_sent_again() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "task 17")]);
        let earlier = entries(t.agent("T-lead"));
        // Both conversations reopened from History after the team was stopped.
        t.running = HashMap::from([(seat("T-lead"), Agent::fake(20, "T-lead-71d1")), (seat("Bob"), Agent::fake(21, "Bob-71d1"))]);
        t.tags = HashMap::from([("T".to_string(), "71d1".to_string()), ("U".to_string(), "cd34".to_string())]);
        t.handoffs = Handoffs::default();
        t.agent("T-lead").preload(earlier.into_iter().collect());
        t.frame();
        t.tick(1);
        assert_eq!(t.asks(), 0, "it may have arrived");
        assert_eq!(draw(&mut t, true, Some("Send again anyway"))[3], "Asked Lead to send it again…");
        let asked = entries(t.agent("T-lead")).pop();
        assert!(matches!(&asked, Some(Entry::User(text)) if text.contains("`Bob-71d1`")), "{asked:?}");
        t.lead(&[call("m2", "Bob-71d1", "task 17, again"), result("m2", SENT, false)]);
        assert_eq!((t.attempts()[1].1.as_deref(), t.received().len()), (Some("m1"), 1));
        // Another team's Bob is not ours.
        t.lead(&[call("m3", "Bob-cd34", "x"), result("m3", SENT, false)]);
        assert_eq!((t.received().len(), t.animations), (1, 1));
    }

    #[test]
    fn the_app_leaves_a_failure_alone_when_waiting_would_not_help() {
        // The recipient was up, so something else is wrong.
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "a"), result("m1", "Permission prompts are not available in this session.", true), TURN_END.into()]);
        t.tick(1);
        assert_eq!(t.asks(), 0);
        // The sender has moved on to a newer message.
        t.up = false;
        t.lead(&[call("m2", "Bob-ab12", "b"), result("m2", UNREACHABLE, false)]);
        t.up = true;
        t.lead(&[call("m3", "Bob-ab12", "c"), result("m3", SENT, false), TURN_END.into()]);
        t.tick(1);
        assert_eq!(t.asks(), 0);
        // The recipient does not come back in time: one line says so, and nothing more even when it does.
        t.up = false;
        t.lead(&[call("m4", "Bob-ab12", "d"), result("m4", UNREACHABLE, false), TURN_END.into()]);
        t.tick(59);
        let notes = |t: &Team| entries(t.agent("T-lead")).iter().filter(|e| matches!(e, Entry::Tool(n) if n.contains("still not ready"))).count();
        assert_eq!(notes(&t), 0);
        t.tick(1);
        t.tick(60);
        t.up = true;
        t.tick(1);
        assert_eq!((notes(&t), t.asks()), (1, 0));
    }

    #[test]
    fn a_failure_outlives_a_restart_of_its_sender() {
        let mut t = Team::new();
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "task 17"), result("m1", UNREACHABLE, false), TURN_END.into()]);
        let lead = seat("T-lead");
        let earlier = entries(&t.running.remove(&lead).unwrap());
        let next = Agent::fake(12, "T-lead-ab12");
        next.preload(earlier.into_iter().collect());
        t.running.insert(lead, next);
        t.up = true;
        t.tick(1);
        assert_eq!(t.asks(), 1);
        t.lead(&[call("m2", "Bob-ab12", "task 17"), result("m2", SENT, false)]);
        assert_eq!(t.attempts(), [attempt("m1", None, Failed), attempt("m2", Some("m1"), Sent)]);
        assert_eq!(t.animations, 1);
    }

    #[test]
    fn a_request_the_agent_did_not_follow_does_not_mark_later_messages_as_retries() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "a"), TURN_END.into()]);
        t.tick(1);
        let ask = |t: &mut Team| {
            let lead = t.running.get_mut(&seat("T-lead")).unwrap();
            let m1 = Attempt { session: "s1".into(), id: "m1".into(), to: String::new(), text: "a".into(), retry_of: None };
            t.handoffs.ask_again(lead, &m1, Unconfirmed);
        };
        ask(&mut t);
        // Asked again while busy: the turn it is in ends first.
        ask(&mut t);
        t.lead(&[TURN_END.into()]);
        assert!(!t.agent("T-lead").asked().is_empty());
        t.lead(&[TURN_END.into(), call("m2", "Bob-ab12", "b")]);
        assert_eq!(t.attempts()[1], attempt("m2", None, None));
    }

    /// Draws a log as the chat does and returns its text; `click` is a label to press first.
    fn draw(t: &mut Team, live: bool, click: Option<&str>) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut text: Vec<(String, egui::Pos2)> = Vec::new();
        let Team { running, handoffs, tags, .. } = t;
        let agent = running.get_mut(&seat("T-lead")).unwrap();
        let mut frame = |events| {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
                let log = entries(agent);
                let sends = Sends { live, ..Sends::of(&log) };
                for entry in &log {
                    crate::chat_entry(ui, entry, &tags["T"], &sends);
                    if let Entry::Send(a) = entry {
                        handoffs.retry_button(ui, agent, "Lead", a, &sends);
                    }
                }
            });
            text.clear();
            for s in &output.shapes {
                if let egui::Shape::Text(s) = &s.shape {
                    text.push((s.galley.text().to_string(), s.visual_bounding_rect().center()));
                }
            }
            output.drop_without_applying_deltas();
            text.clone()
        };
        let shown = frame(vec![]);
        if let Some(label) = click {
            let at = shown.iter().find(|(s, _)| s == label).unwrap_or_else(|| panic!("no {label} in {shown:?}")).1;
            let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(vec![egui::Event::PointerMoved(at)]);
            frame(vec![button(true)]);
            frame(vec![button(false)]);
        }
        frame(vec![]).into_iter().map(|(s, _)| s).filter(|s| s != theme::icon::CLOSED).collect()
    }

    #[test]
    fn the_chat_shows_each_state_and_what_can_be_done() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "hello")]);
        assert_eq!(draw(&mut t, true, None), ["Message to Bob: sending…", "hello"]);
        let cut = draw(&mut t, false, None);
        assert_eq!(cut[..3], ["Message to Bob: not confirmed", "hello", "It may have arrived. The session ended before Claude said whether it was sent."]);
        t.lead(&[result("m1", SENT, false)]);
        assert_eq!(draw(&mut t, true, None), ["Message sent to Bob", "hello"]);

        // A member's own name can end like a launch tag; an earlier launch's tag still goes.
        let mut t = Team::new();
        t.lead(&[call("m1", "QA-2024-ab12", "hello"), call("m2", "QA-2025-71d1", "hello")]);
        assert_eq!(draw(&mut t, true, None), ["Message to QA-2024: sending…", "hello", "Message to QA-2025: sending…", "hello"]);

        // The retry waits for Bob.
        let mut t = Team::new();
        t.up = false;
        t.lead(&[call("m1", "Bob-ab12", "hello"), result("m1", UNREACHABLE, false)]);
        t.tick(1);
        let failed = ["Message to Bob: not sent", "hello", "No agent named 'Bob' is reachable.", "Retry"];
        assert_eq!(draw(&mut t, true, Some("Retry")), failed);
        t.up = true;
        t.tick(1);
        let asked = draw(&mut t, true, Some("Retry"));
        assert_eq!((asked[..3].to_vec(), asked[3].as_str(), t.asks()), (failed[..3].iter().map(|s| s.to_string()).collect(), "Asked Lead to send it again…", 1));
        t.lead(&[call("m2", "Bob-ab12", "hello"), result("m2", SENT, false)]);
        let retried = draw(&mut t, true, None);
        assert_eq!(retried[2], "No agent named 'Bob' is reachable. Tried again below.");
        assert_eq!(retried[retried.len() - 2..], ["Message sent again to Bob", "hello"]);
        assert!(!retried.contains(&"Retry".to_string()));

        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "hello"), TURN_END.into()]);
        t.tick(1);
        assert_eq!(draw(&mut t, true, Some("Send again anyway"))[3], "Asked Lead to send it again…");
        assert_eq!((t.asks(), t.animations), (1, 0));
    }

    #[test]
    fn an_outcome_cut_from_its_attempt_draws_itself() {
        let mut t = Team::new();
        t.lead(&[call("m1", "Bob-ab12", "hello"), result("m1", SENT, false)]);
        let log = entries(t.agent("T-lead"));
        let next = Agent::fake(12, "T-lead-ab12");
        next.preload(log[1..].iter().cloned().collect());
        t.running.insert(("T".into(), "T-lead".into()), next);
        assert_eq!(draw(&mut t, true, None), ["Message to Bob: sent"]);
    }
}
