pub mod app;
pub mod detect;
pub mod keys;
pub mod layout;
pub mod pane;
pub mod session;
pub mod ui;

use std::path::PathBuf;

/// Options for a single `orrery` run.
pub struct RunOptions {
    pub project_dir: PathBuf,
}

/// Runs the multiplexer for the given project.
pub fn run(opts: RunOptions) -> anyhow::Result<()> {
    let _ = opts;
    todo!("implemented in Task 7")
}
