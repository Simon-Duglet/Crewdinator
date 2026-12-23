//! New versions of the app, from its GitHub releases. A thread looks for one every few hours; it is downloaded next to the
//! program, and takes its place at the next start: while the app runs, its agents start helpers from the same file.
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use std::{fs, io, thread};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const EVERY: Duration = Duration::from_secs(6 * 3600);
/// When GitHub could not be asked, as before the network is up.
const RETRY: Duration = Duration::from_secs(600);

/// What .github/workflows/build.yml publishes for this system.
const ASSET: Option<&str> = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("crewdinator")
} else if cfg!(all(windows, target_arch = "x86_64")) {
    Some("crewdinator.exe")
} else {
    None
};

/// A version newer than this one.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: String,
    /// Of the file for this system, in hex; empty when GitHub has none.
    sha256: String,
    pub step: Step,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Found,
    Downloading,
    /// The next start is the new version.
    Ready,
    /// It could not be downloaded, for this reason; tried again the next time it is looked for.
    Failed(String),
    /// The app cannot install it, for this reason.
    Manual(String),
}

static LATEST: Mutex<Option<Update>> = Mutex::new(None);
static RESTART: AtomicBool = AtomicBool::new(false);
static EXE: OnceLock<PathBuf> = OnceLock::new();

/// This program, for the agents' helpers. As it was at the start: Linux gives another path once the file was replaced.
pub fn exe() -> Option<PathBuf> {
    EXE.get().cloned().or_else(|| std::env::current_exe().ok())
}

pub fn latest() -> Option<Update> {
    LATEST.lock().unwrap().clone()
}

/// The page that says what is new.
pub fn page(version: &str) -> String {
    format!("{REPO}/releases/tag/v{version}")
}

/// Call first when the app starts, not for its subcommands. Does not return when a downloaded version takes over.
pub fn apply() {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = EXE.get_or_init(|| exe);
    for (path, version, sha256) in downloaded(exe) {
        if parse(&version) > parse(VERSION) {
            match check(&path, &version, &sha256).and_then(|()| swap(&path, exe).map_err(|e| e.to_string())) {
                Ok(()) => run(exe, std::env::args_os().skip(1).collect()),
                Err(e) => eprintln!("Could not update to {version}: {e}"),
            }
        }
        let _ = fs::remove_file(path);
    }
}

/// Looks for new versions from now on. Call once.
pub fn start() {
    thread::spawn(|| loop {
        let found = look();
        let wait = if found.is_some() { EVERY } else { RETRY };
        if let Some(found) = found {
            let mut latest = LATEST.lock().unwrap();
            let keep = latest.as_ref().is_some_and(|l| {
                l.step == Step::Downloading || matches!(l.step, Step::Ready | Step::Manual(_)) && found.as_ref().is_some_and(|f| (&f.version, &f.sha256) == (&l.version, &l.sha256))
            });
            if !keep {
                // Also one that was withdrawn is not to be installed.
                if found.is_none() {
                    clear();
                }
                *latest = found;
            }
        }
        // The program before the last update; it was still running when this one started.
        #[cfg(windows)]
        let _ = EXE.get().map(|exe| fs::remove_file(exe.with_extension("old")));
        thread::sleep(wait);
    });
}

/// Downloads the version that was found.
pub fn download() {
    let mut latest = LATEST.lock().unwrap();
    let Some(update) = latest.as_mut().filter(|l| l.step == Step::Found) else { return };
    update.step = Step::Downloading;
    let mut update = update.clone();
    thread::spawn(move || {
        update.step = fetch(&update).err().unwrap_or(Step::Ready);
        let mut latest = LATEST.lock().unwrap();
        if latest.as_ref().is_some_and(|l| l.step == Step::Downloading) {
            *latest = Some(update);
        } else {
            clear();
        }
    });
}

/// Takes back what `download` did or is doing.
pub fn cancel() {
    if let Some(update) = LATEST.lock().unwrap().as_mut().filter(|l| matches!(l.step, Step::Downloading | Step::Ready)) {
        update.step = Step::Found;
        clear();
    }
}

fn clear() {
    let files = EXE.get().map(|exe| downloaded(exe)).unwrap_or_default();
    files.into_iter().for_each(|(path, ..)| _ = fs::remove_file(path));
}

