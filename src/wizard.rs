//! The setup wizard: what `install.sh` does, for people who downloaded the prebuilt binary. It opens on the first
//! start (no `~/.crewdinator/setup.json`), from the top bar's "Setup…" button and with `crewdinator setup`.
//! Each step shows whether it is already done and is only run if ticked.

use crate::theme::{self, NodeState};
use crate::{setup, state_color, team, update};
use bevy_egui::egui;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Claude,
    App,
    Desktop,
    Mod,
    Programs,
}

/// Programs the app or Claude Code starts.
struct Program {
    /// Found if any of these is on PATH.
    commands: &'static [&'static str],
    what: &'static str,
    /// apt, dnf, pacman, zypper on Linux; the winget id on Windows.
    packages: [&'static str; 4],
}

#[cfg(unix)]
const PROGRAMS: &[Program] = &[
    Program { commands: &["git"], what: "Claude Code works in git repositories", packages: ["git", "git", "git", "git"] },
    Program { commands: &["curl"], what: "reads your plan's usage limits; installs Claude Code", packages: ["curl", "curl", "curl", "curl"] },
    Program {
        commands: &["notify-send"],
        what: "desktop notifications",
        packages: ["libnotify-bin", "libnotify", "libnotify", "libnotify-tools"],
    },
    Program { commands: &["xdg-open"], what: "opens links in your browser", packages: ["xdg-utils", "xdg-utils", "xdg-utils", "xdg-utils"] },
    Program { commands: &["zenity", "kdialog"], what: "file and folder pickers", packages: ["zenity", "zenity", "zenity", "zenity"] },
];

#[cfg(windows)]
const PROGRAMS: &[Program] = &[
    Program {
        commands: &["git"],
        what: "Claude Code needs Git Bash, which also runs the mod's SessionStart hook",
        packages: ["Git.Git", "", "", ""],
    },
    Program { commands: &["curl"], what: "reads your plan's usage limits", packages: ["cURL.cURL", "", "", ""] },
];

struct Step {
    kind: Kind,
    title: &'static str,
    explain: String,
    /// Already done, with the detail shown next to it.
    done: bool,
    status: String,
    selected: bool,
}

/// What the background run reports back.
#[derive(Default)]
struct Progress {
    log: Vec<String>,
    results: Vec<(Kind, Result<String, String>)>,
    finished: bool,
}

pub struct Wizard {
    steps: Vec<Step>,
    /// Windows: also put a shortcut on the desktop.
    desktop_shortcut: bool,
    progress: Option<Arc<Mutex<Progress>>>,
    /// The statuses were checked again after the run.
    rechecked: bool,
}

/// The marker written once the wizard was finished or skipped.
fn marker() -> PathBuf {
    team::data_dir().join("setup.json")
}

/// True until the wizard has been finished or skipped once.
pub fn first_run() -> bool {
    !marker().exists()
}

fn write_marker() -> std::io::Result<()> {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    std::fs::create_dir_all(team::data_dir())?;
    let json = serde_json::json!({ "completed_at": secs, "version": env!("CARGO_PKG_VERSION") });
    std::fs::write(marker(), serde_json::to_string_pretty(&json)? + "\n")
}

/// `name` on PATH, as `name.exe` on Windows.
fn which(name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(&file)).find(|p| p.is_file())
}

/// Where Claude Code's native installer puts `claude`, and where the app installs itself on Linux.
fn local_bin() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".local").join("bin")
}

