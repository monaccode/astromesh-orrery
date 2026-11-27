use std::path::PathBuf;

use clap::Parser;
use orrery::RunOptions;

/// Console multiplexer for coding agents.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Project directory (defaults to the current directory).
    #[arg(long, short = 'C')]
    dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let project_dir = match cli.dir {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    orrery::run(RunOptions { project_dir })
}
