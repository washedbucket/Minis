//! How the app reaches MiniS: which mode it is in, how the `minis` program is started, and where its own files live.

use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(rename = "timedOut")]
    pub timed_out: bool,
}

pub fn quiet(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

pub fn which(name: &str) -> Option<PathBuf> {
    let suffixes: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|dir| suffixes.iter().map(move |s| dir.join(format!("{name}{s}"))))
        .find(|p| p.is_file())
}

/// The state the interface draws:
///
/// - `native`: Linux with a `minis` program next to the app or on the `PATH`. Containers run.
/// - `missing`: Linux without that program. The app opens and shows how to build it.
/// - `wsl`: Windows with `wsl.exe` on the `PATH`; the program runs as `wsl.exe -e minis`.
/// - `unsupported`: every other system, and Windows without WSL. The page shows "MiniS needs Linux"; images in the
///   local store and manifest previews still work because they use the `minis` library in this process.
pub fn mode() -> &'static str {
    if cfg!(target_os = "linux") {
        if minis_program().is_some() { "native" } else { "missing" }
    } else if cfg!(windows) && which("wsl").is_some() {
        if wsl_has_minis() { "wsl" } else { "missing" }
    } else {
        "unsupported"
    }
}

fn wsl_has_minis() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let Some(wsl) = which("wsl") else { return false };
        quiet(
            Command::new(wsl)
                .args(["-e", "sh", "-c", "command -v minis"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .status()
        .is_ok_and(|s| s.success())
    })
}

fn minis_program() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("minis"))).filter(|p| p.is_file());
    beside.or_else(|| which("minis"))
}

fn launcher() -> Result<(PathBuf, Vec<String>), String> {
    match mode() {
        "native" => Ok((minis_program().ok_or("minis is not installed")?, Vec::new())),
        "wsl" => Ok((which("wsl").ok_or("wsl is not installed")?, vec!["-e".into(), "minis".into()])),
        "missing" => {
            Err("minis is not installed next to this app or on the PATH; build it with `cargo install --path minis`"
                .into())
        }
        _ => Err("MiniS needs Linux; on Windows install WSL (`wsl --install`) and minis inside it".into()),
    }
}

pub fn ready() -> Result<(), String> {
    launcher().map(|_| ())
}

/// A path as MiniS sees it. On Windows `C:\a\b` becomes `/mnt/c/a/b` (the form WSL uses) and the `\\?\` prefix that
/// `canonicalize` adds is removed. On Linux the path is only normalized to forward slashes.
pub fn host_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = text.strip_prefix("\\\\?\\").unwrap_or(&*text).replace('\\', "/");
    if cfg!(windows) && text.len() > 2 && text.as_bytes()[1] == b':' {
        format!("/mnt/{}{}", text[..1].to_ascii_lowercase(), &text[2..])
    } else {
        text
    }
}

/// Where the app keeps downloaded layers (`layers/`), stack files and logs (`stacks/`) and one-off run files
/// (`runs/`): `MINIS_APP_DATA`, else `%LOCALAPPDATA%\minis-app` on Windows, else `$XDG_DATA_HOME/minis-app` or
/// `~/.local/share/minis-app`. This is not the MiniS image store, which `minis::image::store` decides.
pub fn data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    };
    std::env::var_os("MINIS_APP_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| base.unwrap_or_else(std::env::temp_dir).join("minis-app"))
}

/// Starts `minis <args>` without waiting, for stacks that must keep running. No console window opens on Windows
/// (`quiet` sets `CREATE_NO_WINDOW`).
///
/// On Windows the app asks WSL once whether `minis` is on its path; when it is not, the runtime counts as not installed and the run buttons stay off.
pub fn spawn(args: &[String], stdout: Stdio, stderr: Stdio) -> Result<std::process::Child, String> {
    let (program, before) = launcher()?;
    quiet(Command::new(program).args(&before).args(args).stdin(Stdio::null()).stdout(stdout).stderr(stderr))
        .spawn()
        .map_err(|e| format!("minis could not start: {e}"))
}

fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Runs `minis <args>` and waits at most `limit`. Standard output and error are read on their own threads so a
/// chatty container cannot fill a pipe and stall. Past the limit the child is killed and `timed_out` is true; the
/// reader threads are then left to finish on their own, because a container that outlives its supervisor can keep
/// the pipes open.
pub fn exec(args: &[String], limit: Duration) -> Result<Output, String> {
    let mut child = spawn(args, Stdio::piped(), Stdio::piped())?;
    let out = drain(child.stdout.take().ok_or("no output pipe")?);
    let err = drain(child.stderr.take().ok_or("no error pipe")?);
    let deadline = Instant::now() + limit;
    let (code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(40)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break (None, true);
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if timed_out {
        return Ok(Output { code, stdout: String::new(), stderr: String::new(), timed_out });
    }
    Ok(Output { code, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default(), timed_out })
}
