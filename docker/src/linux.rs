//! Running a container on Linux, without root: a user namespace maps the caller to root inside, and mount, PID,
//! UTS, IPC and (unless the host network is asked for) network namespaces cut it off. The container's first process
//! is MiniS's own init (`minis __init`), which becomes the parent of PID 1 in the new PID namespace, sets up the
//! root (bind mounts, a fresh /proc, /tmp and a minimal /dev, `pivot_root`, read-only when asked), and waits.
//! System calls go straight to the C library the standard library already links; no crate is needed.

use crate::spec::{Container, Network};
use std::ffi::{CString, c_char, c_int, c_long, c_ulong};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

unsafe extern "C" {
    fn unshare(flags: c_int) -> c_int;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_char,
    ) -> c_int;
    fn umount2(target: *const c_char, flags: c_int) -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
    fn sethostname(name: *const c_char, len: usize) -> c_int;
    fn prctl(option: c_int, arg2: c_ulong, arg3: c_ulong, arg4: c_ulong, arg5: c_ulong) -> c_int;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn setns(fd: c_int, nstype: c_int) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
}

const CLONE_NEWNS: c_int = 0x0002_0000;
const CLONE_NEWUTS: c_int = 0x0400_0000;
const CLONE_NEWIPC: c_int = 0x0800_0000;
const CLONE_NEWUSER: c_int = 0x1000_0000;
const CLONE_NEWPID: c_int = 0x2000_0000;
const CLONE_NEWNET: c_int = 0x4000_0000;
const SIOCGIFFLAGS: c_ulong = 0x8913;
const SIOCSIFFLAGS: c_ulong = 0x8914;
const IFF_UP: i16 = 1;
const MS_RDONLY: c_ulong = 1;
const MS_NOSUID: c_ulong = 2;
const MS_NODEV: c_ulong = 4;
const MS_NOEXEC: c_ulong = 8;
const MS_REMOUNT: c_ulong = 32;
const MS_BIND: c_ulong = 4096;
const MS_REC: c_ulong = 16384;
const MS_PRIVATE: c_ulong = 1 << 18;
const MNT_DETACH: c_int = 2;
const PR_SET_NO_NEW_PRIVS: c_int = 38;
const PR_SET_PDEATHSIG: c_int = 1;
#[cfg(target_arch = "x86_64")]
const SYS_PIVOT_ROOT: c_long = 155;
#[cfg(not(target_arch = "x86_64"))]
const SYS_PIVOT_ROOT: c_long = 41;

fn check(result: c_int, what: &str) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        Err(io::Error::new(error.kind(), format!("{what}: {error}")))
    }
}

fn c(path: &Path) -> CString {
    CString::new(path.as_os_str().as_encoded_bytes()).unwrap_or_default()
}

fn bind(source: &Path, target: &Path, read_only: bool) -> io::Result<()> {
    unsafe {
        check(
            mount(c(source).as_ptr(), c(target).as_ptr(), std::ptr::null(), MS_BIND | MS_REC, std::ptr::null()),
            &format!("binding {}", source.display()),
        )?;
        if read_only {
            check(
                mount(
                    std::ptr::null(),
                    c(target).as_ptr(),
                    std::ptr::null(),
                    MS_BIND | MS_REMOUNT | MS_RDONLY | MS_REC,
                    std::ptr::null(),
                ),
                &format!("making {} read-only", target.display()),
            )?;
        }
    }
    Ok(())
}

/// The folder a container's root comes from.
pub fn root_of(spec: &Container) -> io::Result<PathBuf> {
    let folder = Path::new(&spec.image);
    if folder.is_absolute() && folder.is_dir() {
        return Ok(folder.to_path_buf());
    }
    let root = crate::image::image_root(&spec.image)?;
    if !root.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("no image named {} (minis import)", spec.image)));
    }
    Ok(root)
}