/// Adds `~/.local/bin` (Claude Code's native install, and the app's on Linux) and the app's own folder to PATH when
/// missing: a desktop session's PATH often lacks them, and the agents (and their SessionStart hook, which runs
/// `crewdinator`) inherit it. Call before any thread starts.
pub fn extend_path() {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let mut extra = vec![local_bin()];
    if let Some(dir) = update::exe().and_then(|e| e.parent().map(Path::to_path_buf)) {
        extra.push(dir);
    }
    let before = dirs.len();
    for d in extra {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    if dirs.len() != before
        && let Ok(path) = std::env::join_paths(dirs)
    {
        // SAFETY: called first thing in main, before any other thread exists.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// Where "Install the app" copies the binary.
fn install_target() -> PathBuf {
    if cfg!(windows) {
        dirs::data_local_dir().unwrap_or_default().join("Programs").join("crewdinator").join("crewdinator.exe")
    } else {
        local_bin().join("crewdinator")
    }
}

/// `cargo install` (what install.sh does) counts as installed: copying that binary elsewhere would go stale on the
/// next rebuild.
fn cargo_bin() -> Option<PathBuf> {
    let current = update::exe()?;
    let cargo = dirs::home_dir()?.join(".cargo").join("bin");
    (current.parent() == Some(cargo.as_path())).then_some(current)
}

/// Whether `b` is a copy of `a`: release binaries of different builds practically never have the same size.
fn same_size(a: &Path, b: &Path) -> bool {
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    len(a).is_some() && len(a) == len(b)
}

/// Whether this program is where it is installed to, or a copy of it is, and no menu entry starts an earlier one.
pub fn is_installed() -> bool {
    let (current, target) = (update::exe().unwrap_or_default(), install_target());
    (cargo_bin().is_some() || current == target || same_size(&current, &target)) && !legacy_shortcuts().iter().any(|p| p.exists())
}

/// The binary that shortcuts should start: this one if it is installed, else the installed copy if there is one.
fn launcher() -> PathBuf {
    let current = update::exe().unwrap_or_default();
    let target = install_target();
    if cargo_bin().is_some() || current == target || !target.exists() { current } else { target }
}

#[cfg(unix)]
fn desktop_file() -> PathBuf {
    dirs::data_dir().unwrap_or_default().join("applications").join("crewdinator.desktop")
}

#[cfg(unix)]
fn icon_file() -> PathBuf {
    dirs::data_dir().unwrap_or_default().join("icons/hicolor/256x256/apps/crewdinator.png")
}

#[cfg(windows)]
fn start_menu_link() -> PathBuf {
    dirs::data_dir().unwrap_or_default().join(r"Microsoft\Windows\Start Menu\Programs\Crewdinator.lnk")
}

#[cfg(windows)]
fn desktop_link() -> PathBuf {
    dirs::desktop_dir().unwrap_or_default().join("Crewdinator.lnk")
}

/// What the app installed under its earlier names: removed with the new entry or shortcut.
fn legacy_shortcuts() -> Vec<PathBuf> {
    let data = dirs::data_dir().unwrap_or_default();
    let desktop = dirs::desktop_dir().unwrap_or_default();
    let of = |(name, shown): &(&str, &str)| {
        if cfg!(windows) {
            [data.join(format!(r"Microsoft\Windows\Start Menu\Programs\{shown}.lnk")), desktop.join(format!("{shown}.lnk"))]
        } else {
            [data.join(format!("applications/{name}.desktop")), data.join(format!("icons/hicolor/256x256/apps/{name}.png"))]
        }
    };
    setup::LEGACY_NAMES.iter().flat_map(of).collect()
}

/// The desktop entry with an absolute Exec and Icon, as install.sh writes it: ~/.local/bin is often missing from the
/// desktop session's PATH, and GNOME (RHEL) often fails to find a themed `Icon=crewdinator` in ~/.local/share/icons.
#[cfg(unix)]
fn desktop_entry(bin: &Path, icon: &Path) -> String {
    include_str!("../crewdinator.desktop")
        .lines()
        .map(|l| {
            if l.starts_with("Exec=") {
                format!("Exec={}", bin.display())
            } else if l.starts_with("Icon=") {
                format!("Icon={}", icon.display())
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn missing_programs() -> Vec<&'static Program> {
    PROGRAMS.iter().filter(|p| !p.commands.iter().any(|c| which(c).is_some())).collect()
}

impl Wizard {
    pub fn new() -> Self {
        let mut wizard = Wizard { steps: Vec::new(), desktop_shortcut: false, progress: None, rechecked: false };
        wizard.detect();
        wizard
    }

    /// Rebuilds every step from what is on disk now; ticks the ones not done.
    fn detect(&mut self) {
        let claude = which("claude");
        let claude_installer = if cfg!(windows) { "irm https://claude.ai/install.ps1 | iex" } else { "curl -fsSL https://claude.ai/install.sh | bash" };
        let current = update::exe().unwrap_or_default();
        let target = install_target();
        let (app_done, app_status) = if let Some(cargo) = cargo_bin() {
            (true, format!("Installed by cargo at {}", cargo.display()))
        } else if current == target {
            (true, format!("Installed at {}", target.display()))
        } else if same_size(&current, &target) {
            (true, format!("Installed at {}", target.display()))
        } else if target.exists() {
            (false, format!("A different copy is at {}; this one is at {}", target.display(), current.display()))
        } else {
            (false, format!("Running from {}", current.display()))
        };
        #[cfg(unix)]
        let (desktop_done, desktop_status) = match std::fs::read_to_string(desktop_file()) {
            Ok(text) if text.lines().any(|l| l == format!("Exec={}", launcher().display()))
                && text.lines().any(|l| l == format!("Icon={}", icon_file().display()))
                && icon_file().exists() => {
                (true, format!("Installed: {}", desktop_file().display()))
            }
            Ok(_) => (false, "Installed, but starts another copy of the app or has no icon".to_string()),
            Err(_) => (false, "No menu entry".to_string()),
        };
        #[cfg(windows)]
        let (desktop_done, desktop_status) = if start_menu_link().exists() {
            (true, "Start Menu shortcut installed".to_string())
        } else {
            (false, "No Start Menu shortcut".to_string())
        };
        let legacy = legacy_shortcuts().into_iter().find(|p| p.exists());
        let (desktop_done, desktop_status) = match legacy {
            Some(p) => (false, format!("{desktop_status}; the one of an earlier version is still there ({})", p.display())),
            None => (desktop_done, desktop_status),
        };
        let mod_done = setup::is_installed();
        let missing = missing_programs();
        let programs_status = if missing.is_empty() {
            "All found".to_string()
        } else {
            format!("Missing: {}", missing.iter().map(|p| p.commands.join(" or ")).collect::<Vec<_>>().join(", "))
        };
        let programs_explain = PROGRAMS.iter().map(|p| format!("• {}: {}", p.commands.join(" or "), p.what)).collect::<Vec<_>>().join("\n");
        let programs_how = if cfg!(windows) { "Installed with winget." } else { "Installed with your package manager, through pkexec (asks for your password)." };
        self.steps = vec![
            Step {
                kind: Kind::Claude,
                title: "Claude Code",
                explain: format!("The `claude` command runs every agent. Installed with the official installer:\n{claude_installer}"),
                done: claude.is_some(),
                status: claude.map_or("Not found on PATH".to_string(), |p| format!("Found: {}", p.display())),
                selected: false,
            },
            Step {
                kind: Kind::App,
                title: "Install the app",
                explain: format!(
                    "Copies this program to {}, so it keeps working after the download is moved or deleted.{}",
                    target.display(),
                    if cfg!(windows) { " Adds that folder to your PATH." } else { "" }
                ),
                done: app_done,
                status: app_status,
                selected: false,
            },
            Step {
                kind: Kind::Desktop,
                title: if cfg!(windows) { "Start Menu shortcut" } else { "Application menu entry" },
                explain: if cfg!(windows) {
                    "A Crewdinator shortcut in the Start Menu.".to_string()
                } else {
                    "A desktop entry and icon in ~/.local/share, so Crewdinator is in your application menu.".to_string()
                },
                done: desktop_done,
                status: desktop_status,
                selected: false,
            },
            Step {
                kind: Kind::Mod,
                title: "Agent teams and the Crewdinator mod",
                explain: format!(
                    "Adds to ~/.claude/settings.json (after a backup next to it):\n• {}=1 turns agent teams on\n• {} += {} loads the mod in every Claude session; it gives agents their team prompt and shows them in the app.\nWithout it, teams cannot run.",
                    setup::TEAMS_VAR,
                    setup::PLUGIN_DIRS_VAR,
                    setup::mod_dir()
                ),
                done: mod_done,
                status: if mod_done { "Set up".to_string() } else { "Not set up".to_string() },
                selected: false,
            },
            Step {
                kind: Kind::Programs,
                title: "Other programs",
                explain: format!("{programs_explain}\n{programs_how}"),
                done: missing.is_empty(),
                status: programs_status,
                selected: false,
            },
        ];
        for s in &mut self.steps {
            s.selected = !s.done;
        }
    }

    fn running(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| !p.lock().unwrap().finished)
    }

    /// Runs the ticked steps on a background thread; the dialog shows the log.
    fn start(&mut self, ctx: &egui::Context) {
        let mut kinds: Vec<(Kind, &'static str)> = self.steps.iter().filter(|s| s.selected).map(|s| (s.kind, s.title)).collect();
        // The Claude Code installer needs curl, so missing programs go first.
        kinds.sort_by_key(|(k, _)| *k != Kind::Programs);
        let progress = Arc::new(Mutex::new(Progress::default()));
        self.progress = Some(progress.clone());
        let desktop_shortcut = self.desktop_shortcut;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let log = |line: String| {
                progress.lock().unwrap().log.push(line);
                ctx.request_repaint();
            };
            for (kind, title) in kinds {
                log(format!("== {title}"));
                let result = run_step(kind, desktop_shortcut, &log);
                match &result {
                    Ok(msg) => log(format!("✔ {msg}")),
                    // The monospace font has no ✘.
                    Err(e) => log(format!("Failed: {e}")),
                }
                progress.lock().unwrap().results.push((kind, result));
            }
            if let Err(e) = write_marker() {
                log(format!("Could not write {}: {e}", marker().display()));
            }
            progress.lock().unwrap().finished = true;
            ctx.request_repaint();
        });
    }

    /// Draws the wizard. Returns false once it is closed.
    pub fn show(&mut self, ctx: &egui::Context, auto_update: &mut bool) -> bool {
        let mut open = true;
        let running = self.running();
        let finished = self.progress.as_ref().is_some_and(|p| p.lock().unwrap().finished);
        if finished && !self.rechecked {
            self.rechecked = true;
            let selected: Vec<bool> = self.steps.iter().map(|s| s.selected).collect();
            self.detect();
            for (s, was) in self.steps.iter_mut().zip(selected) {
                s.selected = was;
            }
        }
        // Not closed by a click outside: the run would carry on unseen.
        theme::dialog(ctx, "setup_wizard", 620.0, |ui| {
            ui.label(theme::bold(ui, "Set up Crewdinator").size(16.0));
            ui.label("Tick what to set up. Each step shows what is already in place; you can run this again later from the Setup… button.");
            // Less with the log under it: the title and the buttons are to stay in the window.
            let window = ctx.content_rect().height();
            let height = if self.progress.is_some() { (window - 440.0).min(0.5 * window).max(100.0) } else { 0.5 * window };
            egui::ScrollArea::vertical().id_salt("setup_steps").max_height(height).min_scrolled_height(height).show(ui, |ui| {
                for step in &mut self.steps {
                    theme::card(ui).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let title = |ui: &mut egui::Ui| _ = ui.add_enabled_ui(!running && !finished, |ui| theme::checkbox(ui, &mut step.selected, step.title));
                        theme::split(ui, title, |ui| {
                            let (state, mark) = if step.done { (NodeState::Done, "✔ done") } else { (NodeState::Idle, "✘ missing") };
                            ui.colored_label(state_color(ui, state), mark);
                        });
                        ui.label(theme::small(ui, &step.status));
                        ui.label(&step.explain);
                        #[cfg(windows)]
                        if step.kind == Kind::Desktop {
                            ui.add_enabled_ui(!running && !finished, |ui| theme::checkbox(ui, &mut self.desktop_shortcut, "Also put a shortcut on the desktop"));
                        }
                    });
                }
            });
            if let Some(progress) = &self.progress {
                ui.label(theme::bold(ui, if running { "Setting up…" } else { "Done" }));
                let p = progress.lock().unwrap();
                theme::card(ui).fill(ui.visuals().extreme_bg_color).show(ui, |ui| {
                    egui::ScrollArea::vertical().id_salt("setup_log").max_height(180.0).stick_to_bottom(true).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for line in &p.log {
                            ui.monospace(line);
                        }
                    });
                });
                if p.finished && p.results.iter().any(|(k, r)| *k == Kind::App && r.is_ok()) && cargo_bin().is_none() && update::exe() != Some(install_target()) {
                    ui.label(format!("Next time, start Crewdinator from the menu or {}. You can delete this copy.", install_target().display()));
                }
            }
            ui.add_space(8.0);
            let updates = |ui: &mut egui::Ui| {
                let tick = theme::checkbox(ui, auto_update, "Keep Crewdinator up to date")
                    .on_hover_text("Downloads new versions by itself and installs them at the next start. Off: the top bar only tells you about them.");
                if tick.changed() && !*auto_update {
                    update::cancel();
                }
            };
            theme::split(ui, updates, |ui| {
                if finished {
                    if ui.add(theme::primary(ui, "Close")).clicked() {
                        open = false;
                    }
                } else {
                    let any = self.steps.iter().any(|s| s.selected);
                    if ui.add_enabled(!running && any, theme::primary(ui, "Install selected")).clicked() {
                        self.start(ctx);
                    }
                    if ui.add_enabled(!running, egui::Button::new("Skip")).on_hover_text("Close without changing anything. Setup… in the top bar opens this again.").clicked() {
                        if let Err(e) = write_marker() {
                            eprintln!("Could not write {}: {e}", marker().display());
                        }
                        open = false;
                    }
                }
                if running {
                    ui.spinner();
                }
            });
        });
        open
    }
}

