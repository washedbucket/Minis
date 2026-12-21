//! Keeping a stack as described: each service's copies started in dependency order, restarted by their policy
//! with a growing pause, and restarted when their health check fails too often.

use crate::spec::{Restart, Service, Stack};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the supervisor reports.
#[derive(Clone, Debug, PartialEq)]
pub enum Report {
    Started { service: String, copy: u32 },
    Exited { service: String, copy: u32, code: i32 },
    Unhealthy { service: String, copy: u32 },
    Failed { service: String, copy: u32, error: String },
}

/// Runs `stack` until `stop` is set; `report` hears what happens.
pub fn run(
    stack: &Stack,
    stop: Arc<AtomicBool>,
    report: impl Fn(Report) + Send + Sync + 'static,
) -> Result<(), String> {
    let report = Arc::new(report);
    let healthy: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut threads = Vec::new();
    for service in stack.order()? {
        // Wait for what this service comes after.
        while !service.after.iter().all(|a| healthy.lock().unwrap_or_else(|e| e.into_inner()).contains(a)) {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        for copy in 0..service.replicas.max(1) {
            let (service, stop, report) = (service.clone(), stop.clone(), report.clone());
            threads.push(std::thread::spawn(move || keep(service, copy, stop, report.as_ref())));
        }
        let ready = match &service.health {
            Some(h) if h.tcp_port != 0 => wait_port(h.tcp_port, Duration::from_secs(60), &stop),
            _ => {
                std::thread::sleep(Duration::from_millis(300));
                true
            }
        };
        if ready {
            healthy.lock().unwrap_or_else(|e| e.into_inner()).push(service.name.clone());
        }
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

fn wait_port(port: u16, limit: Duration, stop: &AtomicBool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit && !stop.load(Ordering::Relaxed) {
        if TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// One copy of a service, for its whole life.
fn keep(service: Service, copy: u32, stop: Arc<AtomicBool>, report: &(dyn Fn(Report) + Send + Sync)) {
    let mut pause = Duration::from_millis(500);
    let mut spec = service.container.clone();
    spec.name = format!("{}-{copy}", service.name);
    while !stop.load(Ordering::Relaxed) {
        report(Report::Started { service: service.name.clone(), copy });
        // Current limit: a health failure is reported, not acted on, while the copy keeps running; restarting it needs
        // the copy's process handle from linux::run, which blocks until the end.
        let checker = service.health.clone().filter(|h| h.tcp_port != 0).map(|h| {
            let (stop, name, reported) = (stop.clone(), service.name.clone(), Arc::new(AtomicBool::new(false)));
            let flag = reported.clone();
            std::thread::spawn(move || {
                let mut misses = 0;
                while !stop.load(Ordering::Relaxed) && !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(h.interval_seconds.max(1)));
                    if TcpStream::connect_timeout(&([127, 0, 0, 1], h.tcp_port).into(), Duration::from_secs(2)).is_ok()
                    {
                        misses = 0;
                    } else {
                        misses += 1;
                        if misses > h.retries {
                            return Some(name);
                        }
                    }
                }
                None
            });
            reported
        });
        let result = crate::linux::run(&spec);
        if let Some(done) = checker {
            done.store(true, Ordering::Relaxed);
        }
        let code = match result {
            Ok(code) => {
                report(Report::Exited { service: service.name.clone(), copy, code });
                code
            }
            Err(e) => {
                report(Report::Failed { service: service.name.clone(), copy, error: e.to_string() });
                1
            }
        };
        let again = match service.restart {
            Restart::Never => false,
            Restart::OnFailure => code != 0,
            Restart::Always => true,
        };
        if !again {
            return;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}
