//! What MiniS runs, as JSON: a container (an image, a command, limits, mounts, network) and services (a container
//! kept running in a number of copies, restarted by policy, checked for health), Kubernetes-style desired state.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Container {
    pub name: String,
    /// An image in the store (`minis import`), or a folder to use as the root as it is.
    pub image: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: String,
    pub hostname: String,
    pub mounts: Vec<Mount>,
    pub limits: Limits,
    pub network: Network,
    /// Host ports forwarded to ports inside a container that has its own network (`network: none`).
    pub ports: Vec<Port>,
    /// A file the container's output is appended to; empty leaves it on the runner's own output.
    pub log: String,
    /// The root file system is read-only; writes go to mounts and to a fresh /tmp.
    pub read_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Mount {
    /// A path on the host.
    pub source: String,
    /// Where it appears in the container.
    pub target: String,
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Port {
    /// The port on the host that takes connections.
    pub host: u16,
    /// The port inside the container they go to.
    pub container: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Limits {
    /// Bytes; 0 is no limit.
    pub memory: u64,
    /// CPUs (1.5 is one and a half); 0 is no limit.
    pub cpus: f64,
    /// Processes and threads; 0 is no limit.
    pub pids: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// Its own network namespace with only loopback: nothing reaches out.
    #[default]
    None,
    /// The host's network.
    Host,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    #[default]
    Never,
    OnFailure,
    Always,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Health {
    /// Run inside the container; healthy when it exits 0.
    pub command: Vec<String>,
    /// Or: healthy when this host port takes a TCP connection.
    pub tcp_port: u16,
    pub interval_seconds: u64,
    /// Failures in a row before the copy is restarted.
    pub retries: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Service {
    pub name: String,
    pub container: Container,
    pub replicas: u32,
    pub restart: Restart,
    pub health: Option<Health>,
    /// Services that must be running (and healthy, when they check) first.
    pub after: Vec<String>,
}

/// A set of services, started in dependency order and kept as described.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stack {
    pub services: Vec<Service>,
}

impl Stack {
    /// The services in an order where each comes after what it names in `after`; an error for unknown names or
    /// cycles.
    pub fn order(&self) -> Result<Vec<&Service>, String> {
        let mut done: Vec<&str> = Vec::new();
        let mut out = Vec::new();
        while out.len() < self.services.len() {
            let before = out.len();
            for s in &self.services {
                if done.contains(&s.name.as_str()) {
                    continue;
                }
                if let Some(missing) = s.after.iter().find(|a| !self.services.iter().any(|o| &o.name == *a)) {
                    return Err(format!("{} comes after {missing}, which is not in the stack", s.name));
                }
                if s.after.iter().all(|a| done.contains(&a.as_str())) {
                    done.push(&s.name);
                    out.push(s);
                }
            }
            if out.len() == before {
                return Err("the services wait on each other in a circle".into());
            }
        }
        Ok(out)
    }
}