/// Runs a container to its end and returns its exit code. Blocks.
pub fn run(spec: &Container) -> io::Result<i32> {
    let spec = &crate::image::with_config(spec);
    let root = root_of(spec)?;
    let json = serde_json::to_string(spec).map_err(io::Error::other)?;
    let (uid, gid) = unsafe { (getuid(), getgid()) };
    let mut flags = CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWUTS | CLONE_NEWIPC;
    if spec.network == Network::None {
        flags |= CLONE_NEWNET;
    }
    let mut init = Command::new(std::env::current_exe()?);
    init.arg("__init").arg(&root).arg(json).env_clear();
    unsafe {
        init.pre_exec(move || {
            check(unshare(flags), "creating the namespaces (are unprivileged user namespaces allowed?)")?;
            // Root inside is the caller outside, and nothing else.
            std::fs::write("/proc/self/setgroups", "deny")?;
            std::fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
            std::fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;
            // The container ends with whoever started it.
            prctl(PR_SET_PDEATHSIG, 9, 0, 0, 0);
            Ok(())
        });
    }
    if !spec.log.is_empty() {
        if let Some(parent) = Path::new(&spec.log).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&spec.log)?;
        init.stdout(file.try_clone()?).stderr(file);
    }
    let mut child = init.spawn()?;
    let record = crate::state::started(spec, child.id());
    let forwarding = forward(spec, child.id());
    let cgroup = crate::cgroup::Group::create(&spec.name, &spec.limits);
    if let Ok(group) = &cgroup {
        group.add(child.id())?;
    } else if spec.limits != Default::default() {
        let _ = child.kill();
        return Err(io::Error::other(format!("the limits could not be applied: {}", cgroup.err().expect("an error"))));
    }
    let status = child.wait().map(|s| s.code().unwrap_or(128));
    if let Some(stop) = forwarding {
        stop.store(true, Ordering::Relaxed);
    }
    if let Ok(group) = cgroup {
        group.remove();
    }
    crate::state::ended(record, &status);
    status
}

/// Brings the loopback interface up in a new network namespace, where it starts down.
fn loopback_up() -> io::Result<()> {
    unsafe {
        let fd = socket(2, 2, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut request = [0u8; 40];
        request[..2].copy_from_slice(b"lo");
        let mut result = check(ioctl(fd, SIOCGIFFLAGS, request.as_mut_ptr()), "reading the loopback flags");
        if result.is_ok() {
            let flags = i16::from_ne_bytes([request[16], request[17]]) | IFF_UP;
            request[16..18].copy_from_slice(&flags.to_ne_bytes());
            result = check(ioctl(fd, SIOCSIFFLAGS, request.as_mut_ptr()), "bringing the loopback up");
        }
        close(fd);
        result
    }
}

/// A connection made from inside the container's network namespace, on a thread of its own (the namespace is a
/// property of the thread). Joining it needs the right to administer namespaces, which root has.
fn connect_in(pid: u32, port: u16) -> io::Result<std::net::TcpStream> {
    std::thread::spawn(move || {
        let namespace = std::fs::File::open(format!("/proc/{pid}/ns/net"))?;
        check(
            unsafe { setns(std::os::fd::AsRawFd::as_raw_fd(&namespace), CLONE_NEWNET) },
            "joining the container's network",
        )?;
        std::net::TcpStream::connect(("127.0.0.1", port))
    })
    .join()
    .unwrap_or_else(|_| Err(io::Error::other("the forwarding thread stopped")))
}

fn relay(client: std::net::TcpStream, pid: u32, port: u16) {
    let _ = client.set_nonblocking(false);
    let server = match connect_in(pid, port) {
        Ok(s) => s,
        Err(e) => return eprintln!("minis: forwarding to port {port}: {e}"),
    };
    let (Ok(mut from_client), Ok(mut to_server)) = (client.try_clone(), server.try_clone()) else { return };
    let upstream = std::thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(std::net::Shutdown::Write);
    });
    let (mut from_server, mut to_client) = (&server, &client);
    let _ = io::copy(&mut from_server, &mut to_client);
    let _ = client.shutdown(std::net::Shutdown::Write);
    let _ = upstream.join();
}

/// Listens on each published host port and relays connections into the container; the flag stops the listeners.
fn forward(spec: &Container, pid: u32) -> Option<Arc<AtomicBool>> {
    if spec.network != Network::None || spec.ports.is_empty() {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    for port in &spec.ports {
        let listener = match std::net::TcpListener::bind(("0.0.0.0", port.host)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("minis: port {} is not free: {e}", port.host);
                continue;
            }
        };
        let _ = listener.set_nonblocking(true);
        let (stop, port) = (stop.clone(), *port);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        std::thread::spawn(move || relay(client, pid, port.container));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(40))
                    }
                    Err(_) => break,
                }
            }
        });
    }
    Some(stop)
}

