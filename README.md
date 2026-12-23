<p align="center">
  <img src="res/logo-256.png" alt="Crewdinator logo" width="256">
</p>

# Crewdinator

> **Note:** Crewdinator is an unofficial project, not affiliated with or endorsed by Anthropic. "Claude" is a trademark of Anthropic, PBC.

A desktop app for Linux and Windows that runs teams of [Claude Code](https://code.claude.com/docs) agents. You
describe a team (its rules, and each agent's name, role, model and instructions) and press **Start team**. You then
talk to the lead, which hands the work to its teammates while you watch them work.

- **A lead and its team.** Every agent is its own Claude Code session. They message each other and share one task list.
- **A live view.** The agent list shows who is working and on what, with a live preview of each agent's desktop.
- **Roles.** Reusable prompts with a default model, effort and set of MCP servers.
- **Actions and routines.** Prompts you send to the lead with one click, or that are sent on a schedule.
- **Secrets.** Passwords and tokens kept in the OS keychain, which agents fetch when they need one.
- **Remote link.** Teams on several machines share one work queue.
- **Usage.** Tokens and cost per task, agent and role over every session of a run, and your Claude plan limits.

Written in Rust with [Bevy](https://bevyengine.org) and [bevy_egui](https://github.com/vladbat00/bevy_egui).

## Install

Get the latest [release](https://github.com/Simon-Duglet/Crewdinator/releases): `crewdinator` for Linux (x86_64, needs
glibc 2.39 or newer, as in Ubuntu 24.04) or `crewdinator.exe` for Windows (x86_64). On Linux, run `chmod +x crewdinator`
before starting it.

The first start opens the **setup wizard**. It shows which steps are already done and runs only the ones you tick:

- **Claude Code**: runs the official installer (`curl -fsSL https://claude.ai/install.sh | bash`, or
  `irm https://claude.ai/install.ps1 | iex` on Windows) if `claude` is not on PATH.
- **Install the app**: copies the binary to `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\crewdinator`, which
  is also added to your PATH), so the download can be deleted.
- **Application menu entry**: a desktop entry and icon (Windows: a Start Menu shortcut, and optionally one on the
  desktop).
- **Agent teams and the Crewdinator mod**: the [change to Claude's settings](#what-setup-changes-in-claude-code)
  described below.
- **Other programs**: git, curl, notify-send, xdg-open and zenity on Linux, installed through your package manager
  with `pkexec`; git and curl on Windows, through `winget`.

**Skip** closes it without installing anything. The wizard does not open by itself again; use **Setup…** in the top
bar, or run `crewdinator setup`.

### Updates

The app asks GitHub for the latest release at the start and every 6 hours, with `curl`, and sends nothing about you or your
teams. A new version is downloaded in the background, next to the program, and checked: it must have the checksum GitHub
publishes for it and run on your system. It is installed at the next start, or right away with **Restart to update** in the
top bar while no team runs. **What's new** next to it opens the release's page.

Untick **Keep Crewdinator up to date** in **Setup…** to only be told about new versions and update with a click. Where the
app cannot replace itself, for example in a folder you may not write to, the top bar has a link to the download instead.
Version 1.0.0 and older do not have this: get the next one by hand.

On Windows, `claude` must be the native install (`claude.exe`): the app cannot start the npm package's `claude.cmd`.

Bevy needs a GPU through Vulkan. In a display without one (a nested Xephyr desktop, for instance), run it on
Mesa's software driver: `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json crewdinator`.

## First team

1. Click **+** next to **Teams** and, under **Design**, choose the project's folder as its **Directory**.
2. Write the team rules, for example "QA tests every change. Never push to master."
3. Add agents under **Agents**: Developer, QA, Reviewer or Custom.
4. Press **Start team** at the top right, open **Chat** and tell the lead what you want.

Teams are saved as you edit them. **Export…** and **Import team…** move a team between machines as a JSON file.

## The window

- **Left**: your teams, the pages of the selected one (Chat, Usage, Design, Roles, Actions, Routines, Secrets and Remote
  link), and your Claude usage limits at the bottom. **+** adds a team, and the button next to it imports one.
- **Top**: the selected team and its folder, what its run used so far, its **Permissions**, and **Start team**, or while
  it runs **Message all**, **Pause all** and **Stop team**. In a narrow window the first two are only icons.
- **Middle**: the page you picked. **Chat** has the team's agents on its left, the lead first: each with what it is doing,
  the task it is on, and a live preview of its desktop if it has one. Click an agent to chat with it. Right-click one to
  copy or remove it, or to paste or add another; right-click the space below them to change the **Theme** too: Dark,
  Snowfall (with falling snow), Ember or Daylight.
- **Tasks** (right): the team's shared task list, and how much of it is done. Tasks in progress come first, with who is
  on them, then the waiting ones, with what they wait on, then the done ones. A task also shows its cost (turns spent on
  that task only), how many messages between agents mention it since the app was started, and, when QA results are
  recorded (see [Escalation](#escalation)), failed checks. Click the cost or the messages for the owner's chat. If a task
  file cannot be read, the last complete list stays, with the reason above it.
  **Clear** empties the list, and names the tasks it could not delete.

To collapse a side panel, drag its edge to the window's, or double-click that edge; the arrow that stays there opens it
again. Whether they are open, and their widths, are kept across restarts.

## Working with a team

### Chat

**Start team** starts one Claude Code session per agent, plus the lead, in the team's directory (your home folder if
it has none). Give the lead the work, or pick any other agent in the list to talk to it directly.

- **Skills**, or typing `/`, lists the agent's skills and commands. **Attach** adds files; Ctrl+V pastes files or
  screenshots.
- Tool calls in a row are folded into one line; click it to see them. A copy of the chat has only the opened ones.
- **Permissions** sets the permission mode of the whole team: `auto` (the default), `acceptEdits`, `manual`, `dontAsk` or
  `bypassPermissions`. `manual` is the strictest that asks: an agent needs your permission for nearly everything but
  reading in its folder, the task list and messages to teammates. `dontAsk` never asks, and denies what is not allowed already.
- When an agent needs your permission, a card at the top right of the page shows the tool and all of its input, with
  **Allow** and **Deny**, along with a desktop notification. The answer counts for that call only, and the agent waits
  until you give it. For a team on another machine, answer on that machine.
- When an agent asks you a question, a card with its choices and an **Other** field appears at the top right of the page,
  along with a desktop notification. Not in `dontAsk`: Claude Code then denies the question itself.
- To be notified of events, say so in the team rules, for example "Notify me when a PR is created."
- A message from one agent to another shows in the sender's chat as sending, sent, not sent or not confirmed. It
  appears in the other agent's chat once Claude reports it as sent, which does not mean it was read. **Retry** asks the
  sender to send a failed one again once the other agent is ready; the app does so by itself when the message failed
  because that agent was restarting. One that is not confirmed may have arrived, so it is only sent again if you ask.
- Next to an agent's name, the chat shows the tokens and cost of its session; the top of the window shows those of the
  team since **Start team**. Hover for the breakdown.
- **History** lists an agent's past conversations. Click one to read it, and **Reopen** to continue it.
- **Message all** sends one message to the lead and every other agent, as if you wrote it in each chat. A notification
  names those it did not reach.
- **Pause all** interrupts every agent that is working; the others are left alone. Their subagents are stopped, along
  with the commands those started; the chat names each one, also one that could not be stopped. The agent is told, so
  it can start them again. Commands an agent itself runs in the background, such as a dev server or a build, go on.
  The sessions stay, with all they remember, and a question or a permission request that waited for you is taken
  back. A paused agent goes on when you send it a message, or with **Message all**. Until then nothing else sets it going: a message from a
  teammate, or background work that finishes, is kept in its conversation, and it reads that once it goes on. The
  agent list shows it as paused, and the top of the window counts the paused agents. As long as there is one, the app
  also starts no tasks, sends no messages of its own in that team, and skips its routines.
- **Stop team**, or closing the app, ends every session.

No two teams have the same name, and no two agents of a team; stop the team to change one. The app adds a random suffix
to the session names at each launch, so two teams can both have a "Developer".

### Sessions

The **Design** page sets when the agents other than the lead go on to another session. The chat shows the policy, and
the reason of every restart.

- **Fresh** (the default): a new session after each completed task, so the next one does not carry the old context. If
  a task is reopened, the agent goes back to the session that completed it.
- **Persistent**: an agent keeps its session. When a task is reopened, or the lead linked a new task to an earlier one,
  and another session did that earlier work, the chat offers a button to go back to that session.
- **Adaptive** (pilot): the next task decides. A reopened task, or one the lead linked to a task the same agent
  completed, goes on in the session of that work. Anything else gets a new session, and so does a task whose session
  reached the **Context limit** or that failed QA twice in a row.

**New session** in the chat restarts an agent at rest without what it remembers. An agent is only ever restarted at
rest: not during a turn, background work, a question to you, or a message under way. If one does not start, or stops,
its chat stays, with **Start again** on the same session and **New session**.

A task is recognized by its number and subject together, so one that was renamed, or a new one with an old number, does
not bring a session back. Nor does one that the agent did not work on in that session, such as one the lead put on the
list as done. If Claude no longer has the session, the agent goes on with the task in a new one.

### Git worktrees

With **Give each task its own Git worktree** under **Design**, developers do not see each other's unfinished edits
and QA checks exactly what was finished. The team's directory must be in a Git repository with a commit.

A new team has this on when its directory has files committed in Git, and off when not. That follows the directory until
you change the setting yourself; from then on it stays as you set it. While the team runs, only picking another directory
changes it, once you have left the field and Git has answered. No new worktree is made until then, nor while an agent of
the team is paused. Teams that you already had and imported teams keep their setting.

- **Lead**: creates the tasks, stays in the team's directory, and merges the branches there. The app never merges, and
  never changes a branch that exists.
- **Developers**: each task gets a branch, `crewdinator/task-<number>-<subject>`, and a folder of its own, made when the
  task starts, at the commit the team's directory is at. A reopened task goes on in its own branch and folder, and so does
  one that the lead linked to an earlier task.
- **QA and reviewers**: their task gets a checkout of the commit that the task they check was completed at. After a
  rework they get the new commit, and the card marks the earlier verdict as out of date. Work that was done in the
  team's directory is checked there.

A task that waits for other work starts once that is completed and did not fail its last check. The app tells the
developer which commits to merge into the task's branch first: that of the other work, and the team's directory's when
that has moved on since the branch was made. It does not have to wait until the lead has merged them. Only a check of
several tasks together does: that is of the team's directory, and the lead is told what is missing there. A check is
completed whatever its result; after a failure the lead reopens the task that failed, and then the check. A task without
an owner starts nobody, and the lead is told so once nobody is at work.

The app starts the agents on their tasks, each in the task's folder and with the session the policy asks for. So
**Start team** puts them to work on every open task of theirs that waits on no other. The app starts agents on tasks only
while the lead runs. The folders are in
`~/.crewdinator/worktrees/<team id>/`, and a task's card shows its branch, commit, folder and verdicts, and when a check
was completed without one.

**When a task is paused**, its card says why, and the agent takes its next task meanwhile. The lead is told once if
someone has to act, and you are notified of a failed setup.

- The worktree could not be set up: **Try again**, or **Use the team folder instead** for that task.
- The finished work has uncommitted files, so it is not ready to be checked or merged: on the card of that finished
  task, choose **Ask … to commit**, or **Review the last commit anyway**.

**Cleanup** is yours: the **Design** page lists every folder with what is in it. **Remove the folder** keeps a branch that
is not merged, and Git refuses while there are uncommitted changes. Files that Git ignores go with the folder. Nothing is
removed by itself, not even with the team.

**A worktree has only what is in Git.** Files such as `.env`, installed packages, build output and the files of
submodules are not there: say in the team rules how to get them, for example "Run `npm ci` first in a new folder." The
same goes for `.mcp.json`, `CLAUDE.md` and `.claude/settings.json`: commit them if the agents need them. MCP servers you
added for yourself or for the project only on your machine, and `.claude/settings.local.json`, do apply. When you ask an
agent directly for a change that is not part of its task, it puts that on the list as a task of its own, and starts it
once the current one is completed.

You can turn it on or off while the team runs. Work under way stays where it is: a task begun in the team's directory
is finished there, and one with a worktree keeps it until it is done, also when it is reopened. Agents with nothing to
do are restarted on their session, to be told. The new folders do not have what is not committed in the team's directory:
the lead tells you which files those are and leaves it to you to commit them.

### Escalation

With **Escalate to** set under **Design**, a task that failed QA twice in a row goes on with that stronger model.
This happens once per task, and the agent's next task gets its own model back. An agent with a model of its own keeps
it, and its chat says so.

A failure is one that an agent recorded on another agent's completed task, with `{"qa": "fail"}` in the task's
metadata; `{"qa": "pass"}` starts the count over. Agents are told to do so when the policy is Adaptive, or escalation or
worktrees are on. Errors and stopped agents do not count. Changes to these settings reach the prompts at the next start.

### Usage

A run goes from **Start team** to **Stop team**, or until the app exits; one that was stopped before anything happened is not kept. The
**Usage** page shows the run and the earlier ones: the cost by task, agent and role, with every session the agents went
through, restarted ones included.

- An agent's turn counts for a task when it is the only one the agent had in progress, or completed, since its last
  turn. The lead's turns and unclear ones are under **Shared**, so the parts always add up to the total.
- **Cost per completed task** is the whole cost of the run over the tasks completed in it and not reopened since.
- A task that was escalated shows both models and what it cost on the stronger one since.
- The time agents wait on other tasks, and on a teammate's restart, are counted apart.
- **Partial data** means more may have been used than shown, and says why: a conversation from before the app kept
  records was resumed, an agent or the app stopped during a turn, or a resumed conversation used subagents right away,
  when nothing tells whether Claude kept its earlier counts.

Costs are Claude Code's own estimates.

### Models and roles

The **Design** page sets the lead's model and effort. Each agent uses its own model and effort if set, then its role's,
then the lead's.

The **Roles** page holds the team's own roles. An agent follows its role's prompt, including later edits, unless
**Override role prompt** is ticked on it. A role named Developer, QA or Reviewer replaces the built-in one. A role can
also limit which MCP servers its agents load, from their next start.

**Recommended models…** on that page previews a starting model and effort for the lead and each role, chosen by the
role's name, and marks what the installed Claude Code does not offer. **Apply** changes only the settings it lists: an
agent's own picks, the prompts, the summaries and the MCP servers stay.

An agent's **Summary** is the one line its teammates get about it. The lead and the agent itself get the full prompt.
Without a summary, teammates only see the role's name.

### Actions

A prompt with optional fields (text, multiline text or checkbox). Write `{{key}}` in the prompt where a field's value
goes. **▶** asks for the values and sends the result to the lead, which must be running.

### Routines

Prompts sent to the lead on a schedule: every so many minutes or hours, or at a set time on chosen days. They run only
while the app and the lead are running, and no agent of the team is paused. Missed runs are skipped.

### Secrets

Values are stored in the OS keychain (Secret Service on Linux, Credential Manager on Windows) and are never shown
again in the app; `teams.json` holds only their names. Agents are told the names and fetch a value when they need it:

```bash
crewdinator secret get NAME     # prints the value
crewdinator secret list         # prints the names
```

Each agent gets its own team's secrets. They are told never to write a value into the chat, files, commits or logs,
but that is an instruction, not a barrier: only store what you would trust the team with. An exported team does not
include the values.

### Connection drops

If the network or a VPN drops and cuts an agent's turn off, the app waits 20 seconds and tells the agent to continue.
After three failures in a row it stops and leaves the agent to you.

## Remote link

A team can share work with Crewdinator teams on other machines. One team is the **master** and holds the queue; the
others are **workers**.

1. On the master, open **Remote link**, choose **Master**, then **Generate** and **Save token**.
2. On each worker, choose **Worker**, enter the master's `host:port` and save the same token.
3. To let the master start, stop and message a worker team, tick that option on the worker. It is off by default.

The master's lead queues work when its own developers are busy. A started team with nothing left to do, the master's
included, takes the next task, pushes it to a branch and reports back. If a worker disappears, its task returns to the
queue after 10 minutes.

Worker teams appear below the master's agents in the agent list, with their tasks and conversations, read-only. The
master's lead can also list the worker teams, and start, stop and message those that allow it.

**What it exposes:** while a team is set to Master and has a token, the app listens on port 7878 (configurable) on
every network interface, even when the team is stopped. Every request and worker needs the token, which is kept in the
OS keychain. The traffic is plain HTTP and WebSocket, **not encrypted**: the token, tasks and conversations can be
read on the network. Anyone with the token can queue work that your agents will carry out. Use it only on a network
you trust or through a VPN, and don't open the port to the internet.

## What setup changes in Claude Code

The app contains a small Claude Code mod and writes it to `~/.crewdinator/mod` at every start. The wizard's mod step, or
**Set up Claude** in the top bar, adds two variables to `env` in `~/.claude/settings.json`, after saving a backup as
`settings.json.bak-crewdinator` next to it:

- `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1` turns [agent teams](https://code.claude.com/docs/en/agent-teams) on.
- `CLAUDE_CODE_PLUGIN_DIRS` gets `~/.crewdinator/mod` added, which loads the mod in every session.

Start a new Claude session afterwards.

The mod also brings your teams to the Claude sessions you start in a terminal. A session started in a team's directory,
or below it, receives the team's prompt, and the agents it spawns show in the agent list. If several teams match, the
closest directory wins; a team without a directory applies everywhere. Untick **Send at session start** under
**Design** to turn this off for a team.

## How it works

| Piece | Role |
|---|---|
| `~/.crewdinator/teams.json` | The teams, theme, layout, session history and QA results. |
| `~/.crewdinator/usage/<team id>.json` | What each team's sessions used: ids, names and numbers, no message or task text. |
| `~/.crewdinator/worktrees/<team id>/` | The Git worktrees of the team's tasks; `<team id>.json` next to it says what each is for. |
| `~/.crewdinator/remote/` | The remote queue, on a master. |
| `~/.crewdinator/mcp/` | The MCP servers of each running agent that has its own, with their keys and the remote link's token. Only you can read these files, and each is deleted when its agent stops. |
| `~/.claude/tasks/crewdinator-<team>/` | The team's shared task list, in Claude Code's own format. |
| `~/.claude/projects/` | Claude Code's transcripts, which History reads. |
| `mod/hooks/hooks.json` | A SessionStart hook that runs `crewdinator session-start`, which prints the team prompt for the session's folder. |
| `mod/hooks/register.js` | Writes a terminal session's agents to `~/.crewdinator/live/<session>.json` every 2 s, for the agent list. |

Each agent is a `claude -p` process that the app talks to over stream-json. Its system prompt holds the team rules, its
role, and the name, role and summary of each teammate.

The usage limits come from the endpoint behind Claude Code's `/usage`. The app reads it every 90 seconds with `curl`
and your Claude Code login.

## Build from source

You need Rust 1.95 or newer and Claude Code.

### Linux

You also need a C compiler, `pkg-config` and the D-Bus development files, for the keychain. On Debian and Ubuntu:

```bash
sudo apt-get install build-essential pkg-config libdbus-1-dev
./install.sh
```

`./install.sh` installs `crewdinator` in `~/.cargo/bin`, plus the desktop entry and icon. If the C compiler is missing it
installs one through `sudo`, but not the other two packages.

### Windows

Use Rust's MSVC toolchain (rustup's default, which needs the Visual Studio C++ Build Tools) and install Git for
Windows, whose Git Bash runs the mod's hook. Then:

```powershell
cargo install --path . --locked     # installs crewdinator.exe in %USERPROFILE%\.cargo\bin
crewdinator
```

The setup wizard adds the Start Menu shortcut. To check the Windows build from Linux, run
`rustup target add x86_64-pc-windows-gnu`, then `cargo check --target x86_64-pc-windows-gnu`.

### After a change

The menu entry, the `crewdinator` command and the mod's hook all run the installed binary, not `target/`. Install again
and restart the app, or you are still running the old code. Untick **Keep Crewdinator up to date** in **Setup…** while you
work on a version older than the latest release, or the app replaces your build with that.

### Publish a release

Bump `version` in `Cargo.toml` and `Cargo.lock`, push to `master`, then start **Actions → Build → Run workflow**. It
builds both binaries and publishes them as release `v<version>`. It stops right away if that release already exists.

Installed apps then update themselves to it, so keep what they rely on: the version as three numbers, the names of the two
files, and `crewdinator version`, which must print `crewdinator <version>`. A release that is deleted and built again under the same
version does not reach apps that already have it: bump the version instead.

## Coming from Crewloom or Claude Factory

Crewdinator used to be called Crewloom, and Claude Factory before that. Close the old app before you start this one. On its
first start it moves the teams, history and task lists of the old app over and updates Claude's settings; if something is in
the way, it says so and goes on the next time. Secrets are still found where the old app kept them, but in your own prompts
and scripts `crewloom secret get` is now `crewdinator secret get`. Git worktrees stay in `~/.crewloom/worktrees/`, and their
branches keep their names. `./install.sh` and the wizard's menu entry step remove the old menu entry and icon; the old
program itself is yours to delete. Claude sessions that were open meanwhile load the mod again once restarted.

## Recommended

- [nested-desktop-mcp](https://github.com/Simon-Duglet/nested-desktop-mcp) (Linux): an MCP server that gives each
  agent its own nested Xephyr desktop to drive without touching your mouse or keyboard. Crewdinator gives every agent its
  own display and shows a live thumbnail of it under the agent's name. Untick **Desktop previews** in the top bar to
  turn the thumbnails off.

## License

MIT, see [LICENSE](LICENSE).

The bundled Noto Sans fonts (`res/fonts/NotoSans-Regular.ttf` and `NotoSans-Bold.ttf`, Copyright 2015 Google LLC) and
the icons of Font Awesome 4.7 (`res/fonts/FontAwesome.ttf`, Copyright Dave Gandy 2016) are under the SIL Open Font
License 1.1, see [res/fonts/OFL.txt](res/fonts/OFL.txt).

The bundled DejaVu Sans font (`res/fonts/DejaVuSans.ttf`), a fallback for symbols, is under the Bitstream Vera licence
(DejaVu changes are public domain), see [res/fonts/DejaVuSans-LICENSE.txt](res/fonts/DejaVuSans-LICENSE.txt).
