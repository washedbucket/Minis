//! `minis`: import images, run a container, bring a stack up.

use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::{
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

const HELP: &str = "minis import <name> <layer.tar>...   an image from layers, bottom first
minis pull <image>                   an image from a registry (Docker Hub, ghcr.io, ...)
minis build [-f Dockerfile] -t <tag> [--build-arg k=v] [--build-context name=dir] <dir>
                                     an image from a Dockerfile
minis images                         the images in the store
minis run <container.json>           one container, to its end (exit code passed on)
minis up <stack.json>                a stack of services, kept running
minis apply <manifest.yaml|json>     Kubernetes Pods, Deployments, Jobs... as a stack, kept running
minis convert <manifest.yaml|json>   the stack a Kubernetes manifest becomes, as JSON
minis ps                             the containers that ran, as JSON
minis status                         images and containers, as JSON
minis prune                          forget finished containers
minis mcp                            these as a Model Context Protocol server on standard input and output";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("minis: {e}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
fn read<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))
}

fn run(args: &[String]) -> Result<i32, String> {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["import", name, layers @ ..] if !layers.is_empty() => {
            let (root, digest) = minis::image::import(name, &layers.iter().map(PathBuf::from).collect::<Vec<_>>())
                .map_err(|e| e.to_string())?;
            println!("{name} {digest}\n{}", root.display());
            Ok(0)
        }
        ["pull", reference] => {
            let pulled = minis::registry::pull(reference)?;
            println!(
                "{} {} {} {}",
                minis::image::store_name(reference),
                pulled.root.display(),
                pulled.layers,
                pulled.bytes
            );
            Ok(0)
        }
        ["build", rest @ ..] => {
            let mut dockerfile = None;
            let mut tag = None;
            let mut contexts = std::collections::BTreeMap::new();
            let mut args = std::collections::BTreeMap::new();
            let mut context = None;
            let mut it = rest.iter();
            while let Some(arg) = it.next() {
                let mut pair = |what: &str| -> Result<(String, String), String> {
                    let v = *it.next().ok_or(format!("{what} needs a value"))?;
                    v.split_once('=')
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                        .ok_or(format!("{what} wants name=value"))
                };
                match *arg {
                    "-f" | "--file" => dockerfile = it.next().map(|s| PathBuf::from(*s)),
                    "-t" | "--tag" => tag = it.next().map(|s| s.to_string()),
                    "--build-arg" => {
                        let (k, v) = pair("--build-arg")?;
                        args.insert(k, v);
                    }
                    "--build-context" => {
                        let (k, v) = pair("--build-context")?;
                        contexts.insert(k, PathBuf::from(v));
                    }
                    other => context = Some(PathBuf::from(other)),
                }
            }
            let context = context.ok_or("build needs a context folder")?;
            let options = minis::build::Options {
                dockerfile: dockerfile.unwrap_or_else(|| context.join("Dockerfile")),
                context,
                tag: tag.ok_or("build needs -t <tag>")?,
                contexts,
                args,
            };
            let root = minis::build::build(&options, &mut |line| eprintln!("{line}"))?;
            println!("{} {}", minis::image::store_name(&options.tag), root.display());
            Ok(0)
        }
        ["images"] => {
            for entry in std::fs::read_dir(minis::image::store().join("images")).into_iter().flatten().flatten() {
                let digest = std::fs::read_to_string(entry.path().join("digest")).unwrap_or_default();
                println!("{} {}", entry.file_name().to_string_lossy(), digest.get(..12).unwrap_or(""));
            }
            Ok(0)
        }
        #[cfg(target_os = "linux")]
        ["run", spec] => minis::linux::run(&read(spec)?).map_err(|e| e.to_string()),
        #[cfg(target_os = "linux")]
        ["up", stack] => {
            let stack: minis::spec::Stack = read(stack)?;
            minis::supervisor::run(&stack, Arc::new(AtomicBool::new(false)), |r| eprintln!("{r:?}"))?;
            Ok(0)
        }
        #[cfg(not(target_os = "linux"))]
        ["run", _] | ["up", _] | ["apply", _] => {
            Err("running containers is not supported on this system: it needs Linux namespaces and cgroups".into())
        }
        ["convert", file] => {
            let applied = minis::kube::read(&std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?)?;
            for s in &applied.skipped {
                eprintln!("skipped {s}");
            }
            println!("{}", serde_json::to_string_pretty(&applied.stack).map_err(|e| e.to_string())?);
            Ok(0)
        }
        #[cfg(target_os = "linux")]
        ["apply", file] => {
            let applied = minis::kube::read(&std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?)?;
            for s in &applied.skipped {
                eprintln!("skipped {s}");
            }
            minis::supervisor::run(&applied.stack, Arc::new(AtomicBool::new(false)), |r| eprintln!("{r:?}"))?;
            Ok(0)
        }
        ["ps"] => {
            println!("{}", serde_json::to_string(&minis::state::list()).map_err(|e| e.to_string())?);
            Ok(0)
        }
        ["status"] => {
            let images: Vec<serde_json::Value> = std::fs::read_dir(minis::image::store().join("images"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| serde_json::json!({ "name": e.file_name().to_string_lossy(), "digest": std::fs::read_to_string(e.path().join("digest")).unwrap_or_default().trim() }))
                .collect();
            println!(
                "{}",
                serde_json::json!({ "store": minis::image::store(), "images": images, "containers": minis::state::list(), "linux": cfg!(target_os = "linux") })
            );
            Ok(0)
        }
        ["prune"] => {
            println!("{} removed", minis::state::prune());
            Ok(0)
        }
        ["mcp"] => mcp().map(|_| 0).map_err(|e| e.to_string()),
        #[cfg(target_os = "linux")]
        ["__init", root, json] => minis::linux::init(Path::new(root), json).map_err(|e| e.to_string()),
        _ => Err(HELP.into()),
    }
}