/// Runs one step, logging as it goes; Ok is the one-line outcome.
fn run_step(kind: Kind, desktop_shortcut: bool, log: &dyn Fn(String)) -> Result<String, String> {
    let _ = desktop_shortcut;
    match kind {
        Kind::Claude => {
            #[cfg(unix)]
            {
                if which("curl").is_none() {
                    return Err("curl is missing; tick Other programs, or install curl, then run this again".into());
                }
                run_logged(Command::new("bash").args(["-c", "curl -fsSL https://claude.ai/install.sh | bash"]), log)?;
            }
            #[cfg(windows)]
            run_logged(
                crate::os::command("powershell").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", "irm https://claude.ai/install.ps1 | iex"]),
                log,
            )?;
            // The installer writes to ~/.local/bin, which extend_path put on this process's PATH.
            match which("claude") {
                Some(p) => Ok(format!("Claude Code is at {}", p.display())),
                None => Err("The installer finished, but `claude` is still not on PATH".into()),
            }
        }
        Kind::App => {
            let current = update::exe().ok_or("The app does not know where it is.")?;
            let target = install_target();
            if current != target {
                std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
                // Copy then rename: an older copy may be running, and rename replaces it without touching its file.
                let tmp = target.with_extension("new");
                std::fs::copy(&current, &tmp).map_err(|e| format!("Copying to {}: {e}", tmp.display()))?;
                std::fs::rename(&tmp, &target).map_err(|e| format!("Replacing {}: {e}", target.display()))?;
            }
            #[cfg(windows)]
            add_to_user_path(target.parent().unwrap(), log)?;
            #[cfg(unix)]
            if !std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == local_bin())) {
                log(format!("{} is not on your PATH, so `crewdinator` will not run from a terminal; the menu entry works anyway.", local_bin().display()));
            }
            Ok(format!("Installed {}", target.display()))
        }
        Kind::Desktop => {
            for old in legacy_shortcuts().into_iter().filter(|p| p.exists()) {
                std::fs::remove_file(&old).map_err(|e| format!("Removing {}: {e}", old.display()))?;
                log(format!("Removed {}", old.display()));
            }
            let bin = launcher();
            #[cfg(unix)]
            {
                let (desktop, icon) = (desktop_file(), icon_file());
                std::fs::create_dir_all(desktop.parent().unwrap()).map_err(|e| e.to_string())?;
                std::fs::create_dir_all(icon.parent().unwrap()).map_err(|e| e.to_string())?;
                std::fs::write(&desktop, desktop_entry(&bin, &icon)).map_err(|e| e.to_string())?;
                std::fs::write(&icon, include_bytes!("../res/logo-256.png")).map_err(|e| e.to_string())?;
                let data = dirs::data_dir().unwrap_or_default();
                // Best effort, as in install.sh: refresh the icon and menu caches; KDE's running Plasma needs telling.
                let refresh: [&[&str]; 4] = [
                    &["gtk-update-icon-cache", "-q", &data.join("icons/hicolor").display().to_string()],
                    &["update-desktop-database", "-q", &data.join("applications").display().to_string()],
                    &["kbuildsycoca6"],
                    &["dbus-send", "--session", "--type=signal", "/KIconLoader", "org.kde.KIconLoader.iconChanged", "int32:0"],
                ];
                for args in refresh {
                    let _ = Command::new(args[0]).args(&args[1..]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                }
                Ok(format!("Menu entry {} starts {}", desktop.display(), bin.display()))
            }
            #[cfg(windows)]
            {
                // Shortcuts take their icon from an .ico; the exe has none embedded.
                let ico = bin.with_file_name("crewdinator.ico");
                std::fs::write(&ico, include_bytes!("../res/logo.ico")).map_err(|e| e.to_string())?;
                let mut links = vec![start_menu_link()];
                if desktop_shortcut {
                    links.push(desktop_link());
                }
                for link in &links {
                    run_logged(
                        crate::os::command("powershell")
                            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"])
                            .arg("$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:CF_LINK); $s.TargetPath = $env:CF_EXE; $s.IconLocation = $env:CF_ICO; $s.Save()")
                            .env("CF_LINK", link)
                            .env("CF_EXE", &bin)
                            .env("CF_ICO", &ico),
                        log,
                    )?;
                }
                Ok(format!("Shortcut{} to {}", if links.len() > 1 { "s" } else { "" }, bin.display()))
            }
        }
        Kind::Mod => {
            setup::write_mod().map_err(|e| format!("Writing the mod to {}: {e}", setup::mod_dir()))?;
            setup::install().map_err(|e| format!("Updating ~/.claude/settings.json: {e}"))?;
            Ok("Agent teams on and the mod loaded. Start a new Claude session to pick it up.".into())
        }
        Kind::Programs => {
            let missing = missing_programs();
            if missing.is_empty() {
                return Ok("Nothing to install".into());
            }
            install_programs(&missing, log)?;
            let still: Vec<_> = missing_programs().iter().map(|p| p.commands[0]).collect();
            if still.is_empty() { Ok("All installed".into()) } else { Err(format!("Still missing: {}", still.join(", "))) }
        }
    }
}

