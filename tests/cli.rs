//! Runs the built `wren` binary end to end.

use std::path::PathBuf;
use std::process::{Command, Output};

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
