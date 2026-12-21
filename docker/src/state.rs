//! What ran: one small JSON file per container under the store's `state` folder, written when it starts and when
//! it ends, so Cascade's sandbox view (and `minis ps`) can show running and finished containers without a daemon.

use crate::spec::{Container, Limits, Network};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct State {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub pid: u32,
    /// "running", "exited", "failed", or "lost" when it was running and its process is gone.
    pub status: String,
    pub exit_code: Option<i32>,
    pub error: String,
    /// Seconds since 1970.
    pub started: u64,
    pub finished: u64,
    pub limits: Limits,
    pub network: Network,
    pub read_only: bool,
    /// How many times a container of this name started before this run.
    pub runs: u32,
}

pub fn dir() -> PathBuf {
    crate::image::store().join("state")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn file(name: &str) -> PathBuf {
    dir().join(format!(
        "{}.json",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect::<String>()
    ))
}

fn write(state: &State) {
    let _ = std::fs::create_dir_all(dir());
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let path = file(&state.name);
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Notes that `spec` started as process `pid`.
pub fn started(spec: &Container, pid: u32) -> State {
    let runs = read(&spec.name).map(|s| s.runs + 1).unwrap_or(0);
    let state = State {
        name: spec.name.clone(),
        image: spec.image.clone(),
        command: spec.command.clone(),
        pid,
        status: "running".into(),
        started: now(),
        limits: spec.limits.clone(),
        network: spec.network,
        read_only: spec.read_only,
        runs,
        ..Default::default()
    };
    write(&state);
    state
}

/// Notes how a started container ended.
pub fn ended(mut state: State, result: &std::io::Result<i32>) {
    state.finished = now();
    match result {
        Ok(code) => {
            state.status = "exited".into();
            state.exit_code = Some(*code);
        }
        Err(e) => {
            state.status = "failed".into();
            state.error = e.to_string();
        }
    }
    write(&state);
}

pub fn read(name: &str) -> Option<State> {
    std::fs::read(file(name)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// Every container that ran, newest first; a "running" one whose process is gone shows as "lost".
pub fn list() -> Vec<State> {
    let mut out: Vec<State> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<State>(&b).ok())
        .collect();
    for s in &mut out {
        if s.status == "running" && !alive(s.pid) {
            s.status = "lost".into();
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.started));
    out
}

/// Forgets finished containers; running ones stay.
pub fn prune() -> usize {
    let mut removed = 0;
    for s in list().into_iter().filter(|s| s.status != "running") {
        if std::fs::remove_file(file(&s.name)).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn alive(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        pid != 0 && std::path::Path::new(&format!("/proc/{pid}")).exists()
    } else {
        pid != 0
    }
}
