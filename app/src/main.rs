//! The `minis-gui` program: starts the window and hands it the commands the page calls.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::path::PathBuf;

/// Builds a LwLaF app (black background, title "MiniS"), registers the commands from `ipc::lwlaf_commands` and runs
/// it with the interface folder found by `interface`. The window is the only thing that keeps the process alive:
/// when it closes, `ipc::stop_all` ends every stack the app started (their `minis up` supervisors are killed, and the
/// containers end with them), then the process exits with the code LwLaF returned, or 1 when starting failed.
/// In release builds on Windows the console subsystem is switched off so no terminal window opens beside the app.
fn main() {
    let builder = lwlaf::Builder::new().background_color("#000000").setup(|app| app.set_title("MiniS"));
    let builder = minis_app::mount(builder);
    let options = lwlaf::Options { source: interface(), ..Default::default() };
    let code = match builder.run_with(options) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("minis-gui: {e}");
            1
        }
    };
    minis_app::shutdown();
    std::process::exit(code);
}

/// Where the page (`ui/lwlaf.json` with `index.html`, `app.js`, `style.css` and `fonts/`) is read from. In order:
///
/// 1. the folder in `MINIS_APP_UI`;
/// 2. a `ui` folder next to the executable (the installed layout);
/// 3. in debug builds only, `app/ui` of the source tree.
///
/// The first folder holding a `lwlaf.json` wins. When none does, LwLaF runs without a source and shows its own
/// error.
fn interface() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().map(|e| e.with_file_name("ui"));
    let tree = cfg!(debug_assertions).then(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/ui")));
    std::env::var_os("MINIS_APP_UI")
        .map(PathBuf::from)
        .into_iter()
        .chain(beside)
        .chain(tree)
        .find(|ui| ui.join("lwlaf.json").is_file())
}
