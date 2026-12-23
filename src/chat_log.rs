//! A conversation, shared by everything that shows or sends it, and the list that draws one: only the entries in view
//! are laid out, so a chat of thousands of entries costs what is on screen.

use crate::handoff::Sends;
use crate::runner::Entry;
use crate::team::SessionPolicy;
use crate::theme::{self, icon};
use bevy_egui::egui::{self, AtomExt, Event, Id, RichText, UiBuilder, emath::GuiRounding, text_selection::LabelSelectionState};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The entries of a conversation, oldest first. They are only ever added to, so one with the same `id` as a copy taken
/// earlier starts with that copy. Another history is another log. Entries are shared: a copy costs no text.
pub struct Log {
    id: u64,
    entries: Vec<Arc<Entry>>,
}

impl Default for Log {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), entries: Vec::new() }
    }
}

impl FromIterator<Entry> for Log {
    fn from_iter<T: IntoIterator<Item = Entry>>(entries: T) -> Self {
        let mut log = Self::default();
        log.extend(entries);
        log
    }
}

impl Log {
    pub fn push(&mut self, entry: Entry) {
        self.entries.push(Arc::new(entry));
    }

    pub fn extend(&mut self, entries: impl IntoIterator<Item = Entry>) {
        self.entries.extend(entries.into_iter().map(Arc::new));
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.entries.iter().map(|e| &**e)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Another log that starts with these entries. Not `Clone`: two logs that grow apart must not share an id.
    pub fn fork(&self) -> Self {
        Self { entries: self.entries.clone(), ..Self::default() }
    }

    /// This log and then `later`, as another log.
    pub fn followed_by(self, later: Log) -> Self {
        Self { entries: [self.entries, later.entries].concat(), ..Self::default() }
    }

    /// Where it ends now, for `after`.
    pub fn end(&self) -> End {
        End { id: self.id, at: self.len(), last: self.entries.last().cloned() }
    }

    /// The entries added since `end` was this, or since it was that of a log this one is forked from; None when it was
    /// another's.
    pub fn after(&self, end: &End) -> Option<&[Arc<Entry>]> {
        // Logs only share an entry, at the same place, when they share all before it too.
        let shared = || end.last.as_ref().is_some_and(|last| self.entries.get(end.at - 1).is_some_and(|e| Arc::ptr_eq(e, last)));
        self.entries.get(end.at..).filter(|_| end.id == self.id || shared())
    }

    /// The last `n` entries.
    pub fn last(&self, n: usize) -> &[Arc<Entry>] {
        &self.entries[self.len().saturating_sub(n)..]
    }
}

/// Where a log ended at some time.
pub struct End {
    id: u64,
    at: usize,
    last: Option<Arc<Entry>>,
}

/// How far above and below what is on screen entries are laid out, in points, so that slow scrolling only ever brings in
/// entries whose height is known.
const AROUND: f32 = 300.0;

/// About what an entry takes besides its wrapped text: the space inside a bubble or card and the one below it.
const HEAD: f32 = 44.0;

/// The space around the entries, and the one between two of them.
const PAD: f32 = 24.0;
const GAP: f32 = 20.0;

/// The widest a message gets, for its lines to stay readable.
const WIDTH: f32 = 680.0;

/// Whose conversation is shown.
#[derive(Default)]
pub struct Who<'a> {
    /// The agent's name, above what it says.
    pub name: &'a str,
    /// The team's launch tag, which session names are shown without.
    pub tag: &'a str,
    /// The session name of the team's lead.
    pub lead: &'a str,
    /// The log can still grow, so a message without an outcome is on its way.
    pub live: bool,
    /// The agent is in a turn: the last calls say what it does.
    pub working: bool,
}

/// Tool calls that follow each other, shown as one row until the user opens it.
struct Fold {
    /// Its entries: the calls, and outcomes between and after them that draw nothing.
    range: Range<usize>,
    /// The newest call.
    last: usize,
    calls: usize,
    open: bool,
}

/// Whether a tool line is a call, as "Bash: ls". The app's own notes are lines too: sentences, some after the session policy.
pub fn is_call(line: &str) -> bool {
    let name = line.split(": ").next().unwrap_or_default();
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && SessionPolicy::ALL.iter().all(|p| p.label() != name)
}

/// A conversation on screen. Keep one per chat: it knows how tall each entry is and what the user is reading.
pub struct View {
    /// Its own copy, brought up to date by `follow`.
    log: Log,
    /// The id of the first log it showed. A log that only continues that one keeps the entries' widget ids.
    history: u64,
    /// The messages between agents in `log` and their outcomes, by index: what `Sends` is made of.
    sends: Vec<usize>,
    folds: Vec<Fold>,
    /// The entries with the agent's name above them: what it says first after somebody else.
    named: Vec<bool>,
    /// Nobody else has spoken since the agent did.
    spoke: bool,
    /// How far down each entry moves the next one: as last laid out, a guess before that.
    steps: Vec<f32>,
    /// The width, pixels per point and line height `steps` are for.
    fit: (f32, f32, f32),
    /// The height of what follows the entries.
    tail: f32,
    /// How far the view is scrolled down.
    offset: f32,
    /// Whether it follows new entries while scrolled to the end; otherwise it opens at the top.
    sticks: bool,
    at_end: bool,
    /// The entries holding the two ends of the text selection.
    ends: Option<[usize; 2]>,
    /// Everything to copy was laid out in the previous pass.
    ready_to_copy: bool,
    /// The entry whose right-click menu is open.
    menu: Option<usize>,
}

impl View {
    /// A chat that stays at its end while messages come in.
    pub fn live() -> Self {
        Self {
            log: Log::default(),
            history: 0,
            sends: Vec::new(),
            folds: Vec::new(),
            named: Vec::new(),
            spoke: false,
            steps: Vec::new(),
            fit: (400.0, 0.0, 0.0),
            tail: 0.0,
            offset: 0.0,
            sticks: true,
            at_end: true,
            ends: None,
            ready_to_copy: false,
            menu: None,
        }
    }

