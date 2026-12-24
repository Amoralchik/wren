//! A sign of life for a monitor outside the server.
//!
//! She cannot report her own outage, so she opens an address of the owner's
//! choice every few minutes while all is well, and the service behind it
//! tells the owner when that stops. The request carries nothing about her.

use std::time::{Duration, Instant};

use crate::jobs::queue::Queue;
use crate::settings;

pub const SETTING: &str = "WREN_HEARTBEAT_URL";
const EVERY: Duration = Duration::from_mins(5);
const RETRY: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Heartbeat {
    agent: ureq::Agent,
    url: String,
    next: Instant,
}

impl Heartbeat {
    /// Returns `None` when the owner uses no monitor.
    pub fn from_settings() -> Option<Self> {
        Some(Self {
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(TIMEOUT))
                .build()
                .into(),
            url: settings::get(SETTING)?,
            next: Instant::now(),
        })
    }

    /// Gives the sign when it is time and all is well. `connected` says
    /// whether the chat works, since she is of no use to the owner without.
    pub fn beat(&mut self, queue: &Queue, connected: bool) {
        if Instant::now() < self.next || !connected || queue.list(1).is_err() {
            return;
        }
        let sent = self.agent.get(&self.url).call();
        self.next = Instant::now() + if sent.is_ok() { EVERY } else { RETRY };
        if let Err(error) = sent {
            // Who knows the address can fake her signs, so keep it private.
            let error = error.to_string().replace(&self.url, "[address]");
            eprintln!("heartbeat: {error}");
        }
    }
}
