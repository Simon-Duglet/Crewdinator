//! The worker teams a master shows: their graphs under the selected team's in the scene, a read-only view of a
//! remote agent's conversation, and the start/stop/message commands a worker may allow.
use crate::handoff::Sends;
use crate::remote::{Command, RemoteSnapshot, Remotes};
use crate::scene::{GroupHeader, NodeSpec, NodeState};
use bevy_egui::egui;

/// Scene keys of remote agents start with this, which no local agent name can.
const PREFIX: &str = "\u{1}remote\u{1}";
const SEP: char = '\u{1}';

/// The scene key of `member` in `team` on `machine`.
pub fn key(machine: &str, team: &str, member: &str) -> String {
    format!("{PREFIX}{machine}{SEP}{team}{SEP}{member}")
}

/// The (machine, team, member) of a remote agent's scene key; None for a local agent.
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

/// The scene nodes and headers of the worker teams, as groups 1, 2, ….
pub fn scene(snapshots: &[RemoteSnapshot]) -> (Vec<NodeSpec>, Vec<GroupHeader>) {
    let now = now_ms();
    let mut nodes = Vec::new();
    let mut headers = Vec::new();
    for (i, s) in snapshots.iter().enumerate() {
        headers.push(GroupHeader { title: format!("{} on {}", s.team, s.machine), subtitle: link_status(s, now) });
        let lead = lead_index(s);
        // Lead first, as the scene lays the first node of a group out as its lead.
        let order = std::iter::once(lead).chain((0..s.members.len()).filter(|&j| j != lead));
        for j in order.filter(|&j| j < s.members.len()) {
            let m = &s.members[j];
            let state = match (s.connected && s.running, m.busy) {
                (false, _) => NodeState::Off,
                (true, true) => NodeState::Working,
                (true, false) => NodeState::Idle,
            };
            let current = s.tasks.iter().find(|t| t.in_progress() && t.owner.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(&m.name)));
            let status = match current {
                Some(t) => format!("#{} {}", t.id, crate::ellipsize(&t.subject, 22)),
                None if !m.activity.is_empty() && state != NodeState::Off => crate::ellipsize(&m.activity, 26),
                None => String::new(),
            };
            // The lead is titled "Team lead" and labelled with its team, like the local lead.
            let role = if j == lead { s.team.as_str() } else { m.role.as_str() };
            // Bevy's built-in font has no middle dot.
            let subtitle = if status.is_empty() { role.to_string() } else { format!("{role} - {status}") };
            nodes.push(NodeSpec {
                key: key(&s.machine, &s.team, &m.name),
                title: if j == lead { "Team lead".into() } else { m.name.clone() },
                subtitle,
                state,
                is_lead: j == lead,
                thumbnail: None,
                group: i + 1,
            });
        }
    }
    (nodes, headers)
}

/// The details panel for a remote agent picked in the scene: the remote controls, then its conversation, read-only.
/// `selected` is its scene key, changed when another agent of that team is picked; `draft` is the message to the
/// remote lead being typed. Returns a status line to show, if any.
pub fn panel(ui: &mut egui::Ui, remotes: Option<&Remotes>, selected: &mut String, draft: &mut String) -> Option<String> {
    let (machine, team, member) = parse(selected).map(|(m, t, a)| (m.to_string(), t.to_string(), a.to_string()))?;
    let (machine, team, member) = (machine.as_str(), team.as_str(), member.as_str());
    let snapshot = remotes.and_then(|r| r.snapshots().into_iter().find(|s| s.machine == machine && s.team == team));
    let Some((remotes, s)) = remotes.zip(snapshot) else {
        ui.label(format!("{team} on {machine} is no longer linked to this master."));
        return None;
    };
    let mut status = None;
    ui.horizontal(|ui| {
        ui.heading(format!("{} on {}", s.team, s.machine));
        ui.weak("remote, read-only");
    });
    ui.weak(link_status(&s, now_ms()));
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
    ui.horizontal(|ui| {
        ui.add_enabled_ui(why_not.is_none(), |ui| {
            if s.running {
                if ui.button("Stop team").clicked() {
                    send(Command::StopTeam);
                }
            } else if ui.button("Start team").clicked() {
                send(Command::StartTeam);
            }
        })
        .response
        .on_disabled_hover_text(why_not.unwrap_or_default());
    });
    if let Some(why) = why_not {
        ui.add(egui::Label::new(egui::RichText::new(why).weak()).wrap());
    }
    ui.separator();

    let lead = s.members.get(lead_index(&s)).map(|m| m.name.clone()).unwrap_or_default();
    ui.horizontal(|ui| {
        for (j, m) in s.members.iter().enumerate() {
            let label = if j == lead_index(&s) { "Lead" } else { m.name.as_str() };
            if ui.selectable_label(m.name == member, label).clicked() {
                *selected = key(&s.machine, &s.team, &m.name);
            }
        }
    });
    if member == lead {
        egui::Panel::bottom("remote_input_panel").frame(egui::Frame::NONE).show(ui, |ui| {
            ui.separator();
            ui.add_enabled_ui(why_not.is_none() && s.running, |ui| {
                ui.horizontal(|ui| {
                    let edit_id = ui.make_persistent_id("remote_input");
                    let edit = egui::TextEdit::multiline(draft)
                        .id(edit_id)
                        .hint_text(format!("Message the lead of {} on {} (Enter to send)", s.team, s.machine))
                        .desired_rows(2)
                        .desired_width(ui.available_width() - 70.0)
                        .return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Enter));
                    let response = ui.add(edit);
                    let enter = response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                    if (ui.button("Send").clicked() || enter) && !draft.trim().is_empty() {
                        send(Command::MessageLead { text: draft.trim().to_string() });
                        draft.clear();
                        response.request_focus();
                    }
                });
            })
            .response
            .on_disabled_hover_text(why_not.unwrap_or("The worker's team is stopped."));
        });
    }
    egui::ScrollArea::vertical().id_salt(("remote_chat", machine, team, member)).stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
        crate::brighten_chat_text(ui);
        let entries = remotes.transcript(machine, team, member);
        if entries.is_empty() {
            ui.weak("Nothing yet.");
        }
        let mut sends = Sends::of(&entries);
        sends.live = s.connected && s.running;
        for entry in &entries {
            crate::chat_entry(ui, member, entry, "", &sends);
        }
        if s.members.iter().any(|m| m.name == member && m.busy) {
            ui.weak(format!("{member} is working…"));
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
    fn scene_puts_each_worker_team_in_its_own_group_lead_first() {
        let (nodes, headers) = scene(&[snapshot(true), snapshot(false)]);
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].title, "Win team on WIN-PC");
        assert!(headers[1].subtitle.starts_with("disconnected, last seen"));
        assert_eq!(nodes.len(), 4);
        assert!(nodes[0].is_lead && nodes[0].group == 1 && nodes[0].title == "Team lead");
        assert_eq!(parse(&nodes[0].key), Some(("WIN-PC", "Win team", "Win team-lead")));
        assert_eq!((nodes[1].state, nodes[1].group), (NodeState::Working, 1));
        assert!(nodes[2..].iter().all(|n| n.group == 2 && n.state == NodeState::Off));
    }

    #[test]
    fn last_seen_reads_in_plain_units() {
        assert_eq!(ago(10_000, 0), "never");
        assert_eq!(ago(30_000, 1_000), "just now");
        assert_eq!(ago(5 * 60_000 + 1_000, 1_000), "5 min ago");
        assert_eq!(ago(3 * 3_600_000, 1), "2 h ago");
    }
}
