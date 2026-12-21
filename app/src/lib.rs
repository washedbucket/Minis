//! `mount` registers the commands of the window and `shutdown` stops the stacks it started. `minis-gui` and the Cascade desktop app both use them.

mod ipc;
mod runner;

pub fn mount(builder: lwlaf::Builder) -> lwlaf::Builder {
    ipc::lwlaf_commands(builder)
}

pub fn shutdown() {
    ipc::stop_all();
}
