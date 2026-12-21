//! The commands the page calls, and the stacks this app keeps running. It does what the Cascade harness's
//! sandbox module does, in the standalone app: the harness is not a dependency, so the same behaviour is written here
//! on the `minis` library and the `minis` program.
//!
//!
//! Commands:
//!
//! | Command | Arguments | Answer |
//! | --- | --- | --- |
//! | `overview` | none | `{ mode, minis: { store, images, containers, linux }, stacks: [...] }` or `minis.error` |
//! | `convert` | `manifest` | `{ stack, skipped }` without running anything |
//! | `apply` | `manifest` | the id of a new stack kept running by `minis up` |
//! | `stop` | `id` | nothing; the stack's supervisor is killed |
//! | `pull` | `reference` | `{ name, reference, layers, bytes }` |
//! | `run_once` | `image, argv, seconds, network, memoryMb, folder, writable` | `{ code, stdout, stderr, timedOut }` |
//! | `prune` | none | a text saying how many finished containers were forgotten |

use crate::runner::{self, Output, data_dir, exec, host_path};
use lwlaf::host;
use minis::{image, kube, spec, state};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Running {
    name: String,
    stack: spec::Stack,
    skipped: Vec<String>,
    child: std::process::Child,
    log: String,
}

static STACKS: Mutex<Option<HashMap<String, Running>>> = Mutex::new(None);

fn stacks() -> std::sync::MutexGuard<'static, Option<HashMap<String, Running>>> {
    STACKS.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Serialize)]
struct Pulled {
    name: String,
    reference: String,
    layers: usize,
    bytes: u64,
}

fn stamp() -> String {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0).to_string()
}