    /// A past conversation, from its start.
    pub fn past(log: &Log) -> Self {
        let mut view = Self { sticks: false, at_end: false, ..Self::live() };
        view.follow(log);
        view
    }

    pub fn log(&self) -> &Log {
        &self.log
    }

    /// Takes the entries `log` has beyond those here. Another history replaces what is shown, except that one which
    /// starts the same (an agent restarted with its chat, a worker that reconnected) leaves that part in place.
    pub fn follow(&mut self, log: &Log) {
        if log.id != self.log.id {
            let same = self.log.iter().zip(log.iter()).take_while(|(a, b)| a == b).count();
            if same < self.log.len() || same == 0 {
                *self = Self { history: log.id, sticks: self.sticks, at_end: self.sticks, ..Self::live() };
            }
            self.log.id = log.id;
        }
        let from = self.log.len();
        if log.len() <= from {
            return;
        }
        self.log.entries.extend_from_slice(&log.entries[from..]);
        let new = self.log.entries.iter().enumerate().skip(from);
        self.sends.extend(new.clone().filter(|(_, e)| matches!(***e, Entry::Send(_) | Entry::Outcome(_))).map(|(i, _)| i));
        let sends = Sends::of(self.sends.iter().map(|&i| &*self.log.entries[i]));
        for (i, entry) in new {
            let fold = self.folds.last_mut().filter(|f| f.range.end == i);
            let (mut step, mut named) = (guess(entry, self.fit.0), false);
            match &**entry {
                Entry::Tool(line) if is_call(line) => match fold {
                    Some(f) => {
                        (f.range.end, f.last, f.calls) = (i + 1, i, f.calls + 1);
                        if !f.open {
                            step = 0.0;
                        }
                    }
                    None => self.folds.push(Fold { range: i..i + 1, last: i, calls: 1, open: false }),
                },
                Entry::Outcome(o) if sends.draws(o) => {
                    if let Some(f) = fold {
                        f.range.end = i + 1;
                    }
                }
                Entry::Assistant(_) => named = !std::mem::replace(&mut self.spoke, true),
                Entry::User(_) | Entry::Incoming { .. } | Entry::Error(_) => self.spoke = false,
                _ => {}
            }
            self.steps.push(step);
            self.named.push(named);
        }
    }

