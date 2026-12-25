//! Runs the built `wren` binary end to end.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn wren(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wren"))
        .args(args)
        .output()
        .expect("the wren binary should run")
}

/// A fresh data folder, so tests never touch a real `data/`.
fn temp_data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wren-cli-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn wren_in(data_dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wren"))
        .args(args)
        .env("WREN_DATA_DIR", data_dir)
        .env_remove("WREN_API_KEY")
        .output()
        .expect("the wren binary should run")
}

#[test]
fn version_prints_name_and_version() {
    let output = wren(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("wren {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn unknown_argument_exits_with_two() {
    let output = wren(&["dance"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown argument 'dance'"));
}

#[test]
fn job_list_on_a_fresh_data_folder_creates_the_database() {
    let data_dir = temp_data_dir("list");
    let output = wren_in(&data_dir, &["job", "list"]);

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "no jobs yet"
    );
    assert!(data_dir.join("wren.db").exists());

    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn job_show_reports_a_missing_job() {
    let data_dir = temp_data_dir("show");
    let output = wren_in(&data_dir, &["job", "show", "99"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("there is no job 99"));

    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn daemon_refuses_to_start_without_a_key() {
    let data_dir = temp_data_dir("daemon");
    let output = wren_in(&data_dir, &["daemon"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("WREN_API_KEY is not set"));
}

/// `wren ui` holds the other end of the input. When its terminal is closed it
/// gets no chance to stop the daemon, which then kept systemd's from starting.
#[test]
fn daemon_of_a_window_stops_when_the_window_is_gone() {
    let data_dir = temp_data_dir("window");
    std::fs::create_dir_all(&data_dir).expect("data folder");
    let log = data_dir.join("test.log");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_wren"))
        .args(["daemon", "--until-stdin-closes"])
        .env("WREN_DATA_DIR", &data_dir)
        .env("WREN_API_KEY", "test-key")
        .env("WREN_MODEL", "test/model")
        .env("WREN_API_BASE", "http://127.0.0.1:9")
        .env("WREN_REVIEW", "off")
        .env_remove("WREN_TELEGRAM_TOKEN")
        .env_remove("WREN_TELEGRAM_OWNER_ID")
        .env_remove("WREN_HEARTBEAT_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("log file"))
        .spawn()
        .expect("the daemon should start");

    let deadline = Instant::now() + Duration::from_secs(20);
    let started = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("wren daemon started") {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // It keeps running while the window is there.
    std::thread::sleep(Duration::from_millis(500));
    let ran_on = matches!(daemon.try_wait(), Ok(None));

    drop(daemon.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    while matches!(daemon.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = daemon.try_wait().expect("the daemon's state");
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert!(started, "the daemon did not start");
    assert!(ran_on, "the daemon stopped while the window was open");
    assert!(ended.is_some_and(|status| status.success()));
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}