fn local_status() -> Value {
    let images: Vec<Value> = std::fs::read_dir(image::store().join("images"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| json!({ "name": e.file_name().to_string_lossy(), "digest": std::fs::read_to_string(e.path().join("digest")).unwrap_or_default().trim() }))
        .collect();
    json!({ "store": image::store(), "images": images, "containers": state::list(), "linux": cfg!(target_os = "linux") })
}

/// On Linux and when MiniS cannot run, the store is read in this process (`image::store`, `state::list`), the same
/// JSON `minis status` prints. With WSL the answer comes from `wsl.exe -e minis status`, because the store lives
/// inside the Linux side. A failure becomes `{ "error": ... }`, which the page shows as a notice.
fn status() -> Value {
    if runner::mode() != "wsl" {
        return local_status();
    }
    match exec(&["status".into()], Duration::from_secs(20)) {
        Ok(out) if out.code == Some(0) => serde_json::from_str::<Value>(out.stdout.trim()).unwrap_or(Value::Null),
        Ok(out) => {
            json!({ "error": if out.timed_out { "minis did not answer".to_string() } else { out.stderr.trim().to_string() } })
        }
        Err(e) => json!({ "error": e }),
    }
}

fn overview() -> Value {
    let stacks: Vec<Value> = stacks()
        .get_or_insert_with(HashMap::new)
        .iter_mut()
        .map(|(id, s)| {
            let running = s.child.try_wait().ok().flatten().is_none();
            json!({ "id": id, "name": s.name, "running": running, "services": s.stack.services, "skipped": s.skipped, "log": s.log })
        })
        .collect();
    json!({ "mode": runner::mode(), "minis": status(), "stacks": stacks })
}

/// A manifest is first tried as a MiniS stack in JSON (it must have services and a start order without missing or
/// circular `after`), then as Kubernetes YAML or JSON through `kube::read`. Larger than 1 MiB, or no workload at all,
/// is an error. This works on every system, so the manifest preview does too.
fn read_stack(manifest: &str) -> Result<(spec::Stack, Vec<String>), String> {
    if manifest.len() > 1 << 20 {
        return Err("the manifest is larger than 1 MiB".into());
    }
    if let Ok(stack) = serde_json::from_str::<spec::Stack>(manifest)
        && !stack.services.is_empty()
    {
        stack.order()?;
        return Ok((stack, Vec::new()));
    }
    let applied = kube::read(manifest)?;
    if applied.stack.services.is_empty() {
        return Err("the manifest describes no workload".into());
    }
    Ok((applied.stack, applied.skipped))
}

fn convert(manifest: &str) -> Result<Value, String> {
    let (stack, skipped) = read_stack(manifest)?;
    Ok(json!({ "stack": stack, "skipped": skipped }))
}

/// Writes the stack to `stacks/<id>.json` under the data folder, starts `minis up <file>` with its output going to
/// `stacks/<id>.log`, and keeps the child in `STACKS`. `overview` reports a stack as running while the child has not
/// exited. Closing the app stops all stacks (`stop_all`).
fn apply(manifest: &str) -> Result<String, String> {
    let (stack, skipped) = read_stack(manifest)?;
    let id = format!("stack-{}", stamp());
    let dir = data_dir().join("stacks");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{id}.json"));
    std::fs::write(&file, serde_json::to_vec_pretty(&stack).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let log = dir.join(format!("{id}.log"));
    let out = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let child = runner::spawn(&["up".into(), host_path(&file)], Stdio::from(out), Stdio::from(err))?;
    let name = stack.services.first().map(|s| s.name.clone()).unwrap_or_else(|| id.clone());
    stacks()
        .get_or_insert_with(HashMap::new)
        .insert(id.clone(), Running { name, stack, skipped, child, log: log.display().to_string() });
    Ok(id)
}

fn stop(id: &str) -> Result<(), String> {
    let running = stacks().get_or_insert_with(HashMap::new).remove(id).ok_or("no such stack")?;
    let mut child = running.child;
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

pub fn stop_all() {
    let ids: Vec<String> = stacks().get_or_insert_with(HashMap::new).keys().cloned().collect();
    for id in ids {
        let _ = stop(&id);
    }
}

/// `pull` fails early when MiniS cannot run, then runs `minis pull <image>`, which downloads and verifies the layers
/// and imports them. `run_once` pulls the image when the store
/// lacks it, writes a container spec (limits: the given memory clamped to 16 to 65536 MB, 2 CPUs, 512 processes;
/// network none or host), mounts the optional folder at `/work` (read-only unless `writable`) and runs
/// `minis run <spec>` with a time limit of 1 to 1800 seconds. The spec file is removed afterwards.
fn pull(reference: &str) -> Result<Pulled, String> {
    runner::ready()?;
    let out = exec(&["pull".to_string(), reference.to_string()], Duration::from_secs(1800))?;
    if out.code != Some(0) {
        return Err(format!("minis pull failed: {}", out.stderr.trim()));
    }
    let fields: Vec<&str> = out.stdout.split_whitespace().collect();
    let number = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
    Ok(Pulled {
        name: image::store_name(reference),
        reference: reference.to_string(),
        layers: number(2) as usize,
        bytes: number(3),
    })
}

fn has_image(name: &str) -> bool {
    status()
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|images| images.iter().any(|i| i.get("name").and_then(Value::as_str) == Some(name)))
}

fn run_once(
    image_ref: &str,
    argv: Vec<String>,
    seconds: u64,
    network: bool,
    memory_mb: u64,
    folder: &str,
    writable: bool,
) -> Result<Output, String> {
    let name = image::store_name(image_ref);
    if !has_image(&name) {
        pull(image_ref)?;
    }
    let mut mounts = Vec::new();
    if !folder.trim().is_empty() {
        let dir = std::fs::canonicalize(Path::new(folder.trim())).map_err(|e| format!("{folder}: {e}"))?;
        mounts.push(spec::Mount { source: host_path(&dir), target: "/work".into(), read_only: !writable });
    }
    let container = spec::Container {
        name: format!("run-{}", stamp()),
        image: name,
        command: argv,
        workdir: if mounts.is_empty() { String::new() } else { "/work".into() },
        mounts,
        limits: spec::Limits { memory: memory_mb.clamp(16, 65536) << 20, cpus: 2.0, pids: 512 },
        network: if network { spec::Network::Host } else { spec::Network::None },
        ..Default::default()
    };
    let dir = data_dir().join("runs");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{}.json", container.name));
    std::fs::write(&file, serde_json::to_vec(&container).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let out = exec(&["run".into(), host_path(&file)], Duration::from_secs(seconds.clamp(1, 1800)));
    let _ = std::fs::remove_file(&file);
    out
}

fn prune() -> Result<Value, String> {
    if runner::mode() == "wsl" {
        let out = exec(&["prune".into()], Duration::from_secs(20))?;
        return Ok(json!(out.stdout.trim()));
    }
    Ok(json!(format!("{} removed", state::prune())))
}

pub fn lwlaf_commands(builder: lwlaf::Builder) -> lwlaf::Builder {
    let builder = builder.command("overview", |_args, _app| host::json(overview()));
    let builder =
        builder.command("convert", |args, _app| host::reply(convert(&host::arg::<String>(&args, "manifest")?)));
    let builder = builder.command("apply", |args, _app| host::reply(apply(&host::arg::<String>(&args, "manifest")?)));
    let builder = builder.command("stop", |args, _app| host::reply(stop(&host::arg::<String>(&args, "id")?)));
    let builder = builder.command("pull", |args, _app| host::reply(pull(&host::arg::<String>(&args, "reference")?)));
    let builder = builder.command("prune", |_args, _app| host::reply(prune()));
    builder.command("run_once", |args, _app| {
        host::reply(run_once(
            &host::arg::<String>(&args, "image")?,
            host::arg::<Vec<String>>(&args, "argv")?,
            host::arg::<u64>(&args, "seconds")?,
            host::arg::<bool>(&args, "network")?,
            host::arg::<u64>(&args, "memoryMb")?,
            &host::arg::<String>(&args, "folder")?,
            host::arg::<bool>(&args, "writable")?,
        ))
    })
}
