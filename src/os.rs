//! What differs between Linux and Windows outside the agent processes (those are in `runner`): desktop
//! notifications, opening links, file dialogs, local time and console-less child processes.

use std::path::PathBuf;
use std::process::Command;

/// `Command::new` that, on Windows, opens no console window for a console program started from this GUI app.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    cmd
}

/// Best effort desktop notification; the in-app toast is shown either way.
pub fn notify(title: &str, body: &str, urgent: bool) {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("notify-send");
        cmd.arg("--app-name=Crewdinator");
        if urgent {
            cmd.arg("--urgency=critical");
        }
        // No notify-send (or no notification daemon) just leaves the in-app toast.
        cmd.args([title, body]);
        // `status` reaps the child.
        std::thread::spawn(move || drop(cmd.status()));
    }
    #[cfg(windows)]
    {
        let _ = urgent;
        let (title, body) = (title.to_string(), body.to_string());
        // Showing a toast goes through WinRT and can take a moment; keep it off the UI thread.
        std::thread::spawn(move || drop(notify_rust::Notification::new().appname("Crewdinator").summary(&title).body(&body).show()));
    }
}

/// Opens `url` in the default browser, off the UI thread.
pub fn open_url(url: &str) {
    let url = url.to_string();
    #[cfg(unix)]
    std::thread::spawn(move || {
        // `status` reaps the child.
        let _ = Command::new("xdg-open").arg(url).status();
    });
    #[cfg(windows)]
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (verb, file) = (wide("open"), wide(&url));
        // SAFETY: both strings are NUL-terminated and outlive the call; the other pointers may be null.
        unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
    });
}

/// A native dialog to open or save a JSON file, starting in the home folder. Blocks until it closes.
// shortcut: on Linux this needs zenity or kdialog installed; move to a portal/rfd if that bites.
pub fn pick_file(save: bool, default_name: &str) -> Option<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    #[cfg(unix)]
    {
        let start = home.join(default_name).display().to_string();
        let mut zenity = Command::new("zenity");
        zenity.args(["--file-selection", "--file-filter=*.json", "--filename", &start]);
        if save {
            zenity.args(["--save", "--confirm-overwrite"]);
        }
        let mut kdialog = Command::new("kdialog");
        kdialog.args([if save { "--getsavefilename" } else { "--getopenfilename" }, &start, "*.json"]);
        // Exit code 1 is "cancelled", so only a missing program falls through to the next one.
        let out = zenity.output().or_else(|_| kdialog.output()).ok()?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !path.is_empty()).then(|| path.into())
    }
    #[cfg(windows)]
    {
        let dialog = rfd::FileDialog::new().set_directory(&home).add_filter("JSON", &["json"]);
        if save { dialog.set_file_name(default_name).save_file() } else { dialog.pick_file() }
    }
}

/// A native dialog to pick files of any kind, starting in the home folder. Blocks until it closes.
pub fn pick_files() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    #[cfg(unix)]
    {
        let start = format!("{}/", home.display());
        let zenity = Command::new("zenity").args(["--file-selection", "--multiple", "--separator=\n", "--filename", &start]).output();
        let out = zenity.or_else(|_| Command::new("kdialog").args(["--multiple", "--separate-output", "--getopenfilename", &start]).output());
        out.map_or(Vec::new(), |o| String::from_utf8_lossy(&o.stdout).lines().map(PathBuf::from).collect())
    }
    #[cfg(windows)]
    {
        rfd::FileDialog::new().set_directory(&home).pick_files().unwrap_or_default()
    }
}

/// A native folder chooser starting at `start`. Blocks until it closes.
pub fn pick_dir(start: &str) -> Option<String> {
    #[cfg(unix)]
    {
        let zenity = Command::new("zenity").args(["--file-selection", "--directory", "--filename"]).arg(format!("{start}/")).output();
        let out = zenity.or_else(|_| Command::new("kdialog").args(["--getexistingdirectory", start]).output()).ok()?;
        let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !dir.is_empty()).then_some(dir)
    }
    #[cfg(windows)]
    {
        rfd::FileDialog::new().set_directory(start).pick_folder().map(|d| d.display().to_string())
    }
}

/// The separator of path lists like PATH and CLAUDE_CODE_PLUGIN_DIRS.
pub const PATH_LIST_SEP: char = if cfg!(windows) { ';' } else { ':' };

/// Splits a path on either separator, so Windows paths and the forward-slash ones Claude writes both work.
pub fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// `secs` (Unix time) broken down in the local time zone.
pub fn local_time(secs: i64) -> Option<libc::tm> {
    // SAFETY: tm is plain data; the call only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = secs as libc::time_t;
    #[cfg(unix)]
    let ok = !unsafe { libc::localtime_r(&t, &mut tm) }.is_null();
    #[cfg(windows)]
    let ok = unsafe { libc::localtime_s(&mut tm, &t) } == 0;
    ok.then_some(tm)
}

/// The Unix time of a local broken-down time, normalizing out-of-range fields (`tm_isdst = -1` lets it pick DST).
pub fn make_local_time(tm: &mut libc::tm) -> i64 {
    #[cfg(windows)]
    unsafe extern "C" {
        // In every C runtime Windows ships (msvcrt and the UCRT); the libc crate does not declare it.
        fn _mktime64(tm: *mut libc::tm) -> i64;
    }
    // SAFETY: tm is a valid, exclusively borrowed struct.
    #[cfg(unix)]
    return unsafe { libc::mktime(tm) } as i64;
    #[cfg(windows)]
    return unsafe { _mktime64(tm) };
}