/// `minis mcp`: images, import and run for an agent. A run happens in a child `minis run`, so the container's
/// output is captured instead of mixing with the protocol on standard output.
fn mcp() -> std::io::Result<()> {
    use extras::mcp::{Tool, capped, serve_stdio, text};
    use serde_json::{Value, json};
    let tools = [
        Tool {
            name: "images",
            description: "The images in the store, with the start of their digest.",
            schema: json!({ "type": "object", "properties": {} }),
        },
        Tool {
            name: "import",
            description: "Make an image from layer tar files (bottom first).",
            schema: json!({ "type": "object", "properties": { "name": { "type": "string" }, "layers": { "type": "array", "items": { "type": "string" } } }, "required": ["name", "layers"] }),
        },
        Tool {
            name: "run",
            description: "Run one container to its end and return its exit code and output. The container is the minis spec: \
name, image, command [..], env {..}, workdir, hostname, mounts [{source, target, readOnly}], limits {memory, cpus, pids}, network (none|host), readOnly.",
            schema: json!({ "type": "object", "properties": { "container": { "type": "object" } }, "required": ["container"] }),
        },
    ];
    serve_stdio("minis", env!("CARGO_PKG_VERSION"), &tools, |tool, arguments: &Value| match tool {
        "images" => {
            let mut out = String::new();
            for entry in std::fs::read_dir(minis::image::store().join("images")).into_iter().flatten().flatten() {
                let digest = std::fs::read_to_string(entry.path().join("digest")).unwrap_or_default();
                out += &format!("{} {}\n", entry.file_name().to_string_lossy(), digest.get(..12).unwrap_or(""));
            }
            Ok(out)
        }
        "import" => {
            let layers: Vec<PathBuf> = arguments
                .get("layers")
                .and_then(Value::as_array)
                .ok_or("layers must be a list")?
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect();
            let (root, digest) = minis::image::import(text(arguments, "name")?, &layers).map_err(|e| e.to_string())?;
            Ok(format!("{digest}\n{}", root.display()))
        }
        _ => {
            let spec: minis::spec::Container =
                serde_json::from_value(arguments.get("container").cloned().unwrap_or(Value::Null))
                    .map_err(|e| e.to_string())?;
            let file = std::env::temp_dir().join(format!(
                "minis-mcp-{}-{}.json",
                std::process::id(),
                spec.name.chars().filter(char::is_ascii_alphanumeric).collect::<String>()
            ));
            std::fs::write(&file, serde_json::to_vec(&spec).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            let output = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
                .arg("run")
                .arg(&file)
                .stdin(std::process::Stdio::null())
                .output();
            let _ = std::fs::remove_file(&file);
            let output = output.map_err(|e| e.to_string())?;
            let reply = format!(
                "exit {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(capped(reply, 64 << 10))
        }
    })
}
