//! Kubernetes manifests (YAML or JSON) as a MiniS stack: Pods, Deployments, ReplicaSets, StatefulSets, DaemonSets
//! and Jobs become services, one per container, with their replicas, restart policy, limits, probes, host-path
//! volumes and environment. Kinds that describe no workload (Service, ConfigMap, Ingress...) are listed as skipped.
//! Current limit: MiniS has no network between containers yet, so a pod that declares ports or sets hostNetwork shares
//! the host's network and every other pod gets none; Services, ConfigMap and Secret references are not resolved.

use crate::image::store_name;
use crate::spec::{Container, Health, Limits, Mount, Network, Restart, Service, Stack};
use serde_json::Value;

pub struct Applied {
    pub stack: Stack,
    pub skipped: Vec<String>,
}

/// Reads one or more manifests (`---` separated YAML, a JSON object, or a `List`) into a stack.
pub fn read(source: &str) -> Result<Applied, String> {
    let trimmed = source.trim_start();
    let docs = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        match serde_json::from_str::<Value>(trimmed).map_err(|e| e.to_string())? {
            Value::Array(items) => items,
            one => vec![one],
        }
    } else {
        extras::yaml::documents(source).map_err(|e| e.to_string())?
    };
    let mut stack = Stack::default();
    let mut skipped = Vec::new();
    let mut queue = docs;
    while let Some(doc) = queue.pop() {
        let kind = doc.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        let name = doc.pointer("/metadata/name").and_then(Value::as_str).unwrap_or("app").to_string();
        let (pod, replicas, default_restart) = match kind.as_str() {
            "List" => {
                queue.extend(doc.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
                continue;
            }
            "Pod" => (doc.get("spec").cloned(), 1, Restart::Always),
            "Deployment" | "ReplicaSet" | "StatefulSet" => (
                doc.pointer("/spec/template/spec").cloned(),
                doc.pointer("/spec/replicas").and_then(Value::as_u64).unwrap_or(1) as u32,
                Restart::Always,
            ),
            "DaemonSet" => (doc.pointer("/spec/template/spec").cloned(), 1, Restart::Always),
            "Job" => (
                doc.pointer("/spec/template/spec").cloned(),
                doc.pointer("/spec/parallelism").and_then(Value::as_u64).unwrap_or(1) as u32,
                Restart::OnFailure,
            ),
            other => {
                skipped.push(format!("{} {name}", if other.is_empty() { "untyped document" } else { other }));
                continue;
            }
        };
        let pod = pod.ok_or_else(|| format!("{kind} {name} has no pod spec"))?;
        stack.services.extend(services(&name, &pod, replicas, default_restart, &doc)?);
    }
    stack.services.reverse();
    stack.order()?;
    Ok(Applied { stack, skipped })
}

fn services(
    name: &str,
    pod: &Value,
    replicas: u32,
    default_restart: Restart,
    doc: &Value,
) -> Result<Vec<Service>, String> {
    let restart = match pod.get("restartPolicy").and_then(Value::as_str) {
        Some("Never") => Restart::Never,
        Some("OnFailure") => Restart::OnFailure,
        Some("Always") => Restart::Always,
        _ => default_restart,
    };
    let volumes: Vec<(String, String)> = pod
        .get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some((v.get("name")?.as_str()?.to_string(), v.pointer("/hostPath/path")?.as_str()?.to_string()))
        })
        .collect();
    let ports = |c: &Value| c.get("ports").and_then(Value::as_array).is_some_and(|p| !p.is_empty());
    let containers = pod.get("containers").and_then(Value::as_array).cloned().unwrap_or_default();
    let inits = pod.get("initContainers").and_then(Value::as_array).cloned().unwrap_or_default();
    if containers.is_empty() {
        return Err(format!("{name} has no containers"));
    }
    let host = pod.get("hostNetwork").and_then(Value::as_bool).unwrap_or(false) || containers.iter().any(ports);
    let after: Vec<String> = doc
        .pointer("/metadata/annotations/minis.cascade~1after")
        .and_then(Value::as_str)
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let single = containers.len() == 1 && inits.is_empty();
    let label = |c: &Value| {
        let own = c.get("name").and_then(Value::as_str).unwrap_or("main");
        if single { name.to_string() } else { format!("{name}-{own}") }
    };
    let mut out = Vec::new();
    let mut init_names = Vec::new();
    for c in &inits {
        let service = Service {
            name: label(c),
            container: container(&label(c), c, &volumes, host)?,
            replicas: 1,
            restart: Restart::Never,
            health: None,
            after: after.clone(),
        };
        init_names.push(service.name.clone());
        out.push(service);
    }
    for c in &containers {
        let mut needs = after.clone();
        needs.extend(init_names.iter().cloned());
        out.push(Service {
            name: label(c),
            container: container(&label(c), c, &volumes, host)?,
            replicas: replicas.max(1),
            restart,
            health: health(c),
            after: needs,
        });
    }
    Ok(out)
}