/// MiniS's init, inside the new namespaces: starts PID 1 with the root set up, and returns its exit code.
pub fn init(root: &Path, json: &str) -> io::Result<i32> {
    let spec: Container = serde_json::from_str(json).map_err(io::Error::other)?;
    let command = spec
        .command
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the container has no command"))?;
    if spec.network == Network::None {
        let _ = loopback_up();
    }
    let mut process = Command::new(command);
    process.args(&spec.command[1..]).env_clear().envs(&spec.env);
    if !spec.env.contains_key("PATH") {
        process.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    }
    let root = root.to_path_buf();
    let spec_for_child = spec.clone();
    unsafe {
        process.pre_exec(move || prepare(&root, &spec_for_child));
    }
    let mut child = process.spawn()?;
    Ok(child.wait()?.code().unwrap_or(128))
}

/// In PID 1, before the command runs: mounts, the new root, hostname, working folder, no new privileges.
fn prepare(root: &Path, spec: &Container) -> io::Result<()> {
    // Current limit: no seccomp filter yet; add a default deny list (keyctl, bpf, perf_event_open, mount inside) before
    // running untrusted code that could reach kernel bugs through rare system calls.
    unsafe {
        check(
            mount(
                std::ptr::null(),
                c(Path::new("/")).as_ptr(),
                std::ptr::null(),
                MS_REC | MS_PRIVATE,
                std::ptr::null(),
            ),
            "making mounts private",
        )?;
    }
    bind(root, root, false)?;
    for m in &spec.mounts {
        let target = root.join(m.target.trim_start_matches('/'));
        if m.target.split('/').any(|p| p == "..") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the mount target {} leaves the root", m.target),
            ));
        }
        if Path::new(&m.source).is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            std::fs::create_dir_all(target.parent().unwrap_or(root))?;
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&target)?;
        }
        bind(Path::new(&m.source), &target, m.read_only)?;
    }
    for dir in ["proc", "tmp", "dev", ".minis-old"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    let fs = |kind: &str, target: &Path, flags: c_ulong, data: &str| -> io::Result<()> {
        let (kind, data) = (CString::new(kind).unwrap_or_default(), CString::new(data).unwrap_or_default());
        unsafe {
            check(
                mount(kind.as_ptr(), c(target).as_ptr(), kind.as_ptr(), flags, data.as_ptr()),
                &format!("mounting {}", target.display()),
            )
        }
    };
    fs("proc", &root.join("proc"), MS_NOSUID | MS_NODEV | MS_NOEXEC, "")?;
    fs("tmpfs", &root.join("tmp"), MS_NOSUID | MS_NODEV, "mode=1777")?;
    fs("tmpfs", &root.join("dev"), MS_NOSUID | MS_NOEXEC, "mode=755")?;
    for device in ["null", "zero", "full", "random", "urandom", "tty"] {
        let target = root.join("dev").join(device);
        std::fs::write(&target, b"")?;
        bind(&Path::new("/dev").join(device), &target, false)?;
    }
    if spec.read_only {
        unsafe {
            check(
                mount(
                    std::ptr::null(),
                    c(root).as_ptr(),
                    std::ptr::null(),
                    MS_BIND | MS_REMOUNT | MS_RDONLY,
                    std::ptr::null(),
                ),
                "making the root read-only",
            )?;
        }
    }
    let old = root.join(".minis-old");
    unsafe {
        check(
            syscall(SYS_PIVOT_ROOT, c(root).as_ptr(), c(&old).as_ptr()) as c_int,
            "switching to the container's root",
        )?;
    }
    std::env::set_current_dir("/")?;
    unsafe {
        check(umount2(c(Path::new("/.minis-old")).as_ptr(), MNT_DETACH), "letting go of the host's root")?;
    }
    let _ = std::fs::remove_dir("/.minis-old");
    let hostname = if spec.hostname.is_empty() { &spec.name } else { &spec.hostname };
    if !hostname.is_empty() {
        unsafe {
            sethostname(hostname.as_ptr() as *const c_char, hostname.len());
        }
    }
    if !spec.workdir.is_empty() {
        std::env::set_current_dir(&spec.workdir)?;
    }
    unsafe {
        check(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), "turning on no_new_privs")?;
    }
    Ok(())
}