/// Asks for the app to be closed and started again.
pub fn restart() {
    RESTART.store(true, Ordering::Relaxed);
}

pub fn restarting() -> bool {
    RESTART.load(Ordering::Relaxed)
}

/// Call last, once the app has closed.
pub fn finish() {
    if let (true, Some(exe)) = (restarting(), EXE.get()) {
        run(exe, Vec::new());
    }
}

/// `v1.2.3` or `1.2.3`.
fn parse(version: &str) -> Option<[u32; 3]> {
    let numbers: Option<Vec<u32>> = version.trim_start_matches('v').split('.').map(|n| n.parse().ok()).collect();
    numbers?.try_into().ok()
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = crate::os::command("curl").args(["-fsSL", "--proto", "=https", "--connect-timeout", "20"]).args(args).output();
    let out = out.map_err(|e| format!("curl: {e}"))?;
    if out.status.success() { Ok(out.stdout) } else { Err(String::from_utf8_lossy(&out.stderr).trim().into()) }
}

/// The newer version, if there is one; None when GitHub could not be asked.
fn look() -> Option<Option<Update>> {
    let url = REPO.replacen("https://github.com/", "https://api.github.com/repos/", 1) + "/releases/latest";
    Some(newer(&serde_json::from_slice(&curl(&["--max-time", "30", &url]).ok()?).ok()?, VERSION))
}

/// The version in GitHub's description of the latest release, if it is newer than `current` and all there.
fn newer(release: &serde_json::Value, current: &str) -> Option<Update> {
    let version = release["tag_name"].as_str()?.trim_start_matches('v');
    if parse(version)? <= parse(current)? {
        return None;
    }
    let sha256 = match ASSET {
        // One that is not there yet is still being uploaded.
        Some(name) => release["assets"].as_array()?.iter().find(|a| a["name"] == name)?["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")),
        None => None,
    };
    let sha256 = sha256.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).unwrap_or_default().to_lowercase();
    Some(Update { version: version.into(), sha256, step: Step::Found })
}

/// Leaves the checked download next to the program, or tells what became of it.
fn fetch(update: &Update) -> Result<(), Step> {
    let manual = |why: &str| Step::Manual(why.into());
    let exe = EXE.get().ok_or_else(|| manual("The app does not know where it is."))?;
    let asset = ASSET.ok_or_else(|| manual("There is no build for this system."))?;
    if update.sha256.is_empty() {
        return Err(manual("GitHub has no checksum of the download."));
    }
    if exe.with_file_name("deps").is_dir() {
        return Err(manual("This copy runs from Cargo's build folder."));
    }
    let path = download_path(exe, &update.version, &update.sha256);
    // It may be there from an earlier run.
    if check(&path, &update.version, &update.sha256).is_ok() {
        return Ok(());
    }
    clear();
    let url = format!("{REPO}/releases/download/v{}/{asset}", update.version);
    // Slow is fine, stuck is not.
    let got = curl(&["--speed-limit", "1000", "--speed-time", "60", "-o", &path.display().to_string(), &url]);
    let got = got.map_err(Step::Failed).and_then(|_| check(&path, &update.version, &update.sha256).map_err(Step::Manual));
    // On the disk before it takes the program's place: a power cut must not leave an empty one.
    let got = got.and_then(|()| fs::File::options().write(true).open(&path).and_then(|f| f.sync_all()).map_err(|e| Step::Failed(e.to_string())));
    got.inspect_err(|_| _ = fs::remove_file(&path))
}

/// Next to the program, so that it can take its place in one step. The name tells what it must be.
fn download_path(exe: &Path, version: &str, sha256: &str) -> PathBuf {
    exe.with_file_name(format!(".crewdinator-{version}-{sha256}{}", std::env::consts::EXE_SUFFIX))
}

/// The downloads next to the program, with the version and checksum in their names.
fn downloaded(exe: &Path) -> Vec<(PathBuf, String, String)> {
    let files = exe.parent().and_then(|dir| fs::read_dir(dir).ok()).into_iter().flatten().flatten();
    let of = |path: PathBuf| {
        let name = path.file_name()?.to_str()?.strip_prefix(".crewdinator-")?.strip_suffix(std::env::consts::EXE_SUFFIX)?;
        let (version, sha256) = name.split_once('-').map(|(v, s)| (v.to_string(), s.to_string()))?;
        parse(&version).map(|_| (path, version, sha256))
    };
    files.filter_map(|f| of(f.path())).collect()
}