    /// Draws the conversation in a scroll area that takes the space left, with `after` below it. `entry` draws one entry.
    pub fn show(&mut self, ui: &mut egui::Ui, who: &Who, entry: impl FnMut(&mut egui::Ui, &Entry, &Sends), after: impl FnOnce(&mut egui::Ui)) {
        let width = (ui.available_width() - 2.0 * PAD).min(WIDTH).floor();
        let fit = (width, ui.pixels_per_point(), ui.text_style_height(&egui::TextStyle::Body));
        // What was at the top of the view, as an entry and how much of it was above.
        let mut reading = None;
        let mut around = AROUND;
        if fit != self.fit {
            let (i, above) = self.at(self.offset as f64);
            // Wrapped text keeps its area, a single line its height.
            let ratio = self.fit.0 / fit.0.max(1.0);
            for step in self.steps.iter_mut().filter(|s| **s > HEAD) {
                *step = (HEAD + (*step - HEAD) * ratio).round_to_pixels(fit.1);
            }
            self.fit = fit;
            // They are guesses now: measure enough to fill the view in this pass, for the next one to be right.
            around += ui.available_height();
            if let Some(step) = self.steps.get(i).copied().filter(|_| self.offset > PAD) {
                reading = Some((i, above, step));
                self.offset = PAD + (total(&self.steps[..i]) + (above * step) as f64) as f32;
            }
        }
        if self.at_end {
            self.offset = (total(&self.steps) as f32 + self.tail - ui.available_height()).max(0.0);
        }
        let (mut from, mut moved) = (0.0, 0.0);
        let out = egui::ScrollArea::vertical()
            .id_salt(("chat", self.history))
            .auto_shrink(false)
            // An animation heads for a fixed offset, which measuring an entry above makes wrong.
            .animated(false)
            .vertical_scroll_offset(self.offset)
            .show_viewport(ui, |ui, viewport| {
                from = viewport.min.y;
                // The last entry brings the space below it.
                let margin = egui::Margin { bottom: (PAD - GAP) as i8, ..(PAD as i8).into() };
                egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                    ui.set_width(width);
                    crate::keep_label_selection(ui, |ui| moved = self.rows(ui, viewport.translate(egui::vec2(0.0, -PAD)), around, who, entry));
                    let end = ui.cursor().top();
                    after(ui);
                    if ui.cursor().top() > end {
                        ui.add_space(GAP);
                    }
                });
            });
        self.tail = out.content_size.y + moved - total(&self.steps) as f32;
        let end = (out.content_size.y - out.inner_rect.height()).max(0.0) + moved;
        let scrolled_to = out.state.offset.y + moved;
        self.offset = scrolled_to;
        // Entries that turned out shorter move the end up, and the scroll area with it: the user did not scroll away.
        if self.at_end && (out.state.offset.y >= from || scrolled_to >= end - 0.5) {
            self.offset = end;
        } else if let Some((i, above, step)) = reading {
            self.offset += above * (self.steps[i] - step);
        }
        self.at_end = self.sticks && self.offset >= end - 0.5;
        // Laying entries out changed where the view must be, or left it past the end: show that in this frame already.
        if (self.offset - scrolled_to).abs() > 0.5 || from + moved > end + 0.5 {
            ui.ctx().request_discard("chat entries were measured");
        }
    }

    /// The entry `offset` is in, and what part of it is above that.
    fn at(&self, offset: f64) -> (usize, f32) {
        let offset = (offset - PAD as f64).max(0.0);
        let mut top = 0.0;
        for (i, step) in self.steps.iter().enumerate() {
            if top + *step as f64 > offset {
                return (i, ((offset - top) / *step as f64) as f32);
            }
            top += *step as f64;
        }
        (0, 0.0)
    }

    /// Lays out the entries in `viewport` and up to `around` points from it, and those a selection or an open menu needs.
    /// Returns how much taller the entries above the view turned out to be: they are drawn where they were expected, so
    /// that what is in view stays put, and the caller moves the view along with them.
    fn rows(&mut self, ui: &mut egui::Ui, viewport: egui::Rect, around: f32, who: &Who, mut draw: impl FnMut(&mut egui::Ui, &Entry, &Sends)) -> f32 {
        let ctx = ui.ctx().clone();
        let mut selected = LabelSelectionState::ends(&ctx);
        self.ends = self.ends.filter(|_| selected.is_some());
        // Entries to lay out wherever they are: egui only keeps a selection whose two ends it sees, and only copies what
        // it sees.
        let mut always = self.ends.map_or([0..0, 0..0], |[a, b]| [a..a + 1, b..b + 1]);
        let copy = |e: &Event| matches!(e, Event::Copy | Event::Cut);
        let all = crate::all_selected(&ctx);
        if (all || self.ends.is_some()) && ui.input(|i| i.events.iter().any(copy)) {
            always[0] = if all { 0..self.steps.len() } else { self.ends.map_or(0..0, |[a, b]| a.min(b)..a.max(b) + 1) };
            // A table has no text to copy in the pass it is new in, and what is not measured is not where it belongs:
            // lay everything out now and copy in the next pass.
            if !self.ready_to_copy {
                ui.input_mut(|i| i.events.retain(|e| !copy(e)));
                ui.data_mut(|d| d.insert_temp(Id::new(crate::COPY_SELECTION), true));
                ctx.request_discard("the text to copy was laid out");
            }
            self.ready_to_copy = !self.ready_to_copy;
        }

        // An entry draws its own menu, which closes once it is not drawn.
        let menu = self.menu.take();

        let mut sends = Sends::of(self.sends.iter().map(|&i| &*self.log.entries[i]));
        sends.live = who.live;
        sends.lead = who.lead;
        let origin = ui.cursor().min;
        let (view_top, view_bottom) = (viewport.min.y as f64, viewport.max.y as f64);
        // In f64: a long log is millions of points tall, where an f32 is off by a fraction of one.
        let (mut top, mut moved, mut in_view) = (0.0_f64, 0.0, false);
        let mut folds = self.folds.iter_mut().peekable();
        for (i, entry) in self.log.entries.iter().enumerate() {
            while folds.next_if(|f| f.range.end <= i).is_some() {}
            let mut fold = folds.peek_mut().filter(|f| f.range.start <= i);
            // Folded calls are not drawn, so a copy of the log is without them.
            if fold.as_ref().is_some_and(|f| !f.open && f.range.start < i) {
                continue;
            }
            let step = self.steps[i] as f64;
            in_view |= top + step > view_top;
            let near = top + step >= view_top - around as f64 && top <= view_bottom + around as f64;
            if near || menu == Some(i) || always.iter().any(|r| r.contains(&i)) {
                let rect = egui::Rect::from_min_size(egui::pos2(origin.x, (origin.y as f64 + top) as f32), egui::vec2(ui.available_width(), viewport.height()));
                // An id of its own, whatever is drawn before it: that keeps its selection and scrolled tables.
                let id = Id::new(("chat entry", self.history, i));
                let drawn = ui.scope_builder(UiBuilder::new().id(id).max_rect(rect), |ui| {
                    if let Some(f) = fold.as_mut().filter(|f| f.range.start == i) {
                        let newest = if let Entry::Tool(call) = &*self.log.entries[f.last] { call } else { "" };
                        let newest = (who.working && f.range.end == self.steps.len()).then(|| crate::untag(newest, who.tag));
                        if fold_row(ui, f, newest) {
                            f.open = !f.open;
                            self.steps[i + 1..f.range.end].fill(if f.open { CALL } else { 0.0 });
                            // The row stays where the user clicked it.
                            self.at_end = false;
                        }
                    }
                    if self.named[i] {
                        theme::caption(ui, who.name);
                        ui.add_space(12.0);
                    }
                    if fold.as_ref().is_none_or(|f| f.open) {
                        draw(ui, entry, &sends);
                    }
                });
                let height = drawn.response.rect.height();
                let gap = match &fold {
                    Some(f) if !f.open => 8.0,
                    Some(f) if i < f.last => 4.0,
                    _ => GAP,
                };
                // Whole pixels: a fraction would add up to text that shifts by one while entries above are measured.
                self.steps[i] = if height > 0.0 { (height + gap).round_to_pixels(self.fit.1) } else { 0.0 };
                if ui.data_mut(|d| d.remove_temp::<bool>(Id::new(crate::OPEN_MENU))).is_some() {
                    self.menu = Some(i);
                }
                let now = LabelSelectionState::ends(&ctx);
                if now != selected {
                    // The ends that moved are in this entry.
                    self.ends = now.map(|now| [0, 1].map(|e| if selected.is_some_and(|s| s[e] == now[e]) { self.ends.map_or(i, |ends| ends[e]) } else { i }));
                    selected = now;
                }
            }
            if in_view {
                top += self.steps[i] as f64;
            } else {
                moved += self.steps[i] as f64 - step;
                top += step;
            }
        }
        if top > 0.0 {
            let spacing = ui.spacing().item_spacing.y;
            ui.advance_cursor_after_rect(egui::Rect::from_min_size(origin, egui::vec2(ui.available_width(), top as f32 - spacing)));
        }
        moved as f32
    }
}