#[cfg(unix)]
fn install_programs(missing: &[&Program], log: &dyn Fn(String)) -> Result<(), String> {
    // (manager, install command, index into Program::packages)
    let managers: [(&str, &[&str], usize); 4] = [
        ("apt-get", &["apt-get", "install", "-y"], 0),
        ("dnf", &["dnf", "install", "-y"], 1),
        ("pacman", &["pacman", "-S", "--needed", "--noconfirm"], 2),
        ("zypper", &["zypper", "install", "-y"], 3),
    ];
    let Some((_, install, i)) = managers.iter().find(|(m, _, _)| which(m).is_some()) else {
        return Err("No known package manager (apt-get, dnf, pacman, zypper): install them yourself".into());
    };
    let mut args: Vec<&str> = install.to_vec();
    args.extend(missing.iter().map(|p| p.packages[*i]));
    if which("pkexec").is_none() {
        return Err(format!("pkexec is missing, so this cannot ask for your password. In a terminal, run: sudo {}", args.join(" ")));
    }
    log(format!("pkexec {}", args.join(" ")));
    run_logged(Command::new("pkexec").args(&args), log)
}

#[cfg(windows)]
fn install_programs(missing: &[&Program], log: &dyn Fn(String)) -> Result<(), String> {
    if which("winget").is_none() {
        return Err("winget is missing (App Installer from the Microsoft Store): install them yourself".into());
    }
    for p in missing {
        let id = p.packages[0];
        log(format!("winget install --id {id}"));
        run_logged(
            crate::os::command("winget").args(["install", "--id", id, "-e", "--silent", "--accept-source-agreements", "--accept-package-agreements"]),
            log,
        )?;
    }
    // winget updates the user's PATH in the registry, not this process's; programs it put there are found after a restart.
    log("Restart Crewdinator if a program is still reported missing.".into());
    Ok(())
}