fn container(name: &str, c: &Value, volumes: &[(String, String)], host: bool) -> Result<Container, String> {
    let image = c.get("image").and_then(Value::as_str).ok_or_else(|| format!("container {name} has no image"))?;
    let words = |key: &str| {
        c.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let mut command = words("command");
    command.extend(words("args"));
    let env = c
        .get("env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e.get("name")?.as_str()?.to_string(),
                e.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
            ))
        })
        .collect();
    let mounts = c
        .get("volumeMounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let volume = m.get("name")?.as_str()?;
            let source = volumes.iter().find(|(n, _)| n == volume)?.1.clone();
            Some(Mount {
                source,
                target: m.get("mountPath")?.as_str()?.to_string(),
                read_only: m.get("readOnly").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    let limits = c.pointer("/resources/limits");
    Ok(Container {
        name: name.to_string(),
        image: store_name(image),
        command,
        env,
        workdir: c.get("workingDir").and_then(Value::as_str).unwrap_or("").to_string(),
        hostname: name.to_string(),
        mounts,
        limits: Limits {
            memory: limits.and_then(|l| l.get("memory")).map(quantity).transpose()?.unwrap_or(0.0) as u64,
            cpus: limits.and_then(|l| l.get("cpu")).map(quantity).transpose()?.unwrap_or(0.0),
            pids: 0,
        },
        network: if host { Network::Host } else { Network::None },
        ports: Vec::new(),
        log: String::new(),
        read_only: c.pointer("/securityContext/readOnlyRootFilesystem").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn health(c: &Value) -> Option<Health> {
    let probe = c.get("livenessProbe").or_else(|| c.get("readinessProbe"))?;
    let tcp_port = probe
        .pointer("/tcpSocket/port")
        .or_else(|| probe.pointer("/httpGet/port"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u16;
    let command = probe
        .pointer("/exec/command")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    Some(Health {
        command,
        tcp_port,
        interval_seconds: probe.get("periodSeconds").and_then(Value::as_u64).unwrap_or(10),
        retries: probe.get("failureThreshold").and_then(Value::as_u64).unwrap_or(3) as u32,
    })
}

/// A Kubernetes quantity: `256Mi`, `1G`, `500m`, `1.5`, `2e3`.
fn quantity(v: &Value) -> Result<f64, String> {
    if let Some(n) = v.as_f64() {
        return Ok(n);
    }
    let s = v.as_str().ok_or("a quantity must be a number or a string")?.trim();
    let units: [(&str, f64); 13] = [
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
        ("k", 1e3),
        ("K", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("m", 1e-3),
    ];
    for (suffix, scale) in units {
        if let Some(number) = s.strip_suffix(suffix) {
            return number.trim().parse::<f64>().map(|n| n * scale).map_err(|_| format!("{s} is not a quantity"));
        }
    }
    s.parse::<f64>().map_err(|_| format!("{s} is not a quantity"))
}