/// Whether the file at `path` is what was published, and runs here: the system may be too old for it.
fn check(path: &Path, version: &str, sha256: &str) -> Result<(), String> {
    let mut hash = Sha256::new();
    fs::File::open(path).and_then(|mut file| io::copy(&mut file, &mut hash)).map_err(|e| format!("{}: {e}", path.display()))?;
    if format!("{:x}", hash.finalize()) != sha256 {
        return Err("The download is not what was published.".into());
    }
    #[cfg(unix)]
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(|e| e.to_string())?;
    let out = crate::os::command(path).arg("version").output().map_err(|e| format!("It does not run here: {e}"))?;
    if String::from_utf8_lossy(&out.stdout).trim() != format!("crewdinator {version}") {
        return Err(format!("It does not run here. {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

fn swap(new: &Path, exe: &Path) -> io::Result<()> {
    // Windows does not replace a program that runs, but renames it.
    #[cfg(windows)]
    {
        let old = exe.with_extension("old");
        fs::rename(exe, &old)?;
        fs::rename(new, exe).inspect_err(|_| _ = fs::rename(&old, exe))
    }
    #[cfg(not(windows))]
    fs::rename(new, exe)
}

/// Goes on as the program at `exe`. Returns only when that fails.
fn run(exe: &Path, args: Vec<OsString>) {
    let mut command = std::process::Command::new(exe);
    command.args(args);
    // The same process: a desktop that waits for the app does not take it for closed.
    #[cfg(unix)]
    let e = std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(not(unix))]
    let e = match command.spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => e,
    };
    eprintln!("Could not start {}: {e}", exe.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_newer_release_that_is_all_there_is_offered() {
        let sha = "ab".repeat(32);
        let release = |tag: &str| json!({ "tag_name": tag, "assets": [
            { "name": "crewdinator", "digest": format!("sha256:{sha}") }, { "name": "crewdinator.exe", "digest": format!("sha256:{sha}") } ] });
        assert_eq!(newer(&release("v1.10.0"), "1.9.3"), Some(Update { version: "1.10.0".into(), sha256: sha.clone(), step: Step::Found }));
        for old in ["v1.9.3", "v1.9.2", "v0.10.9", "nightly", "v2", "v2.0.0-beta", "v2.0.0/../../x"] {
            assert_eq!(newer(&release(old), "1.9.3"), None, "{old}");
        }
        assert_eq!(newer(&json!({ "tag_name": "v2.0.0", "assets": [] }), "1.9.3"), None, "still being uploaded");
        assert_eq!(newer(&json!({ "message": "Not Found" }), "1.9.3"), None);
        let mut odd = release("v2.0.0");
        odd["assets"][0]["digest"] = json!("sha256:../x");
        odd["assets"][1]["digest"] = json!(null);
        assert_eq!(newer(&odd, "1.9.3").unwrap().sha256, "");
    }

    #[cfg(unix)]
    #[test]
    fn a_download_takes_the_programs_place_only_if_it_is_whole_and_runs() {
        let dir = std::env::temp_dir().join(format!("crewdinator-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("crewdinator");
        fs::write(&exe, "old").unwrap();
        let put = |version: &str, text: &str| {
            let sha = format!("{:x}", Sha256::digest(text));
            let path = download_path(&exe, version, &sha);
            fs::write(&path, text).unwrap();
            (path, version.to_string(), sha)
        };
        let good = put("1.2.0", "#!/bin/sh\necho crewdinator 1.2.0\n");
        assert_eq!(downloaded(&exe), [good.clone()]);
        let (path, version, sha) = &good;
        assert_eq!(check(path, version, sha), Ok(()));
        assert!(check(path, "1.3.0", sha).unwrap_err().contains("does not run"));
        let (other, version3, sha3) = put("1.3.0", "#!/bin/sh\necho no glibc >&2\nexit 1\n");
        assert!(check(&other, &version3, &sha3).unwrap_err().ends_with("no glibc"));
        fs::write(&other, "half").unwrap();
        assert!(check(&other, &version3, &sha3).unwrap_err().contains("not what was published"));

        swap(path, &exe).unwrap();
        assert!(fs::read_to_string(&exe).unwrap().contains("1.2.0") && !path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