/// The row that stands for the calls of `fold`, with the `newest` one while the agent works; whether it was clicked.
fn fold_row(ui: &mut egui::Ui, fold: &Fold, newest: Option<String>) -> bool {
    let calls = if fold.calls == 1 { "1 tool call".into() } else { format!("{} tool calls", fold.calls) };
    let text = newest.as_ref().map_or(calls.clone(), |call| format!("{calls} · {call}"));
    // As wide open as closed.
    let chevron = RichText::new(if fold.open { icon::OPEN } else { icon::CLOSED }).size(15.0).atom_size(egui::vec2(10.0, 21.0));
    let row = ui.scope(|ui| {
        ui.spacing_mut().button_padding.x = 4.0;
        ui.add(egui::Button::new((chevron, text.atom_shrink(true))).frame_when_inactive(false).stroke(egui::Stroke::NONE).gap(10.0).truncate())
    });
    match newest {
        Some(call) => row.inner.on_hover_text(call).clicked(),
        None => row.inner.clicked(),
    }
}

fn total(steps: &[f32]) -> f64 {
    steps.iter().map(|s| *s as f64).sum()
}

/// About how far down a call in an open fold moves the next one.
const CALL: f32 = 20.0;

/// Roughly how far down an entry not laid out yet moves the next one.
fn guess(entry: &Entry, width: f32) -> f32 {
    let text = match entry {
        Entry::User(t) | Entry::Incoming { text: t, .. } | Entry::Assistant(t) | Entry::Error(t) => t,
        Entry::Send(a) => &a.text,
        Entry::Tool(_) => return 40.0,
        Entry::Outcome(_) => return 0.0,
    };
    let lines: f32 = text.lines().map(|l| (l.len() as f32 * 7.0 / width).ceil().max(0.5)).sum();
    HEAD + lines * 22.0
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::handoff::{Attempt, Outcome, SendState};
    use crate::runner::Agent;
    use crate::tests::Log as Chat;
    use std::time::{Duration, Instant};

    /// Entry `i` of a made-up conversation: prose of any length, tool lines, messages, code, tables, lists and links.
    /// All but the outcomes, which draw nothing, carry their number as "i00042".
    pub fn entry(i: usize) -> Entry {
        let prose = |n: usize| {
            let words = ["the", "worker", "reads", "every", "task", "before", "it", "starts,", "then", "reports", "back", "to", "its", "lead."];
            (0..n).map(|w| words[(w * 7 + i) % words.len()]).collect::<Vec<_>>().join(" ")
        };
        let send = |i: usize| (format!("toolu_{i}"), format!("Dev-{}", i % 3));
        match i % 10 {
            0 => Entry::User(format!("Do i{i:05}: {}", prose(12))),
            1 => Entry::Assistant(format!("Answer i{i:05}. {}\n\n{}\n\n**In short:** {}", prose(60), prose(40 + i % 90), prose(9))),
            2 | 3 => Entry::Tool(format!("Bash: cargo test --release i{i:05}")),
            4 => Entry::Assistant(format!("Code i{i:05}:\n\n```rust\nfn step_{i}(input: &str) -> usize {{\n{}}}\n```\n\n{}", "    let n = input.len();\n".repeat(3 + i % 12), prose(20))),
            5 => Entry::Assistant(format!("Table i{i:05}:\n\n| File | Lines | State |\n|---|---|---|\n{}\n{}", format!("| `src/file_{i}.rs` | {i} | **done** |\n").repeat(2 + i % 7), prose(15))),
            6 => {
                let (id, to) = send(i);
                Entry::Send(Attempt { session: "s".into(), id, to, text: format!("i{i:05} {}", prose(30)), retry_of: None })
            }
            7 => {
                let (id, to) = send(i - 1);
                let (state, detail) = if i % 50 == 7 { (SendState::Failed, "No agent is reachable.") } else { (SendState::Sent, "") };
                Entry::Outcome(Outcome { session: "s".into(), id, to, state, detail: detail.into() })
            }
            8 => Entry::Incoming { from: "Lead".into(), text: format!("See https://example.org/i{i:05} and [the docs](https://example.org/docs/{i}). {}", prose(25)) },
            _ => Entry::Assistant(format!("Steps i{i:05}:\n\n1. {}\n2. {}\n   - `item` {}\n\n{}", prose(8), prose(14), prose(5), prose(30))),
        }
    }

    /// The numbers of the entries in `text`, in order.
    pub fn numbers(text: &str) -> Vec<usize> {
        text.split(|c: char| !c.is_ascii_alphanumeric()).filter_map(|w| w.strip_prefix('i').filter(|n| n.len() == 5)?.parse().ok()).collect()
    }

    /// What `numbers` finds where entries `range` are all there, once each.
    pub fn all(range: Range<usize>) -> Vec<usize> {
        range.filter(|i| i % 10 != 7).collect()
    }

    /// The same where they are drawn, the calls folded.
    pub fn drawn(range: Range<usize>) -> Vec<usize> {
        all(range).into_iter().filter(|i| ![2, 3].contains(&(i % 10))).collect()
    }

    pub const DEV: Who = Who { name: "Dev", tag: "", lead: "T-lead", live: true, working: false };

    /// The numbered entries in view and where each is.
    fn in_view(chat: &Chat) -> Vec<(usize, f32)> {
        let rows = chat.text.iter().filter(|(rect, _)| rect.top() > 20.0 && rect.bottom() < chat.size.y + 1.0);
        rows.flat_map(|(rect, text)| numbers(text).into_iter().map(|n| (n, rect.top()))).collect()
    }

    fn live(log: &Log) -> Chat {
        let mut view = View::live();
        view.follow(log);
        Chat::showing(view)
    }

    const AT: egui::Pos2 = egui::pos2(200.0, 300.0);

    /// Turns the wheel, and waits until it has all been scrolled.
    fn scroll(chat: &mut Chat, delta: f32) {
        chat.scroll(AT, egui::vec2(0.0, delta));
        let mut before = Vec::new();
        while in_view(chat) != before {
            before = in_view(chat);
            chat.frame(vec![]);
        }
    }

    #[test]
    fn what_is_read_stays_put_while_replies_come_in() {
        let mut log: Log = (0..ENTRIES).map(entry).collect();
        let mut chat = live(&log);
        assert_eq!(in_view(&chat).last().unwrap().0, ENTRIES - 1, "opens at the end");

        // Up through entries never laid out before: from frame to frame, all that stays in view moves by the same amount,
        // and in the end as far as the wheel turned.
        let (mut turned, mut went) = (0.0, 0.0);
        let mut frame = |chat: &mut Chat, delta: f32| {
            let before = in_view(chat);
            let (unit, phase) = (egui::MouseWheelUnit::Point, egui::TouchPhase::Move);
            let wheel = Event::MouseWheel { unit, delta: egui::vec2(0.0, delta), phase, modifiers: Default::default() };
            chat.frame(vec![Event::PointerMoved(AT), wheel]);
            let after = in_view(chat);
            let moves: Vec<f32> = after.iter().filter_map(|(n, y)| Some(y - before.iter().find(|(b, _)| b == n)?.1)).collect();
            assert!(moves.iter().all(|m| (m - moves[0]).abs() < 0.5), "{moves:?}");
            assert!(!moves.is_empty() && chat.laid_out < 100, "{moves:?}, {} laid out", chat.laid_out);
            turned += delta;
            went += moves[0];
        };
        for _ in 0..150 {
            frame(&mut chat, 90.0);
        }
        for _ in 0..10 {
            frame(&mut chat, 0.0);
        }
        assert!((turned - went).abs() < 2.0, "turned {turned}, went {went}");

        let reading = in_view(&chat);
        for i in ENTRIES..ENTRIES + 20 {
            log.push(entry(i));
            chat.view.follow(&log);
            chat.frame(vec![]);
            assert_eq!(in_view(&chat), reading, "after entry {i}");
        }
        // Back at the end, it follows again.
        scroll(&mut chat, -1e6);
        for i in ENTRIES + 20..ENTRIES + 40 {
            log.push(entry(i));
            chat.view.follow(&log);
            chat.frame(vec![]);
            assert_eq!(Some(in_view(&chat).last().unwrap().0), drawn(i - 5..i + 1).pop());
        }
    }

    #[test]
    fn calls_in_a_row_are_one_row_until_it_is_opened() {
        let tool = |line: &str| Entry::Tool(line.into());
        // The outcome of a message is drawn with it, so it does not part the calls it came in between.
        let mut log: Log = [entry(16), tool("Bash: ls"), entry(17), tool("Read: a.rs"), tool("mcp__queue__list"), tool("Restarted, as you asked"), tool("Edit: a.rs")].into_iter().collect();
        let (ctx, mut view) = (crate::tests::context(), View::live());
        let mut draw = |log: &Log, working, click| {
            view.follow(log);
            let who = Who { working, ..DEV };
            let texts = crate::worktree::tests::draw(&ctx, 500.0, click, |ui| view.show(ui, &who, |ui, entry, sends| crate::chat_entry(ui, entry, "", sends), |_| {}));
            let rows = texts.into_iter().map(|(r, t)| (t, r.top())).filter(|(t, _)| ![icon::OPEN, icon::CLOSED].contains(&t.as_str()));
            rows.skip_while(|(t, _)| !t.contains("tool call")).collect::<Vec<_>>()
        };
        let names = |rows: &[(String, f32)]| rows.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>();
        let closed = draw(&log, false, None);
        assert_eq!(names(&closed), ["3 tool calls", "Restarted, as you asked", "1 tool call"]);
        let open = draw(&log, false, Some("3 tool calls"));
        assert_eq!(names(&open), ["3 tool calls", "Bash: ls", "Read: a.rs", "mcp__queue__list", "Restarted, as you asked", "1 tool call"]);
        assert_eq!(open[0], closed[0], "the row stays where it was clicked");
        // Only the last calls say what the agent does now, and only while it works.
        log.push(tool("Bash: cargo test"));
        assert_eq!(names(&draw(&log, true, Some("3 tool calls"))), ["3 tool calls", "Restarted, as you asked", "2 tool calls · Bash: cargo test"]);
        log.push(Entry::Error("No connection".into()));
        assert_eq!(names(&draw(&log, true, None))[2..], ["2 tool calls", "Error", "No connection"]);
        log.push(Entry::Incoming { from: "T-lead".into(), text: "Go on".into() });
        assert_eq!(names(&draw(&log, true, None))[5..], ["From Team lead", "Go on"]);
    }

    #[test]
    fn the_apps_own_notes_are_not_calls() {
        assert!(["Bash: ls -l: x", "TaskList", "mcp__crewdinator-queue__list_workers: a"].iter().all(|line| is_call(line)));
        for policy in SessionPolicy::ALL {
            assert!(!is_call(&format!("{}: new session for task #2", policy.label())));
        }
        assert!(!["New session, as you asked", "Task #1 reopened: back on its session", "Message to Bob: not sent"].iter().any(|line| is_call(line)));
    }

    #[test]
    fn a_selection_spans_screens() {
        use egui::PointerButton::Primary;
        let mut log: Log = (0..ENTRIES).map(entry).collect();
        let mut chat = live(&log);
        scroll(&mut chat, 20_000.0);
        for down in [true, false] {
            // The row with an entry's number, from before it to behind it: where the drag starts or ends.
            let row = |chat: &Chat, n: usize| {
                let rect = chat.text.iter().find(|(r, t)| r.top() > 20.0 && numbers(t).contains(&n)).unwrap().0;
                [rect.left_center() + egui::vec2(0.5, 0.0), rect.right_center() - egui::vec2(0.5, 0.0)]
            };
            let rows = in_view(&chat);
            let first = if down { rows[0].0 } else { rows[rows.len() - 1].0 };
            let from = row(&chat, first)[!down as usize];
            chat.frame(vec![Event::PointerMoved(from)]);
            chat.frame(vec![Chat::button(from, Primary, true)]);
            // Held outside the log, the drag scrolls it.
            let outside = egui::pos2(200.0, if down { chat.size.y + 90.0 } else { -90.0 });
            for _ in 0..60 {
                chat.frame(vec![Event::PointerMoved(outside)]);
                assert!(chat.laid_out < 150, "{}", chat.laid_out);
            }
            chat.frame(vec![Event::PointerMoved(AT)]);
            let rows = in_view(&chat);
            let last = rows[rows.len() / 2].0;
            let to = row(&chat, last)[down as usize];
            chat.frame(vec![Event::PointerMoved(to)]);
            chat.frame(vec![Chat::button(to, Primary, false)]);
            let expected = drawn(first.min(last)..first.max(last) + 1);
            assert!(expected.len() > 30, "{expected:?}");
            let copied = chat.copy();
            let got = numbers(&copied);
            assert!(got == expected, "from {first} to {last} gave {:?} to {:?}, {} for {}", got.first(), got.last(), got.len(), expected.len());

            // Half way it is all selected; far from both ends it is still there, also with new entries coming in.
            scroll(&mut chat, if down { 2000.0 } else { -2000.0 });
            let shown = chat.text.iter().filter(|(r, _)| r.top() > 20.0 && r.bottom() < chat.size.y).count();
            assert!(chat.frame(vec![]).len() >= shown, "{shown} rows in view");
            for away in [-15_000.0, 60_000.0, -45_000.0] {
                scroll(&mut chat, away);
                log.push(entry(log.len()));
                chat.view.follow(&log);
                chat.frame(vec![]);
                assert!(chat.laid_out < 150, "{}", chat.laid_out);
                let reading = in_view(&chat);
                assert!(chat.copy() == copied, "{away} away");
                chat.frame(vec![]);
                assert_eq!(in_view(&chat), reading, "copying moved the view");
            }
        }
    }

    #[test]
    fn ctrl_a_takes_the_complete_transcript() {
        let log: Log = (0..ENTRIES).map(entry).collect();
        let mut chat = live(&log);
        scroll(&mut chat, 5_000.0);
        let reading = in_view(&chat);
        chat.frame(vec![Chat::key(egui::Key::A, egui::Modifiers::COMMAND)]);
        for _ in 0..3 {
            assert!(!chat.frame(vec![]).is_empty() && chat.laid_out < 100, "{} laid out", chat.laid_out);
        }
        let copied = chat.copy();
        assert_eq!(numbers(&copied), drawn(0..ENTRIES));
        // Code and table cells are text like any other.
        assert_eq!(copied.matches("fn step_").count(), ENTRIES / 10);
        assert_eq!(copied.matches("let n = input.len();").count(), (4..ENTRIES).step_by(10).map(|i| 3 + i % 12).sum::<usize>());
        assert_eq!(copied.matches("src/file_").count(), (5..ENTRIES).step_by(10).map(|i| 2 + i % 7).sum::<usize>());
        chat.frame(vec![]);
        assert!(chat.laid_out < 100, "{} laid out", chat.laid_out);
        assert_eq!(in_view(&chat), reading, "copying moved the view");
    }

    /// A message with a table wider than the chat, for one long cell or for columns that no single row fills, and a line
    /// after it.
    fn wide(i: usize) -> Entry {
        let cell = |r: usize, c: usize| match i % 2 {
            0 if r == c => "wide ".repeat(9),
            1 if r == 1 && c == i % 3 => "wide ".repeat(24),
            _ => "x".into(),
        };
        let row = |r: usize| format!("| {} | {} | {} |\n", cell(r, 0), cell(r, 1), cell(r, 2));
        let text = format!("Wide {i}:\n\n{}|---|---|---|\n{}{}\nafter", row(0), row(1), row(2));
        match i % 4 {
            0 => Entry::User(text),
            1 => Entry::Assistant(text),
            2 => Entry::Incoming { from: "Lead".into(), text },
            _ => Entry::Error(text),
        }
    }

    #[test]
    fn an_entry_is_as_tall_when_first_laid_out_as_it_stays() {
        let log: Log = (0..20).map(wide).chain((0..40).map(entry)).collect();
        for width in [300.0, 420.0, 700.0] {
            let (ctx, mut view) = (egui::Context::default(), View::past(&log));
            let mut frame = |n: usize| {
                let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 60_000.0)));
                let input = egui::RawInput { screen_rect, time: Some(n as f64 / 60.0), ..Default::default() };
                ctx.run_ui(input, |ui| view.show(ui, &DEV, |ui, entry, sends| crate::chat_entry(ui, entry, "", sends), |_| {})).drop_without_applying_deltas();
                view.steps.clone()
            };
            ctx.options_mut(|o| o.max_passes = 1.try_into().unwrap());
            let first = frame(0);
            for n in 1..20 {
                assert_eq!(frame(n), first, "{width} wide, frame {n}");
            }
        }
    }

    #[test]
    fn a_copy_is_the_text_that_laying_out_everything_gives() {
        let log: Log = (0..500).flat_map(|i| [entry(i), wide(i)]).collect();
        let mut chat = live(&log);
        chat.frame(vec![Chat::key(egui::Key::A, egui::Modifiers::COMMAND)]);
        let ctx = egui::Context::default();
        let mut copied = None;
        for events in [vec![], vec![Chat::key(egui::Key::A, egui::Modifiers::COMMAND)], vec![Event::Copy]] {
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, chat.size));
            let output = ctx.run_ui(egui::RawInput { screen_rect, events, ..Default::default() }, |ui| {
                ui.label("A label outside the log");
                before(ui, &log, |ui, entry, sends| crate::chat_entry(ui, entry, "", sends));
            });
            copied = output.platform_output.commands.iter().find_map(|c| if let egui::OutputCommand::CopyText(t) = c { Some(t.clone()) } else { None });
            output.drop_without_applying_deltas();
        }
        assert_eq!(chat.copy(), copied.unwrap());
    }

    #[test]
    fn code_tables_and_links_are_selected_and_keep_their_place() {
        let wide = "wide ".repeat(60);
        let table = format!("| Head |\n|---|\n| cell {wide} |\n");
        let messages = ["First words", "```rust\nlet a = 1;\nlet b = 2;\n```", &table, "Ask https://a.io or [the docs](https://b.io).", "Last words"];
        let filler = "A line that fills the log.\n\n".repeat(80);
        let log: Log = messages.iter().chain([&filler.as_str()]).map(|m| Entry::Assistant(m.to_string())).collect();
        let mut chat = Chat::showing(View::past(&log));
        let start = |chat: &Chat, text: &str| chat.text.iter().find(|(_, t)| t.contains(text)).unwrap().0.left_center() + egui::vec2(1.0, 0.0);

        // Across all of them, and within the code only.
        let (first, last) = (start(&chat, "First"), chat.row("Last words"));
        let selected = chat.drag(first, last);
        let code = chat.row("let b");
        assert!(selected.iter().any(|r| r.contains(code)), "the code is not highlighted: {selected:?}");
        let copied = chat.copy();
        for text in ["First words", "let a = 1;\nlet b = 2;", "Head", "cell wide", "https://a.io", "the docs"] {
            assert_eq!(copied.matches(text).count(), 1, "{text} in {copied:?}");
        }
        let (a, b) = (start(&chat, "let a"), start(&chat, "let b"));
        chat.drag(a, b);
        assert_eq!(chat.copy(), "let a = 1;\n");

        // A table scrolled sideways is as it was left when it comes back.
        let cell = start(&chat, "cell");
        chat.scroll(cell, egui::vec2(-80.0, 0.0));
        let (left, top) = (start(&chat, "cell").x, start(&chat, "First").y);
        assert_eq!(left, cell.x - 80.0);
        scroll(&mut chat, -2_000.0);
        assert!(!chat.text.iter().any(|(r, t)| t.contains("cell") && r.top() > 0.0), "still in view");
        scroll(&mut chat, 2_000.0);
        assert_eq!((start(&chat, "cell").x, start(&chat, "First").y), (left, top));
    }

    #[test]
    fn an_open_menu_stays_while_replies_come_in() {
        use egui::PointerButton::{Primary, Secondary};
        let mut log: Log = (0..100).map(entry).collect();
        let mut chat = live(&log);
        let (n, y) = in_view(&chat)[0];
        let at = egui::pos2(100.0, y + 5.0);
        chat.frame(vec![Event::PointerMoved(at)]);
        chat.frame(vec![Chat::button(at, Secondary, true)]);
        chat.frame(vec![Chat::button(at, Secondary, false)]);
        chat.frame(vec![]);
        let copy = chat.row("Copy");
        for i in 100..160 {
            log.push(entry(i));
            chat.view.follow(&log);
            chat.frame(vec![]);
            assert_eq!(chat.row("Copy"), copy, "after entry {i}");
        }
        assert!(!in_view(&chat).iter().any(|(i, _)| *i == n) && chat.laid_out < 100, "{} laid out", chat.laid_out);
        chat.frame(vec![Event::PointerMoved(copy)]);
        chat.frame(vec![Chat::button(copy, Primary, true)]);
        chat.frame(vec![Chat::button(copy, Primary, false)]);
        assert_eq!(numbers(chat.copied.as_deref().unwrap()), [n]);
        // Closed, its entry is one like any other.
        chat.frame(vec![]);
        chat.frame(vec![]);
        assert_eq!(chat.view.menu, None);
    }

    #[test]
    fn a_resized_window_shows_the_same_part() {
        let log: Log = (0..ENTRIES).map(entry).collect();
        let mut chat = live(&log);
        scroll(&mut chat, 9_000.0);
        let at = |chat: &Chat| chat.view.at(chat.view.offset as f64);
        let (top, above) = at(&chat);
        for width in [400.0, 340.0, 341.0, 700.0, 300.0, 420.0] {
            chat.size.x = width;
            for _ in 0..3 {
                chat.frame(vec![]);
                let (now, part) = at(&chat);
                assert!(now == top && (part - above).abs() < 0.05, "{width}: {top} + {above} became {now} + {part}");
                assert!(chat.laid_out < 100, "{} laid out", chat.laid_out);
            }
            // Nothing is drawn over something else.
            let rows: Vec<_> = chat.text.iter().map(|(r, _)| *r).filter(|r| r.top() > 20.0).collect();
            for (i, a) in rows.iter().enumerate() {
                for b in &rows[i + 1..] {
                    let both = a.intersect(*b);
                    assert!(both.width() < 1.0 || both.height() < 1.0, "{width}: {a:?} and {b:?} overlap");
                }
            }
        }
        // At the end it stays at the end, whatever the size.
        scroll(&mut chat, -1e6);
        for size in [egui::vec2(700.0, 600.0), egui::vec2(300.0, 300.0), egui::vec2(420.0, 800.0)] {
            chat.size = size;
            chat.frame(vec![]);
            let last = chat.text.last().unwrap().0.bottom();
            assert!(at(&chat).0 >= ENTRIES - 10 && last <= size.y && last > size.y - PAD - 10.0, "{size}: the last row ends at {last}");
        }
    }

    #[test]
    fn only_another_conversation_moves_the_view() {
        let agent = Agent::fake(1, "Dev");
        agent.preload((0..1000).map(entry).collect());
        let mut chat = live(&Log::default());
        agent.log(|log| chat.view.follow(log));
        scroll(&mut chat, 3_000.0);
        let words = chat.text.iter().find(|(r, t)| r.top() > 200.0 && t.len() > 30).unwrap().0;
        chat.drag(words.left_center(), words.right_center());
        let (reading, copied) = (in_view(&chat), chat.copy());

        // Restarted with its chat: another log that goes on from this one.
        let mut earlier = agent.log(Log::fork);
        earlier.push(Entry::Tool("Restarted".into()));
        let next = Agent::fake(2, "Dev");
        next.preload(earlier);
        assert_ne!(agent.log(Log::end).id, next.log(Log::end).id);
        next.log(|log| chat.view.follow(log));
        chat.frame(vec![]);
        assert_eq!((in_view(&chat), chat.copy()), (reading, copied));
        assert_eq!(chat.view.log().len(), 1001);

        // As many entries of another conversation: none of the old ones is left, nor the selection in them.
        next.preload(Log::default());
        let other = Agent::fake(3, "Dev");
        other.preload((5000..6001).map(entry).collect());
        other.log(|log| chat.view.follow(log));
        chat.frame(vec![]);
        assert_eq!(in_view(&chat).last().unwrap().0, 6000);
        chat.frame(vec![Event::Copy]);
        assert_eq!(chat.copied, None);
        chat.frame(vec![Chat::key(egui::Key::A, egui::Modifiers::COMMAND)]);
        assert_eq!(numbers(&chat.copy()), drawn(5000..6001));
    }

    /// The chat as it was before the virtual list: a copy of every entry, all laid out in every frame.
    fn before(ui: &mut egui::Ui, log: &Log, mut draw: impl FnMut(&mut egui::Ui, &Entry, &Sends)) {
        egui::ScrollArea::vertical().id_salt("chat").stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
            crate::keep_label_selection(ui, |ui| {
                let view = View::past(log);
                let entries: Vec<Entry> = log.iter().cloned().collect();
                let sends = Sends::of(&entries);
                for (entry, named) in entries.iter().zip(view.named).filter(|(e, _)| !matches!(e, Entry::Tool(_))) {
                    if named {
                        theme::caption(ui, DEV.name);
                        ui.add_space(12.0);
                    }
                    draw(ui, entry, &sends);
                    ui.add_space(GAP);
                }
            });
        });
    }

    const ENTRIES: usize = 10_000;

    /// What a frame of 60 simulated seconds costs, at 60 frames a second, while the user scrolls up and down and five
    /// entries a second come in. Only every `step`th frame is drawn.
    fn frame_times(step: usize, mut chat: impl FnMut(&mut egui::Ui, &Log)) -> Vec<Duration> {
        let mut log: Log = (0..ENTRIES).map(entry).collect();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::theme::font_definitions());
        let mut times = Vec::new();
        for frame in (0..60 * 60).step_by(step) {
            let seconds = frame as f64 / 60.0;
            log.extend((log.len()..ENTRIES + (seconds * 5.0) as usize).map(entry));
            // Up for 20 s, down for 10, and again, at 2400 points a second.
            let delta = egui::vec2(0.0, if seconds % 30.0 < 20.0 { 40.0 } else { -40.0 });
            let wheel = egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta, phase: egui::TouchPhase::Move, modifiers: Default::default() };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(470.0, 900.0))),
                time: Some(seconds),
                events: vec![egui::Event::PointerMoved(egui::pos2(200.0, 450.0)), wheel],
                ..Default::default()
            };
            let start = Instant::now();
            let output = ctx.run_ui(input, |ui| chat(ui, &log));
            ctx.tessellate(output.shapes.clone(), 1.0);
            times.push(start.elapsed());
            assert!(output.shapes.iter().filter(|s| matches!(s.shape, egui::Shape::Text(_))).count() > 5, "an empty view");
            output.drop_without_applying_deltas();
        }
        times
    }

    #[test]
    #[ignore = "a benchmark: cargo test --release -- --ignored --nocapture chat_scroll"]
    fn chat_scroll() {
        println!("{} {}, {} threads", std::env::consts::OS, std::env::consts::ARCH, std::thread::available_parallelism().map_or(0, |n| n.get()));
        let report = |name: &str, run: usize, mut times: Vec<Duration>| {
            times.sort_unstable();
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let (p50, p95, max) = (times[times.len() / 2], times[times.len() * 95 / 100], times[times.len() - 1]);
            println!("{name}, run {run}: {} frames, p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms", times.len(), ms(p50), ms(p95), ms(max));
            p95
        };
        let mut agent = Agent::fake(1, "Dev");
        let mut handoffs = crate::handoff::Handoffs::default();
        let mut draw = |ui: &mut egui::Ui, entry: &Entry, sends: &Sends| {
            crate::chat_entry(ui, entry, "ab12", sends);
            if let Entry::Send(attempt) = entry {
                handoffs.retry_button(ui, &mut agent, "Dev", attempt, sends);
            }
        };
        for run in 1..=3 {
            let mut view = View::live();
            let times = frame_times(1, |ui, log| {
                view.follow(log);
                view.show(ui, &DEV, &mut draw, |_| {});
            });
            assert!(!view.at_end, "it never scrolled");
            assert!(report("virtual list", run, times) <= Duration::from_millis(33));
        }
        // One frame every two seconds, as each takes long and they are all alike.
        for run in 1..=3 {
            let times = frame_times(120, |ui, log| before(ui, log, &mut draw));
            report("before", run, times);
        }
    }
}
