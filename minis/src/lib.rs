//! MiniS, the Cascade sandbox platform. From Docker: images as layers in a store ([`image`]), containers cut off
//! by Linux namespaces with cgroup v2 limits ([`linux`], [`cgroup`]), all without root. From Kubernetes: a stack
//! of services described as desired state, started in dependency order, kept at their number of copies,
//! restarted by policy and checked for health ([`spec`], [`supervisor`]). No container daemon: the `minis` command
//! is the runtime.

pub use minis_docker::build;
pub use minis_docker::image;
pub use minis_docker::registry;
pub use minis_docker::spec;
pub use minis_docker::state;
pub use minis_kube::kube;
#[cfg(target_os = "linux")]
pub use minis_kube::supervisor;

#[cfg(target_os = "linux")]
pub use minis_docker::cgroup;
#[cfg(target_os = "linux")]
pub use minis_docker::linux;
