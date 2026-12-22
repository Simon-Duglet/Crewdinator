<p align="center">
  <img src="res/logo-256.png" alt="Crewloom logo" width="256">
</p>

# Crewloom

> **Note:** Crewloom is an unofficial project, not affiliated with or endorsed by Anthropic. "Claude" is a trademark of Anthropic, PBC.

A desktop app (Rust, [Bevy](https://bevyengine.org) + [bevy_egui](https://github.com/vladbat00/bevy_egui)) for defining Claude Code [agent teams](https://code.claude.com/docs/en/agent-teams):
a team's rules and its roster of agents (name, role, model, instructions). The team is sent to Claude as a
prompt at the start of every session, and the app shows which teammates are running.

## Download

Get the latest [release](https://github.com/Simon-Duglet/claude-factory/releases): `crewloom` for Linux (x86_64,
built on Ubuntu 24.04, so it needs glibc 2.39 or newer) and `crewloom.exe` for Windows (x86_64). On Linux,
`chmod +x crewloom` before running it.

To publish a release, bump `version` in `Cargo.toml` and push it to `master`, then start **Actions → Build → Run
workflow**. The workflow only runs by hand: it builds both binaries and publishes them as release `v<version>`, tagged
on the commit it built. It stops right away if that release already exists.

The first start opens the **setup wizard**. It lists each step, shows whether it is already done, and runs only the
ones you tick:

- **Claude Code**: runs the official installer (`curl -fsSL https://claude.ai/install.sh | bash`, or
  `irm https://claude.ai/install.ps1 | iex` on Windows) if `claude` is not on PATH.
- **Install the app**: copies the binary to `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\crewloom`, which
  is also added to your PATH), so the download can be deleted.
- **Application menu entry**: the desktop entry and icon, as `./install.sh` writes them (Windows: a Start Menu
  shortcut, and optionally one on the desktop).
- **Agent teams and the crewloom mod**: the `~/.claude/settings.json` change described below.
- **Other programs**: git, curl, notify-send, xdg-open and zenity on Linux, installed through your package manager
  with `pkexec`; git and curl on Windows, through `winget`.

**Skip** closes it without changing anything. Either way it writes `~/.crewloom/setup.json` and does not open
by itself again; the **Setup…** button in the top bar and `crewloom setup` open it later.

## Build from source

```bash
./install.sh               # installs `crewloom` in ~/.cargo/bin, plus the desktop entry and icon
```

Then open the app. That's it. `./install.sh` warns if `claude` is not on your PATH.

Building needs Rust (`cargo`) and a C compiler. If `cc` is missing, `./install.sh` installs it through `sudo`
(`build-essential` on Debian/Ubuntu, `gcc` on Fedora and openSUSE, `base-devel` on Arch). No `-dev` packages are
needed: the Wayland, X11 and xkbcommon libraries are loaded at runtime, and a desktop session already has them.

The desktop entry and the `crewloom` command run the installed binary, not `target/`: after any change,
run `./install.sh` again and restart the app, or the fix is not what you are running.

### Windows

Install Rust with the MSVC toolchain (rustup's default, which needs the Visual Studio C++ Build Tools), Claude Code
with its native installer (`claude.exe` on PATH; the npm package's `claude.cmd` cannot be started by the app), and
Git for Windows, which Claude Code needs anyway and whose Git Bash runs the mod's SessionStart hook. Then:

```powershell
cargo install --path .     # installs crewloom.exe in %USERPROFILE%\.cargo\bin
crewloom
```

The setup wizard (**Setup…**) adds a Start Menu shortcut. Everything else works as on Linux except the desktop
previews: nested desktops are X11 (Xephyr), so Windows has none and the **Desktop previews** checkbox is hidden.
Agents run in a Job Object, so they die with the app even if it crashes. File and folder pickers are the native
Windows dialogs and notifications are Windows toasts. To check the Windows build from Linux, run
`rustup target add x86_64-pc-windows-gnu` and then `cargo check --target x86_64-pc-windows-gnu`.

The mod is built into the binary. Every time the app starts, it writes the mod to `~/.crewloom/mod`.
When you tick it in the setup wizard (or click **Set up Claude** in the top bar), the app adds two variables to `env` in
`~/.claude/settings.json`, after writing a backup next to that file:

- `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1` turns agent teams on.
- `CLAUDE_CODE_PLUGIN_DIRS` gets `~/.crewloom/mod` added, which loads the `crewloom` mod in every session.
  If an older build added `<this repo>/mod`, that entry is removed.

Crewloom used to be called Claude Factory. The first time Crewloom starts, if `~/.claude-factory` exists and
`~/.crewloom` does not, it moves that folder (teams, history, running agents) to `~/.crewloom`. It also renames the
teams' task lists in `~/.claude/tasks`, moves their secrets to the `crewloom` keychain service, and replaces the
old mod folder in `CLAUDE_CODE_PLUGIN_DIRS`. `./install.sh` and the setup wizard's menu entry step remove the old
`claude-factory` desktop entry and icon (on Windows, the old shortcuts).

If setup fails, the status line shows the error and a **Set up Claude** button.
Start a new Claude session after that.

## The window

- **Left:** the teams.
- **Middle:** the team view, an animated Bevy scene (`src/scene.rs`). Nodes ease into place and glow by state:
  blue with a spinning ring while starting, green and breathing while working, amber when idle, red when stopped.
  Links carry flowing packets while either end works, and every message (yours or a teammate's) flies along the
  link as an orb that ripples on arrival. Click a node to chat with that agent; scroll to zoom around the cursor
  and drag to move the view.
- **Right:** the details panel (Design, Roles, Actions, Routines, Secrets, Remote link and Chat tabs), then
  the team's shared task list. Tasks being worked on come first with a pulsing dot and who is on them;
  finished tasks are struck through; blocked ones show what they wait on. A working agent's current task is
  also shown under its node.

Bevy needs a GPU through Vulkan. In a display without one (a nested Xephyr desktop, for instance), run it on
Mesa's software driver: `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json crewloom`.

## Talk to the agents

Open the **Chat** tab (or click an agent in the team view) and press **Start team**. The app starts one
`claude -p` session per agent, plus a lead (`<team>-lead`), in the team's directory, and streams it over stream-json:

- **Lead** is the default chat: give it the task and it hands work to the teammates by message, follows up and
  reports back. You can still talk to any teammate directly from its own tab.
- Each agent gets the team rules, its own role and instructions, and the names of its teammates as its system prompt.
- Agents message each other with `SendMessage` (cross-session messaging). The app copies every such message into
  the recipient's chat as "From <name>", because Claude's stream never shows messages a session receives.
- **Permissions** sets `--permission-mode` for the team. Nobody can answer a permission prompt in these sessions,
  so anything the mode doesn't allow is denied (`--permission-prompts none`). `auto` is the default.
- Every agent of a team shares one Claude Code task list (`CLAUDE_CODE_TASK_LIST_ID=crewloom-<team>`, stored
  in `~/.claude/tasks/`). The lead plans the work there, with an owner per task and QA blocked on the developer, and
  teammates mark their task in progress and completed. **Clear** in the task panel empties the list.
- **Stop team**, or closing the app, ends every session. **🕘 History** (next to the agent tabs) lists that agent's
  past conversations from Claude Code's transcripts (`~/.claude/projects/…/<session>.jsonl`): click one to read it,
  then **Reopen** to restart the agent on it with `--resume`, its earlier messages shown above.

Agent names must be unique among the Claude sessions running on this machine, since teammates address each other
by name.

## How it works

| Piece | Role |
|---|---|
| `~/.crewloom/teams.json` | The teams. The app saves every edit to it right away. |
| `mod/hooks/hooks.json` → `crewloom session-start` | A SessionStart hook. It picks the enabled team whose **Directory** holds the session's folder most closely (a team with no directory applies everywhere) and adds its prompt to Claude's context, on startup and after `/clear`. |
| `mod/hooks/register.js` | A mod that rewrites `~/.crewloom/live/<session>.json` with the session's subagents and teammates (`$.agent.list()`) every 2 s and on each spawn. The app reads these files to colour the team view. |

The prompt goes through a settings hook rather than the mod's `prompt.context` event because the built-in
`sec-default` guard skips that event for user-installed mods.

Rebuild with `cargo install --path .` after changing the prompt template (`src/prompt.rs`), since the hook runs
the installed binary.

## Recommended

- [nested-desktop-mcp](https://github.com/Simon-Duglet/nested-desktop-mcp): an MCP server that gives each agent its
  own nested Xephyr desktop to drive without touching your mouse or keyboard. Crewloom gives every agent its own
  display and shows a live thumbnail of it under the agent's node.

## License

MIT, see [LICENSE](LICENSE).

The bundled Ubuntu Regular font (`res/fonts/Ubuntu-Regular.ttf`) is under the Ubuntu Font Licence 1.0, see
[res/fonts/UFL.txt](res/fonts/UFL.txt).

The bundled DejaVu Sans font (`res/fonts/DejaVuSans.ttf`), a fallback for symbols, is under the Bitstream Vera licence
(DejaVu changes are public domain), see [res/fonts/DejaVuSans-LICENSE.txt](res/fonts/DejaVuSans-LICENSE.txt).
