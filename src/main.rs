//! Wren: a tiny personal agent that lives on one VPS and works for one person.
//! See `docs/PLAN.md`.

mod access;
mod agent;
mod backup;
mod changes;
mod channel;
mod cli;
mod daemon;
mod heartbeat;
mod jobs;
mod markup;
mod memory;
mod notices;
mod opening;
mod review;
mod settings;
mod skills;
mod spending;
mod suggestions;
mod triggers;
mod ui;
mod update;
mod watches;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args().skip(1))
}

/// The folder that holds everything Wren stores: `WREN_DATA_DIR`, or `data`.
fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var("WREN_DATA_DIR").unwrap_or_else(|_| "data".to_owned()))
}

fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("wren.db")
}
