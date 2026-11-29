//! Opening a phone's screen with scrcpy (https://github.com/Genymobile/scrcpy), for remote phones mostly.
//!
//! scrcpy ships its own adb. If that one's version differs from the adb adbqr uses, each kills the other's server
//! and every connection drops, the remote tunnel included. So scrcpy is pointed at adbqr's adb with `ADB=`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn exe_name() -> String {
    format!("scrcpy{}", env::consts::EXE_SUFFIX)
}

/// Where scrcpy usually is: PATH, then the folders installers and unzipping put it in.
fn candidates() -> Vec<PathBuf> {
    let exe = exe_name();
    let mut out: Vec<PathBuf> = env::var_os("PATH").map(|p| env::split_paths(&p).map(|d| d.join(&exe)).collect()).unwrap_or_default();
    let var = |name: &str| env::var_os(name).map(PathBuf::from);
    let mut roots: Vec<PathBuf> = Vec::new();
    // Unzipped release folders like `C:\Program Files\scrcpy-win64-v3.3.4`.
    roots.extend(var("ProgramFiles"));
    roots.extend(var("ProgramFiles(x86)"));
    roots.extend(var("LOCALAPPDATA").map(|d| d.join("Programs")));
    roots.extend(var("USERPROFILE").map(|d| d.join("Downloads")));
    roots.extend(var("LOCALAPPDATA").map(|d| d.join("Microsoft").join("WinGet").join("Packages")));
    for root in roots {
        out.extend(scrcpy_folders(&root).into_iter().map(|d| d.join(&exe)));
    }
    out.extend(var("USERPROFILE").map(|d| d.join("scoop").join("shims").join(&exe)));
    out.extend(var("ChocolateyInstall").map(|d| d.join("bin").join(&exe)));
    out.push(PathBuf::from("/opt/homebrew/bin/scrcpy"));
    out.push(PathBuf::from("/usr/local/bin/scrcpy"));
    out
}

/// Folders under `root` named like scrcpy's (`scrcpy-win64-v3.3.4`, `Genymobile.scrcpy_...`), and the
/// `scrcpy-win64-*` folder winget unpacks inside its package folder. Newest name first.
fn scrcpy_folders(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().contains("scrcpy")))
        .collect();
    dirs.sort();
    dirs.reverse();
    let mut out = Vec::new();
    for dir in dirs {
        out.extend(scrcpy_folders(&dir));
        out.push(dir);
    }
    out
}

pub fn find() -> Result<PathBuf, String> {
    candidates().into_iter().find(|p| p.is_file()).ok_or_else(|| {
        "scrcpy wasn't found. Install it from https://github.com/Genymobile/scrcpy (or `winget install Genymobile.scrcpy`) \
         and try again."
            .to_string()
    })
}

/// Opens the screen of the phone adb knows as `serial` in a scrcpy window. Waits a moment so an immediate failure
/// (phone offline, wrong serial) comes back as an error instead of a window that never appears.
pub fn open(adb: &Path, serial: &str, title: &str, remote: bool) -> Result<String, String> {
    let scrcpy = find()?;
    let mut command = Command::new(&scrcpy);
    crate::adb::hide_console(&mut command);
    command.env("ADB", adb).args(["-s", serial, "--window-title", title]);
    if remote {
        // Through a relay, a lighter stream keeps up better.
        command.args(["--video-bit-rate=2M", "--max-size=1280", "--max-fps=30"]);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start {}: {e}", scrcpy.display()))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(status)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                use std::io::Read;
                let _ = pipe.read_to_string(&mut err);
            }
            let reason = err.lines().filter(|l| l.contains("ERROR")).collect::<Vec<_>>().join("\n");
            let reason = if reason.is_empty() { err.trim().to_string() } else { reason };
            return Err(format!("scrcpy stopped ({status}): {reason}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Keep draining stderr so a chatty scrcpy can't block on a full pipe.
    if let Some(mut pipe) = child.stderr.take() {
        std::thread::spawn(move || std::io::copy(&mut pipe, &mut std::io::sink()));
    }
    std::thread::spawn(move || child.wait());
    Ok(format!("Opened {title} with {}", scrcpy.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_release_folders_newest_first() {
        let root = env::temp_dir().join(format!("adbqr-scrcpy-test-{}", std::process::id()));
        for d in ["scrcpy-win64-v2.0", "scrcpy-win64-v3.3.4", "something-else", "Genymobile.scrcpy_x/scrcpy-win64-v3.1"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let found: Vec<String> = scrcpy_folders(&root)
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(found, ["scrcpy-win64-v3.3.4", "scrcpy-win64-v2.0", "Genymobile.scrcpy_x/scrcpy-win64-v3.1", "Genymobile.scrcpy_x"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
