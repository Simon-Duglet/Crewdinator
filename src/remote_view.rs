//! The worker teams a master shows: their agents under the selected team's in the list, a read-only view of a
//! remote agent's conversation, and the start/stop/message commands a worker may allow.
use crate::chat_log::{View, Who};
use crate::remote::{Command, RemoteSnapshot, Remotes};
use crate::agents::{Group, Row};
use crate::theme::{self, NodeState};
use bevy_egui::egui;
use std::collections::HashMap;

/// Keys of remote agents start with this, which no local agent name can.
const PREFIX: &str = "\u{1}remote\u{1}";
const SEP: char = '\u{1}';

/// The key of `member` in `team` on `machine`.
pub fn key(machine: &str, team: &str, member: &str) -> String {
    format!("{PREFIX}{machine}{SEP}{team}{SEP}{member}")
}

/// The (machine, team, member) of a remote agent's key; None for a local agent.
pub fn parse(key: &str) -> Option<(&str, &str, &str)> {
    let mut parts = key.strip_prefix(PREFIX)?.splitn(3, SEP);
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// The worker teams linked to `team`, in a stable order; none unless it is a master.
pub fn shown(team: &crate::team::Team, remotes: Option<&Remotes>) -> Vec<RemoteSnapshot> {
    let (Some(remotes), crate::remote::Mode::Master) = (remotes, team.remote.mode) else { return Vec::new() };
    let mut list: Vec<RemoteSnapshot> = remotes.snapshots().into_iter().filter(|s| s.master_team == team.name).collect();
    list.sort_by(|a, b| (&a.machine, &a.team).cmp(&(&b.machine, &b.team)));
    list
}

/// The index of `snapshot`'s lead in its members: the worker sends it first, as "Team lead".
fn lead_index(snapshot: &RemoteSnapshot) -> usize {
    snapshot.members.iter().position(|m| m.role.to_lowercase().contains("lead")).unwrap_or(0)
}

/// "5 min ago" for a time in ms since the epoch.
fn ago(now_ms: u64, then_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    match secs {
        _ if then_ms == 0 => "never".into(),
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// How the link to a worker team reads under its name.
fn link_status(s: &RemoteSnapshot, now_ms: u64) -> String {
    if !s.connected {
        format!("disconnected, last seen {}", ago(now_ms, s.last_seen))
    } else if !s.running {
        "connected, team stopped".into()
    } else {
        let busy = s.members.iter().filter(|m| m.busy).count();
        format!("connected, {busy} of {} busy", s.members.len())
    }
}

/// The worker teams' agents, as they are listed under the team's own.
pub fn groups(snapshots: &[RemoteSnapshot]) -> Vec<Group> {
    let now = now_ms();
    let group = |s: &RemoteSnapshot| {
        let lead = lead_index(s);
        let row = |j: usize| {
            let m = &s.members[j];
            let state = match (s.connected && s.running, m.busy) {
                (false, _) => NodeState::Off,
                _ if m.activity == "stopped" => NodeState::Failed,
                _ if m.activity == "starting" => NodeState::Starting,
                (true, true) => NodeState::Working,
                (true, false) => NodeState::Idle,
            };
            let task = s.tasks.iter().find(|t| t.in_progress() && t.owner.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(&m.name)));
            let (title, role) = if j == lead { ("Team lead", "") } else { (m.name.as_str(), m.role.as_str()) };
            Row {
                key: key(&s.machine, &s.team, &m.name),
                title: title.into(),
                role: role.into(),
                state,
                task: task.map(|t| (t.id.clone(), t.subject.clone())),
                activity: if m.busy { m.activity.clone() } else { String::new() },
                thumbnail: None,
            }
        };
        // Lead first, as the list takes the first one for the lead.
        let order = std::iter::once(lead).chain((0..s.members.len()).filter(|&j| j != lead));
        let rows = order.filter(|&j| j < s.members.len()).map(row).collect();
        Group { title: format!("{} on {}", s.team, s.machine), subtitle: link_status(s, now), rows }
    };
    snapshots.iter().map(group).collect()
}

/// The chat side for a remote agent picked in the list: the remote controls, then its conversation, read-only.
/// `selected` is its key, changed when another agent of that team is picked; `draft` is the message to the
/// remote lead being typed. Returns a status line to show, if any.
pub fn panel(ui: &mut egui::Ui, remotes: Option<&Remotes>, views: &mut HashMap<(String, String), View>, selected: &mut String, draft: &mut String) -> Option<String> {
    let (machine, team, member) = parse(selected).map(|(m, t, a)| (m.to_string(), t.to_string(), a.to_string()))?;
    let (machine, team, member) = (machine.as_str(), team.as_str(), member.as_str());
    let snapshot = remotes.and_then(|r| r.snapshots().into_iter().find(|s| s.machine == machine && s.team == team));
    let Some((remotes, s)) = remotes.zip(snapshot) else {
        crate::chat_notice(ui, &format!("{team} on {machine} is no longer linked to this master."));
        return None;
    };
    let mut status = None;
    // Commands go only to a connected worker that allows them; say why they are off otherwise.
    let why_not = if !s.connected {
        Some("The worker is disconnected.")
    } else if !s.remote_control {
        Some("The worker does not allow remote control (Remote link settings on that machine).")
    } else {
        None
    };
    let mut send = |command: Command| {
        status = Some(match remotes.send_command(&s.machine, &s.team, command) {
            Ok(()) => format!("Sent to {} on {}", s.team, s.machine),
            Err(e) => format!("Could not reach {} on {}: {e}", s.team, s.machine),
        });
    };
    let lead = s.members.get(lead_index(&s)).map(|m| m.name.as_str()).unwrap_or_default();
    let title = if member == lead { "Team lead" } else { member };
    let link = format!("{} on {} · remote, read-only · {}", s.team, s.machine, link_status(&s, now_ms()));
    let about = |ui: &mut egui::Ui| {
        ui.label(theme::small(ui, link.as_str())).on_hover_text(&link);
    };
    crate::chat_header(ui, title, about, |ui, _| {
        ui.add_enabled_ui(why_not.is_none(), |ui| {
            if s.running {
                if ui.add(theme::danger(ui, theme::icon::STOP, "Stop team")).clicked() {
                    send(Command::StopTeam);
                }
            } else if ui.add(theme::primary(ui, "Start team")).clicked() {
                send(Command::StartTeam);
            }
        })
        .response
        .on_disabled_hover_text(why_not.unwrap_or_default());
    });
    egui::Panel::top("remote_members").frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 8))).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            for m in &s.members {
                let label = if m.name == lead { "Lead" } else { m.name.as_str() };
                if ui.add(egui::Button::selectable(m.name == member, label).truncate()).clicked() {
                    *selected = key(&s.machine, &s.team, &m.name);
                }
            }
        });
        if let Some(why) = why_not {
            egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 0)).show(ui, |ui| ui.add(egui::Label::new(theme::small(ui, why)).wrap()));
        }
    });
    if member == lead {
        let off = why_not.or((!s.running).then_some("The worker's team is stopped."));
        let (response, _, enter) = crate::chat_input(ui, egui::Id::new("remote_input"), "Team lead", off, draft, |_, _| {}, |_, _, _| {});
        if enter && !draft.trim().is_empty() {
            send(Command::MessageLead { text: draft.trim().to_string() });
            draft.clear();
            response.request_focus();
        }
    }
    let view = views.entry((String::new(), key(machine, team, member))).or_insert_with(View::live);
    remotes.transcript(machine, team, member, |log| view.follow(log));
    let working = s.connected && s.members.iter().any(|m| m.name == member && m.busy);
    if view.log().len() == 0 && !working {
        crate::chat_notice(ui, "Nothing yet.");
        return status;
    }
    let who = Who { name: title, tag: "", lead, live: s.connected && s.running, working };
    view.show(ui, &who, |ui, entry, sends| crate::chat_entry(ui, entry, "", sends), |ui| {
        if working {
            ui.weak(format!("{title} is working…"));
        }
    });
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteMember;

    fn member(name: &str, role: &str, busy: bool) -> RemoteMember {
        RemoteMember { name: name.into(), role: role.into(), busy, activity: "Bash".into() }
    }

    fn snapshot(connected: bool) -> RemoteSnapshot {
        RemoteSnapshot {
            machine: "WIN-PC".into(),
            team: "Win team".into(),
            connected,
            running: true,
            remote_control: false,
            master_team: "Main".into(),
            last_seen: 1_000,
            tasks: Vec::new(),
            stale: None,
            members: vec![member("Dev", "Developer", true), member("Win team-lead", "Team lead", false)],
        }
    }

    #[test]
    fn keys_round_trip_and_never_match_local_names() {
        let k = key("WIN-PC", "Win team", "Dev 1");
        assert_eq!(parse(&k), Some(("WIN-PC", "Win team", "Dev 1")));
        assert_eq!(parse("Dev 1"), None);
    }

    #[test]
    fn each_worker_team_is_its_own_group_lead_first() {
        let groups = groups(&[snapshot(true), snapshot(false)]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title, "Win team on WIN-PC");
        assert!(groups[1].subtitle.starts_with("disconnected, last seen"));
        let rows = &groups[0].rows;
        assert!(rows.len() == 2 && rows[0].title == "Team lead" && rows[0].role.is_empty());
        assert_eq!(parse(&rows[0].key), Some(("WIN-PC", "Win team", "Win team-lead")));
        assert_eq!((rows[1].title.as_str(), rows[1].state), ("Dev", NodeState::Working));
        assert!(groups[1].rows.iter().all(|r| r.state == NodeState::Off));
        // An agent that is stopped is not one that waits for work, and one that starts is not at work yet.
        for (activity, busy, state) in [("stopped", false, NodeState::Failed), ("starting", true, NodeState::Starting), ("idle", false, NodeState::Idle)] {
            let mut s = snapshot(true);
            s.members.iter_mut().for_each(|m| (m.activity, m.busy) = (activity.into(), busy));
            assert!(super::groups(&[s])[0].rows.iter().all(|r| r.state == state), "{activity}");
        }
    }

    #[test]
    fn the_panel_fits_and_says_why_it_is_off() {
        let ctx = crate::tests::context();
        let remotes = Remotes::showing(snapshot(true), "Win team-lead", [crate::runner::Entry::Assistant("Hello".into())].into_iter().collect());
        for width in [300.0, 640.0] {
            let (mut selected, mut draft) = (key("WIN-PC", "Win team", "Win team-lead"), String::new());
            let mut panel = |click: Option<&str>| {
                let mut views = HashMap::new();
                let texts = crate::worktree::tests::draw(&ctx, width, click, |ui| {
                    panel(ui, Some(&remotes), &mut views, &mut selected, &mut draft);
                });
                crate::tests::assert_fit(&texts, width);
                texts.into_iter().map(|(_, t)| t).collect::<Vec<_>>()
            };
            let lead = panel(None);
            for text in ["Stop team", "Hello", "Message Team lead", "Send", "The worker does not allow remote control (Remote link settings on that machine)."] {
                assert!(lead.iter().any(|t| t == text), "no {text:?} in {lead:?}");
            }
            // Only the lead takes messages.
            let dev = panel(Some("Dev"));
            assert!(dev.iter().any(|t| t == "Dev is working…") && !dev.iter().any(|t| t == "Send"), "{dev:?}");
        }
    }

    #[test]
    fn last_seen_reads_in_plain_units() {
        assert_eq!(ago(10_000, 0), "never");
        assert_eq!(ago(30_000, 1_000), "just now");
        assert_eq!(ago(5 * 60_000 + 1_000, 1_000), "5 min ago");
        assert_eq!(ago(3 * 3_600_000, 1), "2 h ago");
    }
}
