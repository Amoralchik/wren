//! The daemon as the UI sees it: one that already runs on this data folder,
//! or one the UI starts itself and stops again when it closes.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::daemon;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Started by this window.
    Own,
    /// Started by something else, such as systemd.
    External,
    /// Not running, with the reason when it ended by itself.
    Stopped(Option<String>),
}

pub struct Service {
    data_dir: PathBuf,
    child: Option<Child>,
    problem: Option<String>,
}

impl Service {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            child: None,
            problem: None,
        }
    }

    pub fn state(&mut self) -> State {
        if let Some(child) = &mut self.child {
            if matches!(child.try_wait(), Ok(None)) {
                return State::Own;
            }
            self.child = None;
            self.problem = Some(self.last_words());
        }
        if daemon::is_running(&self.data_dir) {
            State::External
        } else {
            State::Stopped(self.problem.clone())
        }
    }

    /// Starts a daemon, unless one is running already.
    pub fn start(&mut self) -> Result<(), String> {
        if !matches!(self.state(), State::Stopped(_)) {
            return Ok(());
        }
        self.problem = None;
        let failed = |error: std::io::Error| format!("could not start the daemon: {error}");
        let log = File::create(self.log_path()).map_err(failed)?;
        let child = Command::new(std::env::current_exe().map_err(failed)?)
            .args(["daemon", daemon::UNTIL_STDIN_CLOSES])
            // Never written to. It closes with this window, and that stops her.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .map_err(failed)?;
        self.child = Some(child);
        Ok(())
    }

    /// Stops the daemon if this window started it. A job it was doing goes
    /// back in the queue when a daemon starts again.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn log_path(&self) -> PathBuf {
        self.data_dir.join("daemon.log")
    }

    fn last_words(&self) -> String {
        let log = std::fs::read(self.log_path()).unwrap_or_default();
        String::from_utf8_lossy(&log)
            .lines()
            .rfind(|line| !line.trim().is_empty())
            .unwrap_or("it ended without saying why")
            .trim_start_matches("wren: ")
            .to_owned()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}