/// Runs `cmd`, sending each line of its output to `log`; Err if it fails.
fn run_logged(cmd: &mut Command, log: &dyn Fn(String)) -> Result<(), String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("Could not start {:?}: {e}", cmd.get_program()))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let readers = [
        std::thread::spawn({
            let tx = tx.clone();
            move || BufReader::new(out).lines().map_while(Result::ok).for_each(|l| drop(tx.send(l)))
        }),
        std::thread::spawn(move || BufReader::new(err).lines().map_while(Result::ok).for_each(|l| drop(tx.send(l)))),
    ];
    // Ends once both readers have dropped their senders, at the child's exit.
    for line in rx {
        log(strip_ansi(&line));
    }
    for r in readers {
        let _ = r.join();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("{:?} failed ({status})", cmd.get_program())) }
}

/// Installers colour their output; the log is plain text.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // Parameters and intermediates, up to the final byte (@ to ~).
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Adds `dir` to the user's PATH in the registry, so terminals and Claude sessions find `crewdinator`.
#[cfg(windows)]
fn add_to_user_path(dir: &Path, log: &dyn Fn(String)) -> Result<(), String> {
    let script = "$p = [Environment]::GetEnvironmentVariable('Path', 'User'); \
        if (-not (($p -split ';') -contains $env:CF_DIR)) { \
            [Environment]::SetEnvironmentVariable('Path', (($p.TrimEnd(';') + ';' + $env:CF_DIR).TrimStart(';')), 'User') }";
    run_logged(crate::os::command("powershell").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]).env("CF_DIR", dir), log)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_colours_and_carriage_returns() {
        assert_eq!(strip_ansi("\x1b[1;32m✔\x1b[0m done\r"), "✔ done");
    }

    #[cfg(unix)]
    #[test]
    fn desktop_entry_has_absolute_exec() {
        let entry = desktop_entry(Path::new("/opt/cf/crewdinator"), Path::new("/home/u/icons/crewdinator.png"));
        assert!(entry.lines().any(|l| l == "Exec=/opt/cf/crewdinator"));
        assert!(entry.lines().any(|l| l == "Icon=/home/u/icons/crewdinator.png"));
        assert!(entry.contains("StartupWMClass=crewdinator"));
    }
}
