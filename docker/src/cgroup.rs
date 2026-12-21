//! Limits through cgroup v2: a group below the caller's own (the part of the tree a systemd user session
//! delegates), with memory, CPU and process caps.

use crate::spec::Limits;
use std::io;
use std::path::PathBuf;

pub struct Group {
    path: PathBuf,
}

/// The caller's own cgroup folder.
fn own() -> io::Result<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup")?;
    let path =
        text.lines().find_map(|l| l.strip_prefix("0::")).ok_or_else(|| io::Error::other("cgroup v2 is not mounted"))?;
    Ok(PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

impl Group {
    pub fn create(name: &str, limits: &Limits) -> io::Result<Group> {
        let parent = own()?;
        // Controllers must be handed down before a child group can use them.
        let _ = std::fs::write(parent.join("cgroup.subtree_control"), "+memory +pids +cpu");
        let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        let path = parent.join(format!("minis-{safe}-{}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        let group = Group { path };
        if limits.memory > 0 {
            group.set("memory.max", &limits.memory.to_string())?;
            group.set("memory.swap.max", "0").ok();
        }
        if limits.pids > 0 {
            group.set("pids.max", &limits.pids.to_string())?;
        }
        if limits.cpus > 0.0 {
            group.set("cpu.max", &format!("{} 100000", (limits.cpus * 100_000.0) as u64))?;
        }
        Ok(group)
    }

    fn set(&self, file: &str, value: &str) -> io::Result<()> {
        std::fs::write(self.path.join(file), value).map_err(|e| io::Error::new(e.kind(), format!("{file}: {e}")))
    }

    pub fn add(&self, pid: u32) -> io::Result<()> {
        self.set("cgroup.procs", &pid.to_string())
    }

    pub fn remove(self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}
