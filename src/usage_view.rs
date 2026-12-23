//! The Usage page, and the lines at the top of the window and of the chat: what the ledger has on a team.
use crate::ledger::{Book, End, Gap, Run, Spent, TaskKey};
use crate::runner::Usage;
use crate::theme::{self, NodeState};
use crate::tasks::List;
use crate::{dollars, history, state_color};
use bevy_egui::egui;
use std::collections::BTreeSet;

/// "1.2M tok · $3.45".
fn text(u: Usage) -> String {
    let tokens = match u.tokens() {
        n @ 0..1_000 => n.to_string(),
        n @ 1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        n => format!("{:.1}M", n as f64 / 1e6),
    };
    format!("{tokens} tok · {}", dollars(u.cost_usd))
}

fn detail(u: Usage) -> String {
    format!("input {}, output {}, cache read {}, cache write {}", u.input, u.output, u.cache_read, u.cache_write)
}

/// "45 s", "12 min", "1 h 5 min".
fn span(secs: f64) -> String {
    match secs.round() as u64 {
        s @ 0..60 => format!("{s} s"),
        s @ 60..3600 => format!("{} min", s / 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// Why the run may have used more than it shows, in words; empty when nothing is missing.
fn missing(run: &Run) -> BTreeSet<String> {
    let words = run.gaps.iter().map(|(_, agent, gap)| match gap {
        Gap::Untracked => format!("{agent} resumed a conversation with no usage records. What it used before is not known, nor what its first turn back cost."),
        Gap::CutOff => format!("{agent} ended during a turn. What that turn used is not known."),
        Gap::Unreported => format!("Claude did not say what the last turn of {agent} used."),
        Gap::StartedOver => format!("{agent} resumed a conversation, and Claude may have counted from an earlier point. Some of what it used may be missing."),
    });
    let crash = (run.end == End::Crashed).then(|| "The app did not exit normally. What was used after the last record is not here.".to_string());
    words.chain(crash).collect()
}

/// What an agent's session used.
pub fn session(ui: &mut egui::Ui, book: Option<&Book>, session: Option<&str>) {
    let used = book.zip(session).map_or(Usage::default(), |(b, s)| b.session(s));
    ui.label(theme::small(ui, format!("This session {}", text(used))))
        .on_hover_text(format!("{}\n\nCounted from the session's start, also when it was resumed.", detail(used)));
}

/// What the team's run used, the sessions that ended included.
pub fn run(ui: &mut egui::Ui, book: Option<&Book>) {
    let Some(run) = book.and_then(Book::current) else { return };
    let missing = missing(run);
    let partial = if missing.is_empty() { "" } else { " (partial)" };
    let agents = run.by(|s| s.agent.clone()).into_iter().map(|(agent, u)| format!("{agent}: {}", text(u)));
    let words = [detail(run.total()), "Every session since Start team, ended ones included. Updated after every turn.".into()];
    let hover: Vec<String> = agents.chain(words).chain(missing).collect();
    let line = [theme::small(ui, "Team, this run "), egui::RichText::new(format!("{}{partial}", text(run.total()))).small()];
    ui.label(crate::joined(ui, line)).on_hover_text(hover.join("\n"));
}

pub fn page(ui: &mut egui::Ui, book: Option<&Book>, list: Option<&List>) {
    let Some(book) = book else {
        ui.weak("Loading…");
        return;
    };
    let failed = state_color(ui, NodeState::Failed);
    if let Some(kept) = &book.lost {
        ui.colored_label(failed, format!("The earlier records of this team could not be read. They are kept in {kept}."));
    }
    if let Some(why) = &book.unsaved {
        ui.colored_label(failed, format!("The usage records are not saved: {why}"));
    }
    let mut runs = book.runs.iter().enumerate().rev();
    let Some((_, latest)) = runs.next() else {
        ui.weak("Nothing recorded yet.");
        return;
    };
    ui.label(theme::bold(ui, if latest.end == End::UnderWay { "This run" } else { "Last run" }));
    ui.scope(|ui| run_view(ui, book, latest, list));
    if book.runs.len() > 1 {
        ui.add_space(16.0);
        ui.label(theme::bold(ui, "Earlier runs"));
    }
    for (i, run) in runs {
        let partial = if missing(run).is_empty() { "" } else { ", partial" };
        let title = format!("{}  {}, tasks done: {}{partial}", history::format_time(run.started), dollars(run.total().cost_usd), run.completed.len());
        theme::fold(title).id_salt(("usage_run", i)).show(ui, |ui| run_view(ui, book, run, list));
    }
}

fn run_view(ui: &mut egui::Ui, book: &Book, run: &Run, list: Option<&List>) {
    ui.spacing_mut().interact_size.y = 20.0;
    let started = history::format_time(run.started);
    let when = match run.end {
        End::UnderWay => format!("Since {started}"),
        _ => format!("{started} to {}", history::format_time(run.updated)),
    };
    ui.label(theme::small(ui, when));
    let missing = missing(run);
    if !missing.is_empty() {
        ui.colored_label(state_color(ui, NodeState::Idle), "Partial data: more may have been used than shown here.");
        missing.iter().for_each(|why| _ = ui.label(theme::small(ui, why)));
    }
    let total = run.total();
    let or_unavailable = |value: Option<String>| value.unwrap_or_else(|| "Unavailable".into());
    row(ui, "Estimated cost", &text(total)).on_hover_text(format!("{}\n\nWhat Claude Code estimates from the price of each model.", detail(total)));
    row(ui, "Cost per completed task", &or_unavailable(run.cost_per_task().map(|c| format!("{} ({} completed)", dollars(c), run.completed.len()))))
        .on_hover_text("The whole cost, retries and shared work included, over the tasks completed in this run and not reopened since.");
    row(ui, "Read from the cache", &or_unavailable(total.cache_share().map(|share| format!("{:.0}%", share * 100.0))))
        .on_hover_text("The share of the input tokens that came from the prompt cache, which costs a fraction of the price.");
    for (name, what, of) in [
        ("Blocked by dependencies", "The time agents had nothing left to do but tasks that wait on others.", (|w| w.blocked) as fn(&crate::ledger::Wait) -> f64),
        ("Waiting for a restart", "From each restart of an agent until the others could message it again, or for a minute if it never says it is ready.", |w| w.restarting),
    ] {
        let agents = run.waits.iter().filter(|(_, w)| of(w) > 0.0).map(|(agent, w)| format!("\n{agent}: {}", span(of(w))));
        row(ui, name, &span(run.waits.values().map(of).sum())).on_hover_text(what.to_string() + &agents.collect::<String>());
    }
    if !run.escalations.is_empty() {
        ui.add_space(8.0);
        theme::caption(ui, "Moved to a stronger model");
    }
    for e in &run.escalations {
        let from = if e.from.is_empty() { "the default model" } else { &e.from };
        ui.label(format!("{}: {} went from {from} to {} after {} QA failures in a row. On {} since: {}", task_name(book, list, &e.task), e.agent, e.to, e.failures, e.to, text(run.since(e))))
            .on_hover_text(history::format_time(e.at));
    }
    part(ui, run, "By task", |s| s.task.clone(), |key| match key {
        Some(key) => task_name(book, list, key),
        None => "Shared: the lead, and turns on no task or on several".into(),
    });
    part(ui, run, "By agent", |s| s.agent.clone(), String::clone);
    part(ui, run, "By role", |s| s.role.clone(), String::clone);
}

fn task_name(book: &Book, list: Option<&List>, key: &TaskKey) -> String {
    match list.and_then(|l| book.task(key, l)) {
        Some(task) => format!("#{} {}", key.id, task.subject),
        None => format!("#{} (no longer on the list)", key.id),
    }
}

/// What each `key` used, with the models it ran on in the hover.
fn part<K: Ord>(ui: &mut egui::Ui, run: &Run, title: &str, key: impl Fn(&Spent) -> K, name: impl Fn(&K) -> String) {
    ui.add_space(8.0);
    theme::caption(ui, title);
    for (k, used) in run.by(&key) {
        let models: BTreeSet<&str> = run.spent.iter().filter(|s| key(s) == k).map(|s| s.model.as_str()).collect();
        let models = models.into_iter().collect::<Vec<_>>().join(", ");
        row(ui, &name(&k), &text(used)).on_hover_text(format!("{}\n{models}", detail(used)));
    }
}

/// `value` at the right edge, and as much of `name` as fits before it.
fn row(ui: &mut egui::Ui, name: &str, value: &str) -> egui::Response {
    let right = egui::Layout::right_to_left(egui::Align::Center);
    let left = egui::Layout::left_to_right(egui::Align::Center);
    ui.horizontal(|ui| {
        ui.with_layout(right, |ui| {
            ui.label(value);
            ui.with_layout(left, |ui| ui.add(egui::Label::new(name).truncate()));
        })
    })
    .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::Task;
    use serde_json::json;

    /// What `add` draws in a panel `width` wide, a row of text per line, and how far right the text goes.
    fn drawn(width: f32, mut add: impl FnMut(&mut egui::Ui)) -> (String, f32) {
        let ctx = egui::Context::default();
        let mut result = (String::new(), 0.0);
        // Twice: a scroll area knows its content from the second frame.
        for _ in 0..2 {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 3000.0));
            let output = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                add(&mut ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 3000.0)))));
            });
            let texts = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t) } else { None });
            let (lines, right): (Vec<String>, Vec<f32>) = texts.map(|t| (t.galley.text().to_string(), t.pos.x + t.galley.rect.right())).unzip();
            result = (lines.join("\n"), right.into_iter().fold(0.0, f32::max));
            output.drop_without_applying_deltas();
        }
        result
    }

    fn book() -> Book {
        let usage = |input: u64, cost: f64| json!({ "input": input, "output": 0, "cache_read": input * 3, "cache_write": 0, "cost_usd": cost });
        let spent = |task: Option<(u32, &str)>, agent: &str, role: &str, usage| {
            json!({ "task": task.map(|(list, id)| json!({ "list": list, "id": id })), "agent": agent, "role": role, "model": "claude-opus-5-6", "usage": usage })
        };
        let run = |end: &str, spent: serde_json::Value, completed: serde_json::Value, gaps: serde_json::Value| {
            json!({ "started": 1_000_000, "updated": 1_003_600, "end": end, "spent": spent, "completed": completed, "waits": { "QA": { "blocked": 750.0, "restarting": 0.0 } }, "gaps": gaps })
        };
        let mut book = json!({
            "sessions": { "d1": { "last": usage(1, 0.1), "earlier": [], "total": usage(1000, 1.5) } },
            "tasks": { "3": 1 },
            "generation": 1,
            "runs": [
                run("crashed", json!([]), json!([]), json!([])),
                run("under_way", json!([
                    spent(Some((1, "3")), "Dev", "Developer", usage(1000, 1.5)),
                    spent(Some((0, "3")), "Dev", "Developer", usage(1000, 0.5)),
                    spent(None, "T-lead", "Team lead", usage(500_000, 2.0)),
                ]), json!([{ "list": 0, "id": "3" }, { "list": 1, "id": "3" }]), json!([["d0", "Dev", "untracked"]])),
            ]
        });
        // The first run is from before escalation existed.
        book["runs"][1]["escalations"] = json!([{ "task": { "list": 1, "id": "3" }, "agent": "Dev", "from": "sonnet", "to": "opus", "failures": 2, "at": 1_000_100 }]);
        serde_json::from_value(book).unwrap()
    }

    #[test]
    fn the_tab_shows_a_run_in_words_and_fits_a_narrow_panel() {
        let subject = "Fix the login of users whose names have more letters than fit on a line of this panel";
        let task: Task = serde_json::from_value(json!({ "id": "3", "subject": subject, "status": "completed" })).unwrap();
        let (book, list) = (book(), List { tasks: vec![task], version: 1, ..List::default() });
        for width in [470.0, 340.0].map(|w| w - 16.0) {
            let (text, right) = drawn(width, |ui| page(ui, Some(&book), Some(&list)));
            assert!(right <= width + 0.5, "at {width}: text ends at {right}\n{text}");
            for shown in ["This run", "2.0M tok · $4.00", "$2.00 (2 completed)", "75%", "12 min", "0 s", "#3 Fix the login", "#3 (no longer", "Dev went from sonnet to opus after 2 QA failures in a row. On opus since: 4.0k tok · $1.50", "Shared", "Team lead", "Partial data", "Earlier runs", "$0.00, tasks done: 0, partial"] {
                assert!(text.contains(shown), "no {shown:?} at {width} in\n{text}");
            }
        }
    }

    #[test]
    fn what_cannot_be_told_is_unavailable() {
        let mut book = book();
        book.runs.pop();
        let (text, _) = drawn(450.0, |ui| page(ui, Some(&book), None));
        assert_eq!(text.matches("Unavailable").count(), 2, "{text}");
        assert!(text.contains("Last run") && text.contains("did not exit normally") && !text.contains("Earlier runs"), "{text}");
        assert_eq!(drawn(450.0, |ui| page(ui, None, None)).0, "Loading…");
        assert!(drawn(450.0, |ui| page(ui, Some(&Book::default()), None)).0.starts_with("Nothing recorded yet"));
    }

    #[test]
    fn a_session_is_told_from_the_run() {
        let book = book();
        assert_eq!(drawn(450.0, |ui| session(ui, Some(&book), Some("d1"))).0, "This session 4.0k tok · $1.50");
        assert_eq!(drawn(450.0, |ui| run(ui, Some(&book))).0, "Team, this run 2.0M tok · $4.00 (partial)");
        // A session that has not reported yet, in a team whose run has not begun.
        assert_eq!(drawn(450.0, |ui| session(ui, None, None)).0, "This session 0 tok · $0.00");
        assert_eq!(drawn(450.0, |ui| run(ui, None)).0, "");
    }
}
